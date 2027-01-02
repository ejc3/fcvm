//! `fcvm proxy`: a VM's TCP connections stay open while the VM moves (`snapshot create --move`,
//! then `snapshot run --proxy`).
//!
//! The proxy has a network namespace of its own, and is another machine to the one the test and
//! its VMs are on. What moves is real: each move stops the VM and its fcvm, and another fcvm
//! restores the snapshot. `make proxy-lab` has two hosts, two proxies and BGP between them.

#![cfg(all(feature = "integration-fast", feature = "privileged-tests"))]

mod common;

use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// A connection to a program that sends back what it gets, kept busy with numbered lines.
struct Echo {
    /// Lines that came back, each the next number.
    back: Arc<AtomicU64>,
    ended: tokio::task::JoinHandle<Result<()>>,
}

impl Echo {
    fn start(stream: TcpStream) -> Self {
        let back = Arc::new(AtomicU64::new(0));
        let seen = back.clone();
        let ended = tokio::spawn(async move {
            let (input, mut output) = stream.into_split();
            let write = async {
                for number in 0u64.. {
                    output.write_all(format!("{number}\n").as_bytes()).await?;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(())
            };
            let read = async {
                let mut lines = BufReader::new(input).lines();
                while let Some(line) = lines.next_line().await? {
                    let next = seen.load(SeqCst);
                    ensure!(
                        line == next.to_string(),
                        "line {next} came back as {line:?}"
                    );
                    seen.store(next + 1, SeqCst);
                }
                anyhow::bail!(
                    "the connection was closed after {} lines",
                    seen.load(SeqCst)
                )
            };
            tokio::select! {
                ended = write => ended,
                ended = read => ended,
            }
        });
        Self { back, ended }
    }

    /// Wait until 20 more lines have come back.
    async fn goes_on(&mut self, what: &str) -> Result<()> {
        let from = self.back.load(SeqCst);
        let more = async {
            while self.back.load(SeqCst) < from + 20 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            _ = more => Ok(()),
            ended = &mut self.ended => match ended? {
                Ok(()) => anyhow::bail!("{what}: the writer ended"),
                Err(error) => Err(error.context(what.to_string())),
            },
            _ = tokio::time::sleep(Duration::from_secs(120)) => anyhow::bail!(
                "{what}: stuck at line {} for 120 s", self.back.load(SeqCst)
            ),
        }
    }
}

async fn fcvm(args: &[&str]) -> Result<std::process::Output> {
    let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
    command.args(args).kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(180), command.output())
        .await
        .with_context(|| format!("fcvm {args:?} did not end"))?
        .context("running fcvm")
}

/// The proxy's machine: a namespace at the other end of a veth pair.
struct Machine {
    name: String,
    /// This end's address, and the other's.
    here: String,
    there: String,
}

impl Machine {
    fn new() -> Result<Self> {
        let id = std::process::id() & 0x7fff;
        let address = |last: u32| {
            let host = id * 4 + last;
            format!(
                "10.{}.{}.{}",
                232 + (host >> 16),
                host >> 8 & 255,
                host & 255
            )
        };
        let machine = Self {
            name: format!("pxm{id}"),
            here: address(1),
            there: address(2),
        };
        let Self { name, here, there } = &machine;
        for command in [
            format!("ip netns add {name}"),
            // With an address of its own: udev gives one that has none another, a moment after the
            // other end has learned the first.
            format!("ip link add {name} address 02:00:00:00:00:01 type veth peer name eth0 netns {name}"),
            format!("ip addr add {here}/30 dev {name}"),
            format!("ip link set {name} up"),
            format!("ip -n {name} addr add {there}/30 dev eth0"),
            format!("ip -n {name} link set eth0 up"),
            format!("ip -n {name} link set lo up"),
            format!("ip netns exec {name} sysctl -qw net.ipv4.ip_forward=1"),
        ] {
            let words: Vec<_> = command.split(' ').collect();
            let status = std::process::Command::new(words[0])
                .args(&words[1..])
                .status()?;
            ensure!(status.success(), "{command}: {status}");
        }
        Ok(machine)
    }

    /// Start the proxy, and wait until it serves.
    async fn proxy(&self, directory: &std::path::Path) -> Result<tokio::process::Child> {
        let mut command = tokio::process::Command::new("nsenter");
        command
            .arg(format!("--net=/run/netns/{}", self.name))
            .arg(common::find_fcvm_binary()?)
            .args(["proxy", "serve", "--nat", "--resolver", &self.here])
            .args(["--listen", &format!("{}:7443", self.there)])
            .arg("--proxy-tls")
            .arg(directory.join("tls/proxy"))
            .arg("--store")
            .arg(directory.join("store"))
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);
        common::set_test_pdeathsig(&mut command);
        let mut proxy = command.spawn().context("starting the proxy")?;
        let mut ready = String::new();
        BufReader::new(proxy.stdout.take().unwrap())
            .read_line(&mut ready)
            .await?;
        ensure!(ready.contains("listening"), "the proxy said {ready:?}");
        Ok(proxy)
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        // The veth pair goes with it.
        let _ = std::process::Command::new("ip")
            .args(["netns", "del", &self.name])
            .status();
    }
}

