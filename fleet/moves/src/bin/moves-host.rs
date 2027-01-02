//! What the director may have a machine of the moves demo do (docs/fleet/moves.md). It is the one
//! program that the director's ssh key may start, and the command is a word with numbers or an
//! address. Answers are one line of JSON.

use std::fs::{File, TryLockError};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Host(Host),
    Proxy(Proxy),
}

#[derive(Deserialize)]
struct Host {
    fcvm: PathBuf,
    /// fcvm's data directory.
    data: PathBuf,
    /// The options that connect a VM to the proxies.
    proxy: Vec<String>,
    /// The snapshot every VM starts from. `snapshot hold` of it writes its line to `held`.
    base: String,
    held: PathBuf,
    /// Starts this program on the other host.
    peer: Vec<String>,
    work: PathBuf,
}

#[derive(Deserialize)]
struct Proxy {
    /// The two builds, and the link to the one that the unit starts.
    builds: [PathBuf; 2],
    current: PathBuf,
    store: String,
    restart: Vec<String>,
    kill: Vec<String>,
}

const NAME: &str = "moves";
/// Locks that the processes of the VM, and those that save it, hold.
const RUNS: &str = "runs";
const SAVING: &str = "saving";

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let config = args.next().context("usage: moves-host CONFIG COMMAND")?;
    let config = std::fs::read(&config).with_context(|| config.clone())?;
    // What an ssh client asks for, when sshd starts this for it.
    let words: Vec<String> = match std::env::var("SSH_ORIGINAL_COMMAND") {
        Ok(asked) => asked.split_whitespace().map(str::to_string).collect(),
        Err(_) => args.collect(),
    };
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let answer = match (serde_json::from_slice(&config)?, &words[..]) {
        (Role::Host(host), ["status", look]) => host.status(look.parse()?)?,
        (Role::Host(host), ["start", look]) => host.run(look.parse()?, None)?,
        (Role::Host(host), ["run", look, tag]) => host.run(look.parse()?, Some(tag.parse()?))?,
        (Role::Host(host), ["save", look, tag]) => host.save(look.parse()?, tag.parse()?)?,
        (Role::Host(host), ["send", tag]) => host.send(tag.parse()?)?,
        (Role::Host(host), ["take", tag]) => host.take(tag.parse()?)?,
        (Role::Host(host), ["drop-before", tag]) => host.drop_before(tag.parse()?)?,
        (Role::Host(host), ["certificate"]) => host.certificate()?,
        (Role::Proxy(proxy), ["status"]) => proxy.status(None)?,
        (Role::Proxy(proxy), ["status", address]) => proxy.status(Some(address.parse()?))?,
        (Role::Proxy(proxy), ["swap", build]) => proxy.swap(build)?,
        (Role::Proxy(proxy), ["kill"]) => {
            done(Command::new(&proxy.kill[0]).args(&proxy.kill[1..]))?
        }
        (Role::Proxy(proxy), ["forget", address]) => proxy.forget(address.parse()?)?,
        _ => bail!("no such command here: {words:?}"),
    };
    println!("{answer}");
    Ok(())
}

/// The snapshot with this number.
fn name(tag: u64) -> String {
    format!("m-{tag}")
}

fn output(command: &mut Command) -> Result<Vec<u8>> {
    let done = command.stdin(Stdio::null()).output()?;
    ensure!(
        done.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&done.stderr).trim()
    );
    Ok(done.stdout)
}

fn done(command: &mut Command) -> Result<Value> {
    output(command).map(|_| json!({}))
}

