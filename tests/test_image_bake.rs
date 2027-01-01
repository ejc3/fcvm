//! The commands of a service that bakes VM images, from an empty store to a restore of what it
//! saved. They stand in tests/fixtures/image-bake.json, one list for this test and for the
//! service's own, which compares its command lines with it. So an option that the service needs
//! cannot leave fcvm, or change what it means, while this passes.
//!
//! The service's host is a container with a guest kernel and root disk of its own (`[guest]` in
//! rootfs-config.toml), its own Firecracker and pasta, and no podman and no btrfs tool.

#![cfg(feature = "integration-slow")]

mod common;

use anyhow::{Context, Result};
use common::image_bake::List;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

/// The service's host, and a value for every word of the list that one step does not set itself.
struct Host {
    list: List,
    words: BTreeMap<&'static str, String>,
    /// PATH: this host's programs, but for those that the service's container does not have.
    path: PathBuf,
    ran: RefCell<BTreeSet<String>>,
}

type Words<'a> = &'a [(&'static str, &'a str)];

impl Host {
    /// The listed command `step`. A word of `words` stands before one of the host's.
    fn command(&self, step: &str, words: Words) -> Result<tokio::process::Command> {
        let listed = self.list.command(step)?;
        let fill = |text: &String| {
            let own = self.words.iter().map(|(word, value)| (*word, &**value));
            common::image_bake::fill(text, words.iter().copied().chain(own))
                .with_context(|| step.to_string())
        };
        let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
        for arg in &listed.args {
            // Root makes the assets with `fcvm setup`; `--setup` is for everybody else, as whom
            // the service runs.
            if arg != "--setup" || !nix::unistd::geteuid().is_root() {
                command.arg(fill(arg)?);
            }
        }
        for (name, value) in self.list.env.iter().chain(&listed.env) {
            command.env(name, fill(value)?);
        }
        command.env("PATH", &self.path);
        // The SnapshotDisabled lane sets it for the tests that leave the choice open.
        command.env_remove("FCVM_NO_SNAPSHOT");
        command.stdin(Stdio::null()).kill_on_drop(true);
        common::set_test_pdeathsig(&mut command);
        let args: Vec<_> = command.as_std().get_args().collect();
        println!("  {step}: {args:?}");
        self.ran.borrow_mut().insert(step.to_string());
        Ok(command)
    }

    /// The JSON list that `step` prints.
    async fn json(&self, step: &str) -> Result<Vec<serde_json::Value>> {
        serde_json::from_str(&self.run(step, &[]).await?).with_context(|| step.to_string())
    }

    /// Run `step` to its end and give what it printed.
    async fn run(&self, step: &str, words: Words<'_>) -> Result<String> {
        self.run_with_input(step, words, "").await
    }