/// A connection the guest opened, one a client opened to its published port and one that stays
/// silent all outlast two moves and a proxy that is killed, with every line in its place. Then
/// what must be refused is: the snapshot that was moved from already, and a restore of one
/// without the proxy. The VM's end frees its address.
///
/// Before the moves, Ctrl-C ends a `--move` that holds the VM paused, and the VM and its
/// connections go on (#3337). Before that was fixed the VM stayed paused.
#[tokio::test]
async fn a_vms_connections_outlast_its_moves_and_its_proxy() -> Result<()> {
    let (name, _, tag, _) = common::unique_names("proxy-move");
    // The guest's own pull would go through the proxy, whose machine has no way out.
    let image = format!("localhost/proxy-move-{}", std::process::id());
    // The VMs are gone with the test's own processes when this has run.
    let done = move_twice(&name, &tag, &image).await;
    for hop in 1..=2 {
        let snapshot = fcvm::paths::snapshot_dir().join(format!("{tag}-{hop}"));
        let _ = tokio::fs::remove_dir_all(snapshot).await;
    }
    let _ = common::podman_remove(&["untag", &image]).await;
    done
}

/// SIGINT for a `--move` that is held between the save of its VM and the VM's end.
async fn interrupt_a_move(pid: u32, tag: &str) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let release = directory.path().join("release");
    let tag = format!("{tag}-interrupted");
    let mut command = tokio::process::Command::new(common::find_fcvm_binary()?);
    command
        .args(["snapshot", "create", "--pid", &pid.to_string()])
        .args(["--tag", &tag, "--move"])
        .env(
            "FCVM_FAILPOINT",
            format!(
                "snapshot.post_save_pre_resume:block_until_file:{}",
                release.display()
            ),
        )
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    common::set_test_pdeathsig(&mut command);
    let mut create = command.spawn()?;
    let mut lines = BufReader::new(create.stderr.take().unwrap()).lines();
    let mut said = String::new();
    let ended = async {
        while let Some(line) = lines.next_line().await? {
            if line.contains("FAILPOINT snapshot.post_save_pre_resume reached") {
                // SAFETY: kill(2) on a child that has not been waited for.
                unsafe { libc::kill(create.id().unwrap() as libc::pid_t, libc::SIGINT) };
            }
            if line.contains("SIGINT: no snapshot will be made") {
                std::fs::write(&release, "")?;
            }
            said += &line;
            said.push('\n');
        }
        anyhow::Ok(create.wait().await?)
    };
    let status = tokio::time::timeout(Duration::from_secs(120), ended)
        .await
        .context("the interrupted move did not end")??;
    ensure!(!status.success(), "the interrupted move succeeded: {said}");
    let snapshot = fcvm::paths::snapshot_dir().join(&tag);
    ensure!(!snapshot.exists(), "the interrupted move left a snapshot");
    Ok(())
}

