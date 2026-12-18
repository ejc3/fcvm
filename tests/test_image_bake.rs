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
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

#[derive(Deserialize)]
struct List {
    env: BTreeMap<String, String>,
    commands: BTreeMap<String, Listed>,
}

#[derive(Deserialize)]
struct Listed {
    #[serde(default)]
    env: BTreeMap<String, String>,
    args: Vec<String>,
}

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
        let listed = self.list.commands.get(step).context("not in the list")?;
        let fill = |text: &String| -> Result<String> {
            let mut text = text.clone();
            for (word, value) in words {
                text = text.replace(&format!("{{{word}}}"), value);
            }
            for (word, value) in &self.words {
                text = text.replace(&format!("{{{word}}}"), value);
            }
            anyhow::ensure!(!text.contains('{'), "{step}: no value for {text}");
            Ok(text)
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

    /// Run `step` to its end and give what it printed.
    async fn run(&self, step: &str, words: Words<'_>) -> Result<String> {
        let started = Instant::now();
        let run = self.command(step, words)?.output();
        let out = tokio::time::timeout(Duration::from_secs(300), run)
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
    checked("podman", &["build", "-q", "-t", &name, context]).await?;
    drop(building);
    let id = checked(
        "podman",
        &["image", "inspect", &name, "--format", "{{.Id}}"],
    )
    .await?;
    let archive = work.join("image.tar");
    fcvm::commands::podman::export_image_archive(&id, &name, &archive, None).await?;
    fcvm::commands::podman::build_storage_image(&archive, store).await?;
    checked("podman", &["rmi", &name]).await?;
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

#[tokio::test]
async fn test_image_bake_snapshots_and_restores_with_the_listed_commands() -> Result<()> {
    fcvm::utils::ensure_sbin_on_path();
    let list = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/image-bake.json"),
    )?;
    // The store's filesystem, where a disk is a reflink.
    let work = tempfile::Builder::new()
        .prefix("image-bake-")
        .tempdir_in(fcvm::paths::data_dir())?;
    let runtime = tempfile::Builder::new().prefix("fb").tempdir_in("/tmp")?;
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
        list: serde_json::from_str(&list)?,
        words: BTreeMap::from([
            ("WORK", work.path().display().to_string()),
            ("DATA", at("data")),
            ("RUNTIME", runtime.path().display().to_string()),
            ("FIRECRACKER", firecracker.display().to_string()),
            ("STORE", store.display().to_string()),
            ("MAP_DIR", at("map")),
            ("DISK_DIR", at("disk")),
            ("ARCHIVE", at("archive")),
            ("HOOK", HOOK.to_string()),
            ("MEM", "4096".to_string()),
            ("ROOTFS_SIZE", "20G".to_string()),
            ("READY_TIMEOUT", "240".to_string()),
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
    let vm = host.start("restore", &again).await?;
    assert_eq!(vm.get("10080", "hook")?, "2001:db8::3");
    let read = host
        .in_container("again", "sha256sum /tmp/www/own && cat /map/a/note")
        .await?;
    assert_eq!(read, format!("{written}\nfrom the map"));
    vm.stop().await;

    let ran = host.ran.take();
    let listed: BTreeSet<String> = host.list.commands.keys().cloned().collect();
    assert_eq!(ran, listed, "a listed command that this test does not run");
    Ok(())
}