    async fn run_with_input(&self, step: &str, words: Words<'_>, input: &str) -> Result<String> {
        let started = Instant::now();
        let mut command = self.command(step, words)?;
        if !input.is_empty() {
            let mut file = tempfile::tempfile()?;
            file.write_all(input.as_bytes())?;
            file.rewind()?;
            command.stdin(file);
        }
        let out = tokio::time::timeout(Duration::from_secs(300), command.output())
            .await
            .with_context(|| format!("{step} did not end"))??;
        anyhow::ensure!(
            out.status.success(),
            "{step}: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        println!("  {step} took {:.1} s", started.elapsed().as_secs_f32());
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Start `step`, a VM, and wait until it is healthy.
    async fn start(&self, step: &str, words: Words<'_>) -> Result<Vm> {
        let logger = common::TestLogger::new(&format!("image-bake-{step}"));
        let log_path = logger.path();
        let log = std::fs::File::options().append(true).open(log_path)?;
        let child = self
            .command(step, words)?
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        let mut vm = Vm {
            pid: child.id().context("the VM has ended")?,
            child,
            address: String::new(),
            log: log_path.to_path_buf(),
        };
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            if let Some(status) = vm.child.try_wait()? {
                anyhow::bail!("{step} ended: {status}, log {}", log_path.display());
            }
            let state = self.state(vm.pid).await?;
            if state["health_status"] == "healthy" {
                vm.address = state["config"]["network"]["loopback_ip"]
                    .as_str()
                    .context("the VM has no loopback address")?
                    .to_string();
                return Ok(vm);
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "{step} is not healthy: {state}, log {}",
                log_path.display()
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Start `hold` and give it with the name of the memory, once it has said that.
    async fn hold(&self, words: Words<'_>) -> Result<(tokio::process::Child, String)> {
        let mut command = self.command("hold", words)?;
        let mut child = command.stdout(Stdio::piped()).spawn()?;
        let mut said = String::new();
        let mut out = tokio::io::BufReader::new(child.stdout.take().context("its stdout")?);
        let line = tokio::io::AsyncBufReadExt::read_line(&mut out, &mut said);
        tokio::time::timeout(Duration::from_secs(120), line)
            .await
            .context("hold names no memory")??;
        let said: serde_json::Value = serde_json::from_str(&said)?;
        let memory = said["memory_base"].as_str().context("no memory_base")?;
        Ok((child, memory.to_string()))
    }

    /// An fcvm command that is this test's and not the service's.
    async fn fcvm(&self, args: &[&str]) -> Result<Vec<u8>> {
        let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
        command.args(args).env("PATH", &self.path);
        for (name, value) in &self.list.env {
            let mut value = value.clone();
            for (word, filled) in &self.words {
                value = value.replace(&format!("{{{word}}}"), filled);
            }
            command.env(name, value);
        }
        let out = command.output().await?;
        anyhow::ensure!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(out.stdout)
    }

    /// What `fcvm ls` says of the VM of process `pid`, null before it has a state.
    async fn state(&self, pid: u32) -> Result<serde_json::Value> {
        let out = self
            .fcvm(&["ls", "--json", "--pid", &pid.to_string()])
            .await?;
        let vms: Vec<serde_json::Value> = serde_json::from_slice(&out)?;
        Ok(vms.into_iter().next().unwrap_or_default())
    }

    async fn in_container(&self, name: &str, script: &str) -> Result<String> {
        let out = self
            .fcvm(&["exec", "--name", name, "--", "sh", "-c", script])
            .await?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }
}

struct Vm {
    child: tokio::process::Child,
    pid: u32,
    /// Where its published ports listen.
    address: String,
    log: PathBuf,
}

impl Vm {
    /// The file `path` that the container serves, through the published `port`.
    fn get(&self, port: &str, path: &str) -> Result<String> {
        let out = common::direct_curl()
            .args(["-sSf", "--max-time", "10"])
            .arg(format!("http://{}:{port}/{path}", self.address))
            .output()?;
        anyhow::ensure!(
            out.status.success(),
            "GET {path}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    async fn stop(mut self) {
        common::kill_process(self.pid).await;
        let _ = self.child.wait().await;
    }
}

/// The container writes down what it sees of all that the bake gave it, and is ready.
const START: &str = r#"mkdir -p /tmp/www
nginx -c /bake.conf &
if [ -d /map ]; then
  {
    cat /map/a/note /map/b/note /disk/a/note /disk/b/note
    echo "$BAKE_NOTE"
    echo "user $(id -u):$(id -g)"
    for port in $(echo "$HOST_PORTS" | tr , ' '); do wget -Y off -T 10 -qO- "http://127.0.0.1:$port/"; done
  } > /tmp/www/seen 2>&1
  touch /tmp/www/ready
fi
exec sleep infinity
"#;

/// nginx for a user who may write to /tmp alone.
const NGINX: &str = "daemon off;
pid /tmp/nginx.pid;
events {}
http {
  access_log off;
  client_body_temp_path /tmp/client;
  proxy_temp_path /tmp/proxy;
  fastcgi_temp_path /tmp/fastcgi;
  uwsgi_temp_path /tmp/uwsgi;
  scgi_temp_path /tmp/scgi;
  server { listen 8080; listen 8099; root /tmp/www; }
}
";

/// The host address that the restored guest has.
const HOOK: &str = "ip -6 addr show dev lo | grep -o '2001:db8::[0-9]*' > /tmp/www/hook";

async fn checked(program: &str, args: &[&str]) -> Result<String> {
    let out = tokio::process::Command::new(program)
        .args(args)
        .output()
        .await
        .with_context(|| format!("running {program}"))?;
    anyhow::ensure!(out.status.success(), "{program} {args:?}: {out:?}");
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// An ext4 image at `store` of a podman store with one image. Its maker has podman.
async fn make_store(work: &Path, store: &Path) -> Result<()> {
    let context = work.join("image");
    std::fs::create_dir(&context)?;
    std::fs::write(context.join("start.sh"), START)?;
    std::fs::write(context.join("bake.conf"), NGINX)?;
    let from = common::TEST_IMAGE;
    std::fs::write(
        context.join("Containerfile"),
        format!("FROM {from}\nCOPY start.sh bake.conf /\nCMD [\"sh\", \"/start.sh\"]\n"),
    )?;
    let name = format!("localhost/image-bake-{}", std::process::id());
    let context = context.to_str().context("a path in UTF-8")?;
    let building = common::podman_build_lock()?;
    let built = common::podman_build(&["-q", "-t", &name, context]).await?;
    anyhow::ensure!(built.status.success(), "podman build: {built:?}");
    drop(building);
    let id = checked(
        "podman",
        &["image", "inspect", &name, "--format", "{{.Id}}"],
    )
    .await?;
    let archive = work.join("image.tar");
    fcvm::commands::podman::export_image_archive(&id, &name, &archive, None).await?;
    fcvm::commands::podman::build_storage_image(&archive, store).await?;
    let removed = common::podman_remove(&["rmi", &name]).await?;
    anyhow::ensure!(removed.status.success(), "podman rmi: {removed:?}");
    Ok(())
}

/// A directory with every program of this host's PATH, but for those that the service's container
/// lacks, and with fcvm's pasta, which that container has as its own.
fn programs(dir: &Path) -> Result<()> {
    std::fs::create_dir(dir)?;
    let plan: fcvm::setup::rootfs::Plan = toml::from_str(&std::fs::read_to_string(
        fcvm::setup::rootfs::find_config_file(None)?,
    )?)?;
    let pasta = fcvm::setup::get_pasta_for_config(plan.pasta.as_ref())?;
    std::os::unix::fs::symlink(pasta, dir.join("pasta"))?;
    for from in std::env::split_paths(&std::env::var_os("PATH").context("no PATH")?) {
        for program in std::fs::read_dir(from).into_iter().flatten() {
            let program = program?;
            let missing = ["podman", "buildah", "skopeo", "btrfs"];
            let link = dir.join(program.file_name());
            if !missing.iter().any(|name| program.file_name() == *name)
                && link.symlink_metadata().is_err()
            {
                std::os::unix::fs::symlink(program.path(), link)?;
            }
        }
    }
    Ok(())
}

/// Whether this user may copy a file descriptor of another of its processes (pidfd_getfd).
fn may_take_a_lock_over() -> Result<bool> {
    let scope = match std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope") {
        Ok(scope) => scope,
        // A kernel without Yama restricts nothing here.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.into()),
    };
    Ok(nix::unistd::geteuid().is_root() || scope.trim() == "0")
}

/// The tables of `config` but for `without`.
fn tables(config: &str, without: &[&str]) -> String {
    let mut left_out = false;
    let mut kept = String::new();
    for line in config.lines() {
        if line.starts_with('[') {
            left_out = without.contains(&line.trim());
        }
        if !left_out {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

/// A service on this host's loopback that answers every request with `body`.
fn serve(body: &'static str) -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let _ = stream.read(&mut [0; 4096]);
            let _ = write!(
                stream,
                "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    Ok(port)
}

/// What the trailer of `archive` calls the digest of the image disk, and where the disk's data is.
fn image_disk_in(archive: &[u8]) -> Result<(String, std::ops::Range<usize>)> {
    let mut end = None;
    let mut trailer = String::new();
    for entry in tar::Archive::new(archive).entries()? {
        let mut entry = entry?;
        let named = entry.pax_extensions()?.into_iter().flatten().any(|record| {
            record.is_ok_and(|r| {
                r.key_bytes() == b"GNU.sparse.name" && r.value_bytes() == b"external/0"
            })
        });
        if named {
            end = Some((entry.raw_file_position() + entry.size()) as usize);
        } else if entry.path_bytes() == &b"trailer.json"[..] {
            entry.read_to_string(&mut trailer)?;
        }
    }
    let end = end.context("the archive has no image disk")?;
    let trailer: serde_json::Value = serde_json::from_str(&trailer)?;
    let entries = trailer["entries"].as_array().context("no trailer")?;
    let disk = entries.iter().find(|entry| entry["name"] == "external/0");
    let disk = disk.context("the trailer has no image disk")?;
    let data = disk["data_len"].as_u64().context("no data_len")? as usize;
    let digest = disk["sha256"].as_str().context("no sha256")?;
    Ok((digest.to_string(), end - data..end))
}

/// A server for `import_from_socket`: the bytes of `archive` from the offset that a request
/// names, one request a connection.
fn serve_archive(archive: &Path, socket: &Path) -> Result<()> {
    let listener = std::os::unix::net::UnixListener::bind(socket)?;
    let archive = archive.to_path_buf();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (Ok(mut stream), archive) = (stream, archive.clone()) else {
                return;
            };
            std::thread::spawn(move || -> Result<()> {
                let mut request = String::new();
                let mut lines = BufReader::new(stream.try_clone()?);
                while !request.ends_with("\r\n\r\n") {
                    anyhow::ensure!(lines.read_line(&mut request)? > 0, "no whole request");
                }
                let from = request.split("bytes=").nth(1).context("no range")?;
                let from = from.split('-').next().unwrap_or_default().parse()?;
                let mut file = std::fs::File::open(archive)?;
                let whole = file.metadata()?.len();
                file.seek(SeekFrom::Start(from))?;
                write!(
                    stream,
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{whole}\r\n\
                     Content-Length: {}\r\n\r\n",
                    whole - 1,
                    whole - from
                )?;
                // The import leaves once it has what it needs.
                let _ = std::io::copy(&mut file, &mut stream);
                Ok(())
            });
        }
    });
    Ok(())
}

/// A user's run on a CI machine left the lock in /tmp, and every image build of root's run after it
/// failed: with fs.protected_regular the kernel refuses root an open with O_CREAT of another
/// user's file there.
#[test]
fn the_image_build_lock_opens_for_root_and_for_other_users() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    // As /tmp.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o1777))?;
    let lock = dir.path().join("build.lock");
    drop(common::podman_build_lock_at(&lock)?);
    let mode = lock.metadata()?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o666, "another user cannot open it: {mode:o}");
    if nix::unistd::geteuid().is_root() {
        std::os::unix::fs::chown(&lock, Some(65534), None)?;
        common::podman_build_lock_at(&lock).context("with another user's lock file")?;
    }
    Ok(())
}

/// The directory the test hands fcvm as its runtime directory, in `/tmp` for short paths.
fn runtime_base() -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .prefix("fb")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
}

/// fcvm refuses a runtime directory that others can write, and a user with a group of its
/// own has a umask of 002 (#3160).
#[test]
fn the_runtime_base_is_private_under_umask_002() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: umask takes no pointers. It is the process's, and nextest runs each test in a
    // process of its own.
    unsafe { libc::umask(0o002) };
    let mode = runtime_base()?.path().metadata()?.permissions().mode() & 0o7777;
    assert_eq!(mode, 0o700, "{mode:o}");
    Ok(())
}

#[tokio::test]
async fn test_image_bake_snapshots_and_restores_with_the_listed_commands() -> Result<()> {
    fcvm::utils::ensure_sbin_on_path();
    // The store's filesystem, where a disk is a reflink.
    let work = tempfile::Builder::new()
        .prefix("image-bake-")
        .tempdir_in(fcvm::paths::data_dir())?;
    let runtime = runtime_base()?;
    let at = |name: &str| work.path().join(name).display().to_string();
    let (store, path) = (work.path().join("store.ext4"), work.path().join("bin"));
    make_store(work.path(), &store).await?;
    programs(&path)?;
    for dir in ["config", "data", "map", "disk"] {
        std::fs::create_dir(work.path().join(dir))?;
    }
    std::fs::write(work.path().join("map/note"), "from the map\n")?;
    std::fs::write(work.path().join("disk/note"), "from the disk\n")?;
    let default = fcvm::setup::get_kernel_profile("default")?.context("no default profile")?;
    let firecracker = fcvm::setup::get_firecracker_for_profile(&default, "default").await?;
    let ports = [serve("from the host\n")?, serve("from its second port\n")?];

    let host = Host {
        list: List::read()?,
        words: BTreeMap::from([
            ("WORK", work.path().display().to_string()),
            ("DATA", at("data")),
            ("RUNTIME", runtime.path().display().to_string()),
            ("FIRECRACKER", firecracker.display().to_string()),
            ("STORE", store.display().to_string()),
            ("MAP_DIR", at("map")),
            ("DISK_DIR", at("disk")),
            ("ARCHIVE", at("archive")),
            ("SOCKET", at("archive.sock")),
            ("DISK_READS", at("disk-reads")),
            ("HOOK", HOOK.to_string()),
            ("MEM", "4096".to_string()),
            ("ROOTFS_SIZE", "20G".to_string()),
            ("READY_TIMEOUT", "240".to_string()),
            (
                "HEALTH_CHECK",
                "http://bake.example.com:8099/ready".to_string(),
            ),
            ("HOST_PORTS", format!("{},{}", ports[0], ports[1])),
            ("PORT", "10080".to_string()),
            ("HEALTH_PORT", "10099".to_string()),
        ]),
        path,
        ran: RefCell::default(),
    };

    host.run("config", &[]).await?;
    let config = work.path().join("config/fcvm/rootfs-config.toml");
    let text = std::fs::read_to_string(&config)?;
    let assets = "assets_dir = \"/mnt/fcvm-btrfs\"";
    anyhow::ensure!(text.contains(assets), "the config names no assets_dir");
    let own = format!("assets_dir = {:?}", at("assets"));
    let guest = format!(
        "\n[guest]\nkernel = {:?}\nrootfs = {:?}\n",
        fcvm::setup::get_kernel_path("default")?,
        fcvm::setup::ensure_rootfs(false, None).await?
    );
    let text = tables(&text.replace(assets, &own), &["[pasta]", "[firecracker]"]) + &guest;
    std::fs::write(&config, text)?;
    if nix::unistd::geteuid().is_root() {
        host.fcvm(&["setup"]).await?;
    }

    // The first thing the service does with a new fcvm: a small VM, restored.
    let small = [("TAG", "small"), ("NAME", "small")];
    host.run("small_prepare", &small).await?;
    let vm = host.start("small_restore", &small).await?;
    assert_eq!(host.run("exec", &small).await?.trim(), "restored");
    let in_guest = [
        ("NAME", "small"),
        ("SCRIPT", "command -v podman && echo \"$1\""),
        ("WORD", "from the guest"),
    ];
    let said = host.run("exec_in_guest", &in_guest).await?;
    assert_eq!(said.trim(), "/usr/bin/podman\nfrom the guest");
    let given = |step, words, input| host.run_with_input(step, words, input);
    let said = given("exec_with_stdin", &small[..], "from stdin").await?;
    assert_eq!(said, "from stdin");
    let said = given("exec_in_guest_with_stdin", &in_guest, "echo script $1").await?;
    assert_eq!(said.trim(), "script from the guest");
    let vms = host.json("list_vms").await?;
    assert_eq!(vms.len(), 1, "{vms:?}");
    assert_eq!(
        (&vms[0]["name"], &vms[0]["pid"]),
        (&"small".into(), &vm.pid.into())
    );
    vm.stop().await;

    let user = [("NAME", "user")];
    let vm = host.start("user_run", &user).await?;
    let seen = host
        .in_container("user", "cat /disk/a/note && id -u && id -g")
        .await?;
    assert_eq!(seen, "from the disk\n30001\n100");
    vm.stop().await;

    // What it hands to another host, whose data directory has the same path and is empty.
    host.run("export", &small).await?;
    std::fs::rename(at("data"), at("data-of-the-first-host"))?;
    std::fs::create_dir(at("data"))?;
    host.run("import", &small).await?;
    let vm = host.start("small_restore", &small).await?;
    assert_eq!(host.run("exec", &small).await?.trim(), "restored");
    vm.stop().await;

    // The same snapshot over a pipe and from a server of the archive. The second export leaves out
    // the image disk, which the first has read, and the test puts it back. fcvm goes by a file's
    // change time only when that is two seconds old, and the import wrote this disk just now.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let export = async |step: &str, words: Words<'_>, name: &str| -> Result<()> {
        let mut export = host.command(step, words)?;
        export.stdout(std::fs::File::create(at(name))?);
        let out = export.stderr(Stdio::piped()).spawn()?;
        let out = out.wait_with_output().await?;
        let said = String::from_utf8_lossy(&out.stderr);
        anyhow::ensure!(out.status.success(), "{step}: {said}");
        Ok(())
    };
    export("export_to_stdout", &small, "whole").await?;
    let whole = std::fs::read(at("whole"))?;
    let (digest, data) = image_disk_in(&whole)?;
    let without = [("TAG", "small"), ("DIGEST", &*digest)];
    export("export_without_image_disk", &without, "short").await?;
    let short = std::fs::read(at("short"))?;
    assert_eq!(short.len(), whole.len() - data.len());
    let (before, after) = short.split_at(data.start);
    std::fs::write(at("piped"), [before, &whole[data], after].concat())?;
    host.run("delete", &small).await?;
    assert_eq!(
        host.json("list_snapshots").await?,
        Vec::<serde_json::Value>::new()
    );
    serve_archive(
        &work.path().join("piped"),
        &work.path().join("archive.sock"),
    )?;
    host.run("import_from_socket", &small).await?;
    let snapshots = host.json("list_snapshots").await?;
    assert_eq!(snapshots.len(), 1, "{snapshots:?}");
    assert_eq!(snapshots[0]["name"], "small");
    let vm = host.start("small_restore", &small).await?;
    assert_eq!(host.run("exec", &small).await?.trim(), "restored");
    vm.stop().await;

    // The large one, and a save of a VM that was restored from it.
    let base = [
        ("TAG", "base"),
        ("NAME", "base"),
        ("HOST_IPV6", "2001:db8::1"),
    ];
    host.run("prepare", &base).await?;
    let round = [
        ("TAG", "base"),
        ("NAME", "round"),
        ("HOST_IPV6", "2001:db8::2"),
    ];
    let mut vm = host.start("restore", &round).await?;
    let seen = "from the map\nfrom the map\nfrom the disk\nfrom the disk\nfrom the environment\n\
                user 30001:100\nfrom the host\nfrom its second port";
    assert_eq!(vm.get("10080", "seen")?, seen);
    assert_eq!(vm.get("10080", "hook")?, "2001:db8::2");
    let written = host
        .in_container(
            "round",
            "head -c 50000000 /dev/urandom > /tmp/www/own && sha256sum /tmp/www/own",
        )
        .await?;
    let pid = vm.pid.to_string();
    host.run("save", &[("PID", &pid), ("TAG", "round")]).await?;
    let ended = tokio::time::timeout(Duration::from_secs(60), vm.child.wait()).await;
    ended.context("--stop left the VM running")??;

    let again = [
        ("TAG", "round"),
        ("NAME", "again"),
        ("HOST_IPV6", "2001:db8::3"),
    ];
    let vm = host.start("restore_and_record", &again).await?;
    assert_eq!(vm.get("10080", "hook")?, "2001:db8::3");
    let read = host
        .in_container("again", "sha256sum /tmp/www/own && cat /map/a/note")
        .await?;
    assert_eq!(read, format!("{written}\nfrom the map"));
    vm.stop().await;

    // The next save of the chain gives its parent's memory back while it writes. The snapshot
    // needs nothing of the parent after that. For it fcvm takes over the lock that the VM's
    // fcvm holds. A user whom the kernel does not let do that gets a refusal that leaves the VM
    // running, and saves as before.
    let mut vm = host.start("restore", &again).await?;
    let more = "echo more >> /tmp/www/own && sha256sum /tmp/www/own";
    let written = host.in_container("again", more).await?;
    let pid = vm.pid.to_string();
    let last = [("PID", &*pid), ("TAG", "last"), ("NAME", "last")];
    let saved = host.run("save_and_consume_parent", &last).await;
    if may_take_a_lock_over()? {
        saved?;
    } else {
        let refused = format!("{:#}", saved.unwrap_err());
        assert!(refused.contains("--consume-parent: "), "{refused}");
        assert!(refused.contains(" is kept"), "{refused}");
        assert!(refused.contains("pidfd_getfd needs"), "{refused}");
        host.in_container("again", "true").await?;
        host.run("save", &last).await?;
    }
    let ended = tokio::time::timeout(Duration::from_secs(60), vm.child.wait()).await;
    ended.context("--stop left the VM running")??;
    host.run("delete", &[("TAG", "round")]).await?;
    let last = [
        ("TAG", "last"),
        ("NAME", "last"),
        ("HOST_IPV6", "2001:db8::4"),
    ];
    // Nobody saves this one, so it runs without the record of the pages it writes.
    let vm = host.start("restore_untracked", &last).await?;
    let read = host.in_container("last", "sha256sum /tmp/www/own").await?;
    assert_eq!(read, written);
    vm.stop().await;

    // What a VM of it changed, saved without its memory and disks. The service publishes those
    // files, so the VM starts from a copy of them, on memory that is held once for every VM of
    // `last`.
    let over = [
        ("TAG", "last"),
        ("NAME", "over"),
        ("HOST_IPV6", "2001:db8::5"),
    ];
    let mut vm = host.start("restore", &over).await?;
    let written = host.in_container("over", more).await?;
    let pid = vm.pid.to_string();
    host.run("save_overlay", &[("PID", &pid), ("TAG", "over")])
        .await?;
    let ended = tokio::time::timeout(Duration::from_secs(60), vm.child.wait()).await;
    ended.context("--stop left the VM running")??;
    let overlay = at("overlay");
    std::fs::create_dir(&overlay)?;
    for file in std::fs::read_dir(at("data/snapshots/over"))? {
        let file = file?;
        std::fs::copy(file.path(), Path::new(&overlay).join(file.file_name()))?;
    }
    host.run("delete", &[("TAG", "over")]).await?;
    let (mut holder, memory) = host.hold(&[("TAG", "last")]).await?;
    let import = [("DIR", &*overlay), ("BASE", "last"), ("TAG", "over")];
    host.run("import_overlay", &import).await?;
    let again = [
        ("TAG", "over"),
        ("NAME", "over"),
        ("HOST_IPV6", "2001:db8::6"),
        ("MEMORY", &*memory),
    ];
    let mut vm = host.start("restore_on_held_memory", &again).await?;
    assert_eq!(vm.get("10080", "hook")?, "2001:db8::6");
    let read = host.in_container("over", "sha256sum /tmp/www/own").await?;
    assert_eq!(read, written);

    // That VM is saved as an overlay on `last` too. The list of the pages that it used is for every VM
    // on the held memory, and is beside that memory's snapshot.
    let written = host.in_container("over", more).await?;
    let listed = host.run("prefault_list", &[("NAME", "over")]).await?;
    let listed: serde_json::Value = serde_json::from_str(&listed)?;
    assert_eq!(listed["snapshot"], "last", "{listed}");
    let pid = vm.pid.to_string();
    host.run("save_overlay", &[("PID", &pid), ("TAG", "both")])
        .await?;
    let ended = tokio::time::timeout(Duration::from_secs(60), vm.child.wait()).await;
    ended.context("--stop left the VM running")??;
    for (tag, address) in [("both", "2001:db8::7"), ("last", "2001:db8::8")] {
        let words = [
            ("TAG", tag),
            ("NAME", tag),
            ("HOST_IPV6", address),
            ("MEMORY", &*memory),
        ];
        let vm = host.start("restore_with_the_list", &words).await?;
        assert_eq!(vm.get("10080", "hook")?, address);
        if tag == "both" {
            let read = host.in_container(tag, "sha256sum /tmp/www/own").await?;
            assert_eq!(read, written);
        }
        let log = std::fs::read_to_string(&vm.log)?;
        assert!(log.contains("prefault list: copied"), "{tag} has no list");
        vm.stop().await;
    }
    common::kill_process(holder.id().context("the memory is held no longer")?).await;
    holder.wait().await?;

    let reads = std::fs::read_to_string(at("disk-reads"))?;
    let first = reads.lines().next().context("no disk read is recorded")?;
    let first: serde_json::Value = serde_json::from_str(first)?;
    assert!(first["disk"].is_string(), "{first}");

    let listed = host.list.run_by(None);
    assert_eq!(
        host.ran.take(),
        listed,
        "the commands that ran, and the listed ones"
    );
    Ok(())
}