impl Host {
    fn fcvm(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.fcvm);
        command.args(args).env("FCVM_DATA_DIR", &self.data);
        command
    }

    fn snapshots(&self) -> PathBuf {
        self.data.join("snapshots")
    }

    /// The numbers of the saved snapshots.
    fn saved(&self) -> Result<Vec<u64>> {
        let mut saved = Vec::new();
        for entry in std::fs::read_dir(self.snapshots())? {
            let name = entry?.file_name();
            saved.extend(
                name.to_str()
                    .and_then(|name| name.strip_prefix("m-")?.parse::<u64>().ok()),
            );
        }
        Ok(saved)
    }

    /// A lock that its holder's children hold with it, so the kernel gives it up when the last of them
    /// has ended. `None` if somebody has it.
    fn hold(&self, what: &str) -> Result<Option<File>> {
        let file = File::options()
            .create(true)
            .append(true)
            .open(self.work.join(what))?;
        // SAFETY: a plain flag on a descriptor that is open.
        ensure!(
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) } == 0,
            "fcntl"
        );
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// The number of the last look, under a lock: between a look and what follows from it nothing else
    /// begins here (`verify/DirectorVerify`).
    fn looked(&self) -> Result<(File, u64)> {
        let path = self.work.join("look");
        let mut file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        file.lock()?;
        let mut last = String::new();
        file.read_to_string(&mut last)?;
        let last = match last.trim() {
            "" => 0,
            last => last
                .parse()
                .with_context(|| format!("the last look is {last:?}"))?,
        };
        Ok((file, last))
    }

    /// Only what follows from the last look is done.
    fn heed(&self, look: u64) -> Result<File> {
        let (lock, last) = self.looked()?;
        ensure!(look == last, "look {look} is over: the last was {last}");
        Ok(lock)
    }

    fn status(&self, look: u64) -> Result<Value> {
        let (lock, last) = self.looked()?;
        if look <= last {
            return Ok(json!({"after": last}));
        }
        // In one write, and never shorter than the one before, so that no crash leaves half of it.
        lock.write_all_at(format!("{look:020}").as_bytes(), 0)?;
        let saving = self.hold(SAVING)?.is_none();
        let runs = self.hold(RUNS)?.is_none();
        let vm = if runs { self.vm()? } else { None };
        let (busy, base) = (saving || (runs && vm.is_none()), self.held().is_ok());
        Ok(json!({"vm": vm, "busy": busy, "saved": self.saved()?, "base": base}))
    }

    /// The VM, once its guest runs.
    fn vm(&self) -> Result<Option<Value>> {
        let listed: Value = serde_json::from_slice(&output(&mut self.fcvm(&["ls", "--json"]))?)?;
        let vm = listed.as_array().into_iter().flatten().find(|vm| {
            vm["name"] == NAME && vm["status"] != "stopped" && vm["lifecycle_ready"] == true
        });
        let address = vm.map(|vm| &vm["config"]["network"]["proxy"]["address"]);
        Ok(address
            .filter(|address| address.is_string())
            .map(|address| json!({"address": address})))
    }

    fn held(&self) -> Result<String> {
        let line = std::fs::read(&self.held).context("the base is not held")?;
        let line: Value = serde_json::from_slice(&line)?;
        let path = line["memory_base"].as_str().context("no memory_base")?;
        ensure!(Path::new(path).exists(), "the base is no longer held");
        Ok(path.to_string())
    }

    /// Restore a snapshot, or the base as a new VM, and leave it running. Returns once its guest runs,
    /// or with what fcvm said when it did not start.
    fn run(&self, look: u64, tag: Option<u64>) -> Result<Value> {
        let lock = self.heed(look)?;
        let runs = self.hold(RUNS)?.context("a VM runs here")?;
        drop(lock);
        let held = self.held()?;
        let snapshot = tag.map_or(self.base.clone(), name);
        let log = self.work.join("run.log");
        let mut command = self.fcvm(&["snapshot", "run", "--snapshot", &snapshot]);
        command.args(["--memory-base", &held, "--name", NAME]);
        command
            .args(&self.proxy)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        command.stderr(File::create(&log)?);
        // The VM outlives the ssh session that started it.
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            command.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            })
        };
        let mut child = command.spawn()?;
        // The VM holds it from here on.
        drop(runs);
        for line in BufReader::new(child.stdout.take().context("stdout")?).lines() {
            let record: Value = serde_json::from_str(&line?).unwrap_or_default();
            if record["status"] == "restored" {
                return Ok(json!({}));
            }
        }
        let status = child.wait()?;
        let said = std::fs::read_to_string(&log)?;
        Ok(json!({"failed": format!("{snapshot} did not start ({status}): {}", tail(&said))}))
    }

    fn save(&self, look: u64, tag: u64) -> Result<Value> {
        let lock = self.heed(look)?;
        let _saving = self.hold(SAVING)?.context("the VM is being saved")?;
        drop(lock);
        done(&mut self.fcvm(&[
            "snapshot",
            "create",
            NAME,
            "--tag",
            &name(tag),
            "--move",
            "--overlay",
        ]))
    }

    fn send(&self, tag: u64) -> Result<Value> {
        let what = &name(tag);
        let mut tar = Command::new("tar");
        tar.arg("-C")
            .arg(self.snapshots().join(what))
            .args(["-c", "."]);
        let mut tar = tar.stdout(Stdio::piped()).spawn()?;
        let mut peer = Command::new(&self.peer[0]);
        peer.args(&self.peer[1..]).args(["take", &tag.to_string()]);
        let taken = peer.stdin(tar.stdout.take().context("stdout")?).output()?;
        ensure!(
            tar.wait()?.success() && taken.status.success(),
            "the other host did not take {what}: {}",
            tail(&String::from_utf8_lossy(&taken.stderr))
        );
        Ok(json!({}))
    }

    /// Install the overlay on stdin on the base.
    fn take(&self, tag: u64) -> Result<Value> {
        let what = &name(tag);
        let place = self.work.join("incoming").join(what);
        remove(&place)?;
        std::fs::create_dir_all(&place)?;
        let unpacked = Command::new("tar")
            .arg("-C")
            .arg(&place)
            .arg("-x")
            .status()?;
        ensure!(unpacked.success(), "tar: {unpacked}");
        // A copy that an earlier try left behind.
        remove(&self.snapshots().join(what))?;
        let mut import = self.fcvm(&["snapshot", "import", "--on", &self.base, "--tag", what]);
        let imported = done(import.arg("--overlay").arg(&place));
        remove(&place)?;
        imported
    }

    fn drop_before(&self, tag: u64) -> Result<Value> {
        for old in self.saved()?.into_iter().filter(|old| *old < tag) {
            remove(&self.snapshots().join(name(old)))?;
        }
        // What fcvm locks each of them with stays when they go. A number is not used again.
        for entry in std::fs::read_dir(self.snapshots())? {
            let path = entry?.path();
            let file = path.file_name().and_then(|file| file.to_str());
            let of = file.and_then(|file| {
                file.strip_suffix(".lock")
                    .or(file.strip_suffix(".stage-lock"))
            });
            let of = of.and_then(|of| of.strip_prefix("m-")?.parse::<u64>().ok());
            if of.is_some_and(|of| of < tag) {
                std::fs::remove_file(path)?;
            }
        }
        Ok(json!({}))
    }

    /// Put the certificate on stdin into the VM: two PEM files as JSON.
    fn certificate(&self) -> Result<Value> {
        let mut pair = Vec::new();
        std::io::stdin().take(1 << 16).read_to_end(&mut pair)?;
        let pair: Value = serde_json::from_slice(&pair)?;
        for part in ["cert", "key"] {
            let pem = pair[part].as_str().with_context(|| format!("no {part}"))?;
            // By a rename, so the guest never reads half a file.
            let script = format!("umask 077; cat > /tls/new && mv /tls/new /tls/{part}.pem");
            let mut exec = self.fcvm(&["exec", "--name", NAME, "-i", "--", "sh", "-c", &script]);
            let mut exec = exec.stdin(Stdio::piped()).stdout(Stdio::null()).spawn()?;
            exec.stdin
                .take()
                .context("stdin")?
                .write_all(pem.as_bytes())?;
            let status = exec.wait()?;
            ensure!(status.success(), "the VM did not take the {part}: {status}");
        }
        Ok(json!({}))
    }
}

