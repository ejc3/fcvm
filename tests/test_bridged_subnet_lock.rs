//! A bridged start runs no program while it holds `bridged-subnet.lock` (#2204).
//!
//! The lock is host-wide: every bridged start on the host takes it, a cold boot once
//! (`BridgedNetwork::setup`, subnet selection) and a clone twice (that, and
//! `veth::add_host_route_to_guest`). Whatever a start does while it holds it, no other
//! bridged start can do its own. A child program is a fork and an exec, about 2 ms each as
//! traced, and three of the fifteen a start used to run were dumps of every address on the
//! host, which grow with the VMs alive.
//!
//! The test starts a bridged cold boot and a bridged clone under `strace -f -y`, finds each
//! hold in the log (from the `flock(.., LOCK_EX)` on the lock file to the `close` of that
//! descriptor) and fails on any program a process of the start became inside one. It also
//! fails when the log shows fewer holds than the start must take, so a log the parser could
//! not read is not a pass.

#[cfg(feature = "privileged-tests")]
mod common;

use anyhow::{bail, ensure, Result};

/// The lock this test is about, as its file name.
const LOCK: &str = "bridged-subnet.lock";

/// One hold of the lock: the programs exec'd while it was held.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Hold {
    programs: Vec<String>,
}

/// A call strace logged the start of and not yet the end, by process.
enum Pending {
    Lock,
    Unlock,
    Exec(String),
    Other,
}

/// The path strace printed (`-y`) for a call's first argument, `9</run/x/y.lock>`.
fn descriptor_path(args: &str) -> Option<&str> {
    let start = args.find('<')?;
    let end = args[start..].find('>')? + start;
    Some(&args[start + 1..end])
}

/// The program of an `execve` line: its first argument, a quoted path.
fn exec_program(args: &str) -> String {
    args.strip_prefix('"')
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("?")
        .to_string()
}

/// The holds of [`LOCK`] in a log of `strace -f -y -e trace=execve,flock,close`.
fn holds_of(log: &str) -> Result<Vec<Hold>> {
    let mut holds: Vec<Hold> = Vec::new();
    let mut held = false;
    let mut pending: std::collections::HashMap<u32, Pending> = Default::default();
    // Only whole lines: the log of a process still running can end mid-line.
    let whole = match log.rfind('\n') {
        Some(end) => &log[..=end],
        None => "",
    };
    for line in whole.lines() {
        let Some((pid, rest)) = line.split_once(' ') else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        let rest = rest.trim_start();
        // What the call was and how it ended, joining a split call to its start.
        let (call, result) = if let Some(resumed) = rest.strip_prefix("<... ") {
            let Some(name_end) = resumed.find(" resumed>") else {
                bail!("unreadable resumed call: {line}");
            };
            let Some(started) = pending.remove(&pid) else {
                continue;
            };
            let result = resumed.rsplit_once(" = ").map(|(_, r)| r.trim());
            let _ = name_end;
            (started, result)
        } else if let Some((name, args)) = rest.split_once('(') {
            let started = match name {
                "flock" => {
                    let is_lock = descriptor_path(args).is_some_and(|p| p.ends_with(LOCK));
                    if is_lock && args.contains("LOCK_EX") {
                        Pending::Lock
                    } else {
                        Pending::Other
                    }
                }
                "close" => {
                    if descriptor_path(args).is_some_and(|p| p.ends_with(LOCK)) {
                        Pending::Unlock
                    } else {
                        continue;
                    }
                }
                "execve" => Pending::Exec(exec_program(args)),
                _ => continue,
            };
            if args.ends_with("<unfinished ...>") {
                pending.insert(pid, started);
                continue;
            }
            (started, args.rsplit_once(" = ").map(|(_, r)| r.trim()))
        } else {
            continue;
        };
        match (call, result) {
            (Pending::Lock, Some("0")) => {
                ensure!(
                    !held,
                    "the lock was taken twice without a close between: {line}"
                );
                held = true;
                holds.push(Hold::default());
            }
            (Pending::Unlock, Some("0")) => held = false,
            (Pending::Exec(program), Some("0")) if held => {
                holds
                    .last_mut()
                    .expect("a hold is open")
                    .programs
                    .push(program);
            }
            _ => {}
        }
    }
    Ok(holds)
}