async fn move_twice(name: &str, tag: &str, image: &str) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let directory = directory.path();
    let path = |name: &str| directory.join(name).to_str().unwrap().to_string();
    let made = fcvm(&["proxy", "certs", &path("tls"), "--host", "one"]).await?;
    ensure!(made.status.success(), "proxy certs: {made:?}");

    for step in [
        vec!["pull", "--quiet", common::TEST_IMAGE],
        vec!["tag", common::TEST_IMAGE, image],
    ] {
        let mut podman = tokio::process::Command::new("podman");
        let done = podman.args(&step).output().await?;
        ensure!(done.status.success(), "podman {step:?}: {done:?}");
    }

    let machine = Machine::new()?;
    let mut proxy = machine.proxy(directory).await?;
    let outgoing = TcpListener::bind((machine.here.as_str(), 0)).await?;
    let silent = TcpListener::bind((machine.here.as_str(), 0)).await?;

    let address = format!("{}:7443", machine.there);
    let tls = path("tls/one");
    let through = ["--proxy", &address, "--proxy-tls", &tls];
    let script = format!(
        "nc {here} {} -e cat & nc {here} {} -e cat & exec nc -lk -p 80 -e cat",
        outgoing.local_addr()?.port(),
        silent.local_addr()?.port(),
        here = machine.here,
    );
    let mut run = vec!["podman", "run", "--name", name];
    run.extend(["--publish", "0.0.0.0:8080:80"]);
    run.extend(through);
    run.extend([image, "sh", "-c", &script]);
    let (mut first, mut pid) = common::spawn_fcvm(&run).await?;

    let (outgoing, mut silent) = tokio::select! {
        both = async { tokio::try_join!(outgoing.accept(), silent.accept()) } => {
            let ((outgoing, _), (silent, _)) = both.context("accepting the guest")?;
            (outgoing, silent)
        }
        ended = first.wait() => anyhow::bail!("the VM ended before it connected: {ended:?}"),
        _ = tokio::time::sleep(Duration::from_secs(180)) => {
            anyhow::bail!("the guest did not connect in 180 s")
        }
    };
    let mut outgoing = Echo::start(outgoing);
    outgoing.goes_on("the guest's connection").await?;
    let client = TcpStream::connect((machine.there.as_str(), 8080)).await?;
    let mut incoming = Echo::start(client);
    incoming.goes_on("the published port").await?;

    // The port is published at the proxy's address. A neighbour of its machine must not reach the
    // VM's own address by sending to that.
    let vms = std::fs::read_dir(directory.join("store"))?;
    let names = vms.map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()));
    let names: Vec<String> = names.collect::<Result<_>>()?;
    let vm = names.iter().find_map(|name| name.strip_suffix(".json"));
    let vm = vm.context("the VM has no document")?;
    let Machine {
        name: link, there, ..
    } = &machine;
    let to_vm = ["route", "add", vm, "via", there, "dev", link];
    let routed = std::process::Command::new("ip").args(to_vm).status()?;
    ensure!(routed.success(), "ip {to_vm:?}: {routed}");
    let past = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect((vm, 80))).await;
    ensure!(
        !matches!(past, Ok(Ok(_))),
        "a neighbour reached the VM's own address"
    );

    // A move whose save fails: the VM runs on here, with its connections.
    let (here, lost) = (pid.to_string(), format!("{tag}-lost"));
    let create = [
        "snapshot", "create", "--pid", &here, "--tag", &lost, "--move",
    ];
    let failing = [("FCVM_FAILPOINT", "snapshot.disk_copy:fail:no")];
    let (mut create, _) = common::spawn_fcvm_with_env(&create, &failing).await?;
    ensure!(!create.wait().await?.success(), "the save did not fail");
    interrupt_a_move(pid, tag).await?;
    for (connection, what) in [
        (&mut outgoing, "the guest's connection"),
        (&mut incoming, "the published port"),
    ] {
        let what = format!("{what} after a move that failed and one interrupted");
        connection.goes_on(&what).await?;
    }

    let mut moved = Vec::new();
    for hop in 1..=2 {
        let tag = format!("{tag}-{hop}");
        let create = [
            "snapshot",
            "create",
            "--pid",
            &pid.to_string(),
            "--tag",
            &tag,
            "--move",
        ];
        let created = fcvm(&create).await?;
        let said = String::from_utf8_lossy(&created.stderr);
        ensure!(created.status.success(), "move {hop}: {said}");
        assert!(
            !said.contains("write-set probe"),
            "a copy was started: {said}"
        );
        if hop == 2 {
            // While the VM is nowhere, and without a word to anybody.
            proxy.kill().await?;
            proxy = machine.proxy(directory).await?;
        }
        let clone = format!("{name}-{hop}");
        let mut restore = vec!["snapshot", "run", "--snapshot", &tag, "--name", &clone];
        restore.extend(through);
        let (child, next) = common::spawn_fcvm(&restore).await?;
        pid = next;
        for (connection, what) in [
            (&mut outgoing, "the guest's connection"),
            (&mut incoming, "the published port"),
        ] {
            connection
                .goes_on(&format!("{what} after move {hop}"))
                .await?;
        }
        moved.push((tag, child));
    }
    proxy.kill().await?;
    let _proxy = machine.proxy(directory).await?;
    for (connection, what) in [
        (&mut outgoing, "the guest's connection"),
        (&mut incoming, "the published port"),
    ] {
        connection
            .goes_on(&format!("{what} after the proxy was killed"))
            .await?;
    }
    silent.write_all(b"still there?\n").await?;
    let mut answer = [0; 13];
    tokio::time::timeout(Duration::from_secs(120), silent.read_exact(&mut answer))
        .await
        .context("the silent connection did not answer")??;
    assert_eq!(&answer, b"still there?\n");

    // The first snapshot's connections have moved on, and nobody else can have them.
    let (old, late) = (&moved[0].0, format!("{name}-late"));
    let mut again = vec!["snapshot", "run", "--snapshot", old, "--name", &late];
    let without = fcvm(&again).await?;
    again.extend(through);
    let with = fcvm(&again).await?;
    for (output, why) in [
        (without, "restore it with --proxy"),
        (with, "has run already"),
    ] {
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && said.contains(why),
            "{why}: {said}"
        );
    }
    outgoing
        .goes_on("the guest's connection after the refused restore")
        .await?;

    let (_, mut last) = moved.pop().unwrap();
    common::kill_process(pid).await;
    last.wait().await?;
    let forgotten = fcvm(&["proxy", "forget", "--store", &path("store"), "--ended"]).await?;
    let said = String::from_utf8_lossy(&forgotten.stdout);
    assert!(
        forgotten.status.success() && said.starts_with("100.64."),
        "the VM's end did not reach its document: {forgotten:?}"
    );
    Ok(())
}