fn remove(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| path.display().to_string())
        }
        _ => Ok(()),
    }
}

fn tail(text: &str) -> &str {
    let text = text.trim_end();
    let mut from = text.len().saturating_sub(600);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    &text[from..]
}

impl Proxy {
    /// `tunnel` says whether the VM's host has a tunnel here, which the metric of the VM's route tells
    /// (docs/proxy.md). A route without one has the worst.
    fn status(&self, address: Option<std::net::Ipv4Addr>) -> Result<Value> {
        let name = |build: PathBuf| -> Result<String> {
            let name = build.file_name().context("no build")?;
            Ok(name.to_string_lossy().into_owned())
        };
        let (build, other) = (name(self.now()?)?, name(self.other()?)?);
        let mut tunnel = false;
        if let Some(address) = address {
            let mut ip = Command::new("ip");
            let routes = output(ip.args(["-j", "route", "show", "table", "118"]))?;
            let routes: Value = serde_json::from_slice(&routes)?;
            tunnel = routes.as_array().into_iter().flatten().any(|route| {
                route["dst"] == address.to_string()
                    && route["metric"]
                        .as_u64()
                        .is_some_and(|metric| metric < u64::from(u32::MAX) - 1)
            });
        }
        Ok(json!({"build": build, "other": other, "tunnel": tunnel}))
    }

    fn now(&self) -> Result<PathBuf> {
        std::fs::canonicalize(&self.current).context("no build is current")
    }

    /// The build that an upgrade starts.
    fn other(&self) -> Result<PathBuf> {
        let now = self.now()?;
        for build in &self.builds {
            let build = std::fs::canonicalize(build)?;
            if build != now {
                return Ok(build);
            }
        }
        bail!("no other build")
    }

    /// Have this build run, in place of the other or started anew.
    fn swap(&self, to: &str) -> Result<Value> {
        let named = |build: &&PathBuf| build.file_name().is_some_and(|name| name == to);
        let next = [self.now()?, self.other()?];
        let next = next
            .iter()
            .find(named)
            .with_context(|| format!("no build {to}"))?;
        let link = self.current.with_extension("new");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(next, &link)?;
        std::fs::rename(&link, &self.current)?;
        done(Command::new(&self.restart[0]).args(&self.restart[1..]))?;
        self.status(None)
    }

    fn forget(&self, address: std::net::Ipv4Addr) -> Result<Value> {
        let mut forget = Command::new(self.current.join("fcvm"));
        forget.args(["proxy", "forget", "--store", &self.store, "--force"]);
        done(forget.arg(address.to_string()))
    }
}