#[test]
fn a_program_run_inside_a_hold_is_found_and_one_outside_is_not() {
    let log = "\
100 execve(\"/usr/bin/fcvm\", [\"fcvm\"], 0xffff /* 5 vars */) = 0
101 flock(9</run/fcvm-net/bridged-subnet.lock>, LOCK_EX <unfinished ...>
102 execve(\"/usr/sbin/iptables\", [\"iptables\"], 0xffff /* 5 vars */) = 0
101 <... flock resumed>) = 0
103 execve(\"/usr/sbin/ip\", [\"ip\", \"-o\", \"addr\", \"show\"], 0xffff /* 5 vars */ <unfinished ...>
103 <... execve resumed>) = 0
104 execve(\"/usr/sbin/nope\", [\"nope\"], 0xffff /* 5 vars */) = -1 ENOENT (No such file or directory)
100 close(9</run/fcvm-net/bridged-subnet.lock>) = 0
105 execve(\"/usr/sbin/sysctl\", [\"sysctl\"], 0xffff /* 5 vars */) = 0
100 flock(10</run/fcvm-net/bridged-subnet.lock>, LOCK_EX) = 0
100 flock(11</run/fcvm-net/bridged-nat.lock>, LOCK_EX) = 0
100 close(10</run/fcvm-net/bridged-subnet.lock>) = 0
106 execve(\"/usr/sbin/ip\", [\"ip\"], 0xffff /* 5 vars */) = 0
100 flock(10</run/fcvm-net/bridged-subnet.lock>, LOCK_EX) = 0
107 execve(\"/usr/sbin/ip\", [\"ip\"], 0xff";
    let holds = holds_of(log).unwrap();
    assert_eq!(
        holds,
        vec![
            Hold {
                programs: vec!["/usr/sbin/ip".into()]
            },
            Hold::default(),
            Hold::default(),
        ]
    );
}

/// A close of the lock that strace splits (another thread of the process was in a call when
/// it began) ends the hold when it resumes with 0 (codex review of #2204).
#[test]
fn a_split_close_of_the_lock_ends_the_hold() {
    let log = "\
100 flock(9</run/fcvm-net/bridged-subnet.lock>, LOCK_EX) = 0
100 close(9</run/fcvm-net/bridged-subnet.lock> <unfinished ...>
101 execve(\"/usr/sbin/ip\", [\"ip\"], 0xffff /* 5 vars */) = 0
100 <... close resumed>) = 0
102 execve(\"/usr/sbin/iptables\", [\"iptables\"], 0xffff /* 5 vars */) = 0
100 flock(9</run/fcvm-net/bridged-subnet.lock>, LOCK_EX) = 0
100 close(9</run/fcvm-net/bridged-subnet.lock>) = 0
";
    let holds = holds_of(log).unwrap();
    assert_eq!(
        holds,
        vec![
            Hold {
                programs: vec!["/usr/sbin/ip".into()]
            },
            Hold::default(),
        ]
    );
}

/// The invariant on real starts.
#[cfg(feature = "privileged-tests")]
mod starts {
    use super::*;
    use crate::common;
    use anyhow::Context;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    const HEALTHY: &str = "VM healthy, switching to";

    fn tracer(log: &Path) -> Vec<String> {
        [
            "strace",
            "-D",
            "-f",
            "-y",
            "-s",
            "4096",
            "-e",
            "trace=execve,flock,close",
            "-o",
        ]
        .iter()
        .map(|arg| arg.to_string())
        .chain([log.display().to_string()])
        .collect()
    }

    async fn wait_for_line(
        log: &Path,
        needle: &str,
        child: &mut tokio::process::Child,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            if std::fs::read_to_string(log).is_ok_and(|text| text.contains(needle)) {
                return Ok(());
            }
            if let Some(status) = child.try_wait()? {
                bail!(
                    "fcvm exited ({status}) before {needle:?}; log {}",
                    log.display()
                );
            }
            ensure!(
                Instant::now() < deadline,
                "no {needle:?} in {} after 300 s",
                log.display()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Start `args` under strace, wait until it is healthy, and return it with its trace.
    async fn traced_start(
        name: &str,
        args: &[&str],
        env: &[(&str, &str)],
        running: &mut Vec<(tokio::process::Child, u32)>,
    ) -> Result<(u32, PathBuf)> {
        std::fs::create_dir_all(common::TEST_LOG_DIR)?;
        let trace = Path::new(common::TEST_LOG_DIR).join(format!("{name}.strace"));
        let wrapper = tracer(&trace);
        let wrapper: Vec<&str> = wrapper.iter().map(String::as_str).collect();
        let (child, pid, log) =
            common::spawn_fcvm_under_with_env_and_log_path(&wrapper, args, env).await?;
        running.push((child, pid));
        let (child, _) = running.last_mut().expect("just pushed");
        wait_for_line(&log, HEALTHY, child).await?;
        Ok((pid, trace))
    }

    fn check(name: &str, trace: &Path, at_least: usize) -> Result<()> {
        let text = std::fs::read(trace).with_context(|| format!("reading {}", trace.display()))?;
        let holds = holds_of(&String::from_utf8_lossy(&text))?;
        ensure!(
            holds.len() >= at_least,
            "{name}: the trace {} shows {} holds of {LOCK}, and the start takes it at least \
             {at_least} times: the log was not read",
            trace.display(),
            holds.len()
        );
        let inside: Vec<_> = holds
            .iter()
            .enumerate()
            .filter(|(_, hold)| !hold.programs.is_empty())
            .collect();
        ensure!(
            inside.is_empty(),
            "{name}: programs run while {LOCK} was held, by hold: {inside:?} (trace {}). \
             Every other bridged start on the host waits for them.",
            trace.display()
        );
        println!("{name}: {} holds of {LOCK}, no program inside", holds.len());
        Ok(())
    }

    #[tokio::test]
    async fn a_bridged_start_runs_no_program_while_it_holds_the_subnet_lock() -> Result<()> {
        // SAFETY: geteuid has no preconditions.
        ensure!(
            unsafe { libc::geteuid() } == 0,
            "bridged networking needs root; run with make test-root"
        );
        let (base, clone, snapshot, _) = common::unique_names("subnet-lock");
        let env: Vec<(&str, &str)> = Vec::new();
        let mut running: Vec<(tokio::process::Child, u32)> = Vec::new();
        let result = async {
            let (pid, trace) = traced_start(
                &base,
                &[
                    "podman",
                    "run",
                    "--name",
                    &base,
                    "--network",
                    "bridged",
                    "--no-snapshot",
                    common::TEST_IMAGE,
                ],
                &env,
                &mut running,
            )
            .await?;
            let fcvm = common::find_fcvm_binary()?;
            let created = tokio::process::Command::new(&fcvm)
                .args([
                    "snapshot",
                    "create",
                    "--pid",
                    &pid.to_string(),
                    "--tag",
                    &snapshot,
                ])
                .kill_on_drop(true)
                .output()
                .await?;
            ensure!(
                created.status.success(),
                "snapshot create failed: {}",
                String::from_utf8_lossy(&created.stderr)
            );
            let (_, clone_trace) = traced_start(
                &clone,
                &["snapshot", "run", "--snapshot", &snapshot, "--name", &clone],
                &env,
                &mut running,
            )
            .await?;
            // Stopped before the traces are read, so strace has written every line.
            for (mut child, pid) in running.drain(..) {
                common::kill_process(pid).await;
                let _ = child.wait().await;
            }
            check("cold boot", &trace, 1)?;
            // Subnet selection, then the host route to the guest.
            check("clone", &clone_trace, 2)
        }
        .await;
        for (mut child, pid) in running.drain(..) {
            common::kill_process(pid).await;
            let _ = child.wait().await;
        }
        let _ = tokio::process::Command::new(common::find_fcvm_binary()?)
            .args(["snapshots", "delete", &snapshot])
            .output()
            .await;
        result
    }
}
