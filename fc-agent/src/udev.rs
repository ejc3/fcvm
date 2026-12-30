//! udevd's idle workers, retired before the startup snapshot of a fresh VM.
//!
//! systemd-udevd handles each device event in a worker process and keeps the idle ones for
//! 3 s after the last event. A VM's first healthy moment falls inside those 3 s, so its
//! startup snapshot held 10 idle workers, and every clone restored from it ran their exits:
//! 4.3 to 5.5 MiB of private memory, 2 to 3 s after the restore.
//!
//! The workers are ended by udevd itself, not by a signal from here. A worker takes SIGTERM
//! in its event loop (systemd 255, `src/udev/udev-worker.c`), so one that is handling an
//! event finishes it first. An idle one can lose an event: udevd may have sent it the next
//! one, and a worker that reads the signal before the event exits with status 0, which udevd
//! takes for the event's success. No look at udevd's queue closes that window. Any
//! `udevadm control --property` makes udevd retire its workers through the path its own 3 s
//! timer uses (`manager_kill_workers`): it marks each worker first, gives a marked one no
//! event, and lets a busy one finish. An event that arrives later gets a new worker. The
//! property sent is an empty one, which udevd drops from its table, where it never was.
//!
//! An exited worker's memory is freed by RCU callbacks tens of milliseconds later. In a
//! snapshot taken before they ran, every clone runs them, at about 1.1 MiB each, so the
//! prepare also waits for the callbacks that are queued ([`wait_for_the_frees`]).
//!
//! The command goes to this guest's own udevd over [`CONTROL`]; a udevd in a container is
//! not asked anything.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

/// The prepare's argument for it. The host gives it for a startup snapshot, and not for a
/// `snapshot create` of a VM in use (`SourceGuest` in src/commands/common.rs).
pub const RETIRE_UDEV_WORKERS_ARG: &str = "--retire-udev-workers";

/// udevd's control socket.
const CONTROL: &str = "/run/udev/control";
/// The processes of the guest's udevd: itself, its workers and what they run.
const UDEVD_PROCS: &str = "/sys/fs/cgroup/system.slice/systemd-udevd.service/udev/cgroup.procs";

/// How long udevadm may take to give udevd the command. It took 2 ms.
const COMMAND_LIMIT: Duration = Duration::from_secs(1);
/// How long the prepare then waits for the workers to exit. Idle ones were gone 2 ms later.
/// One that is handling an event for longer than this is left to finish it, and exits then.
const EXIT_LIMIT: Duration = Duration::from_millis(250);

/// Written, it returns once every RCU callback queued before has run (`rcu_barrier`).
const RCU_BARRIER: &str = "/sys/module/rcutree/parameters/do_rcu_barrier";
/// How long the prepare waits for it. It took 25 to 43 ms, the start of the
/// process that waits included.
const RCU_LIMIT: Duration = Duration::from_millis(500);

/// Retire udevd's idle workers and wait for them to be gone, for [`COMMAND_LIMIT`] and
/// [`EXIT_LIMIT`] at most. A failure is logged and costs the clones the memory above,
/// nothing else.
pub fn retire_idle_workers() {
    if !Path::new(CONTROL).exists() {
        return;
    }
    let started = Instant::now();
    match retire() {
        Ok(0) => eprintln!(
            "[fc-agent] udevd's idle workers are gone after {} ms",
            started.elapsed().as_millis()
        ),
        Ok(busy) => eprintln!(
            "[fc-agent] {busy} of udevd's workers had not exited after {} ms; one that is \
             handling an event finishes it first",
            started.elapsed().as_millis()
        ),
        Err(error) => {
            eprintln!("[fc-agent] WARNING: udevd's idle workers were not retired: {error:#}")
        }
    }
}

/// Wait for the queued RCU callbacks, the exited workers' frees among them, for
/// [`RCU_LIMIT`] at most. It changes nothing in the guest. A failure is only logged.
pub async fn wait_for_the_frees() {
    match write_or_leave(Path::new(RCU_BARRIER), RCU_LIMIT).await {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("[fc-agent] WARNING: RCU callbacks were still running after {RCU_LIMIT:?}")
        }
        Err(error) => eprintln!("[fc-agent] WARNING: writing {RCU_BARRIER}: {error:#}"),
    }
}

/// Write `1` to `file`. False when that takes longer than `limit`: the write cannot be
/// interrupted, so it runs in a process that is left behind ([`crate::bounded_child`]).
async fn write_or_leave(file: &Path, limit: Duration) -> Result<bool> {
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .args(["-c", "exec 2>&1; echo 1 > \"$1\"", "sh"])
        .arg(file);
    match crate::bounded_child::run_or_leave(limit, command).await? {
        Some((status, _)) if status.success() => Ok(true),
        Some((status, out)) => bail!("{status}: {}", out.trim()),
        None => Ok(false),
    }
}

/// The number of workers that are left after [`EXIT_LIMIT`].
fn retire() -> Result<usize> {
    // udevadm returns once udevd has read the command, and udevd signals the idle workers
    // as it reads it.
    let mut udevadm = std::process::Command::new("udevadm")
        .args(["control", "--property=FCVM_RETIRE_WORKERS="])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .context("spawning udevadm")?;
    let deadline = Instant::now() + COMMAND_LIMIT;
    if !child_ended_by(&mut udevadm, deadline, crate::exec_record::pidfd_open) {
        let _ = udevadm.kill();
        let _ = udevadm.wait();
        bail!("udevd did not answer udevadm within {COMMAND_LIMIT:?}");
    }
    let status = udevadm.wait().context("waiting for udevadm")?;
    if !status.success() {
        bail!("udevadm control exited with {status}");
    }
    let deadline = Instant::now() + EXIT_LIMIT;
    let procs =
        std::fs::read_to_string(UDEVD_PROCS).with_context(|| format!("reading {UDEVD_PROCS}"))?;
    Ok(workers(&procs, parent_of)
        .into_iter()
        .filter(|pid| !ended_by(*pid, deadline))
        .count())
}

/// Of the processes listed in `procs`, udevd's own children: those whose parent's parent is
/// not in the list. udevd's parent is not, and what a worker runs has a worker for a parent.
fn workers(procs: &str, parent_of: impl Fn(u32) -> Option<u32>) -> Vec<u32> {
    let listed: Vec<u32> = procs.lines().filter_map(|line| line.parse().ok()).collect();
    let listed_parent = |pid: u32| parent_of(pid).filter(|parent| listed.contains(parent));
    listed
        .iter()
        .copied()
        .filter(|pid| listed_parent(*pid).is_some_and(|udevd| listed_parent(udevd).is_none()))
        .collect()
}

/// The parent of `pid`, from `/proc/<pid>/stat`: the second field after the name, which is
/// in parentheses and can hold anything.
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Opens a descriptor of a process: [`crate::exec_record::pidfd_open`].
type OpenPidfd = fn(libc::pid_t) -> std::io::Result<std::os::fd::OwnedFd>;

/// Whether this process's own `child` has ended by `deadline`. With no descriptor of it, a
/// full descriptor table say, the parent still has its wait status to ask for.
fn child_ended_by(child: &mut std::process::Child, deadline: Instant, open: OpenPidfd) -> bool {
    match open(child.id() as libc::pid_t) {
        Ok(pidfd) => readable_by(&pidfd, deadline),
        Err(_) => loop {
            match child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                _ => return false,
            }
        },
    }
}

/// Whether process `pid` has ended by `deadline`. One that cannot be looked at, for want of a
/// descriptor say, has not.
fn ended_by(pid: u32, deadline: Instant) -> bool {
    match crate::exec_record::pidfd_open(pid as libc::pid_t) {
        Ok(pidfd) => readable_by(&pidfd, deadline),
        Err(error) => error.raw_os_error() == Some(libc::ESRCH),
    }
}

/// Whether the process `pidfd` is of has ended by `deadline`.
fn readable_by(pidfd: &std::os::fd::OwnedFd, deadline: Instant) -> bool {
    use std::os::fd::AsRawFd;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut poll = libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // Rounded up, so a wait does not end just before its deadline.
        let ms = left.as_micros().div_ceil(1000) as libc::c_int;
        // SAFETY: one pollfd, valid for the call.
        match unsafe { libc::poll(&mut poll, 1, ms) } {
            0 => return false,
            n if n > 0 => return true,
            _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wait is for udevd's children: not for udevd, not for what a worker runs, and not
    /// for a process that has ended since the list was read.
    #[test]
    fn the_workers_are_udevds_children() {
        // 1 → 173 (udevd) → 461, 462 (workers) → 470 (run by 462). 480 has ended.
        let parent = |pid| match pid {
            173 => Some(1),
            461 | 462 => Some(173),
            470 => Some(462),
            _ => None,
        };
        assert_eq!(workers("173\n461\n462\n470\n480\n", parent), vec![461, 462]);
        assert!(workers("173\n", parent).is_empty());
        assert_eq!(
            parent_of(std::process::id()),
            Some(std::os::unix::process::parent_id())
        );
    }

    /// A worker that stays busy costs the prepare its limit and no more.
    #[test]
    fn a_wait_ends_with_the_process_or_at_the_deadline() {
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        assert!(!ended_by(
            child.id(),
            Instant::now() + Duration::from_millis(20)
        ));
        drop(child.stdin.take());
        assert!(ended_by(
            child.id(),
            Instant::now() + Duration::from_secs(120)
        ));
        child.wait().unwrap();
        assert!(
            ended_by(child.id(), Instant::now()),
            "a reaped process has ended"
        );
        // The kernel opens no PID 0 and answers EINVAL. That says nothing about a process.
        assert!(
            !ended_by(0, Instant::now()),
            "a process that could not be looked at was taken for one that has ended"
        );
    }

    /// udevadm is this process's own child, so it can be waited for with no descriptor of it:
    /// a full descriptor table must not read as a udevd that did not answer.
    #[test]
    fn a_child_is_waited_for_when_no_descriptor_of_it_opens() {
        let full: OpenPidfd = |_| Err(std::io::Error::from_raw_os_error(libc::EMFILE));
        let mut ends = std::process::Command::new("true").spawn().unwrap();
        assert!(child_ended_by(
            &mut ends,
            Instant::now() + Duration::from_secs(120),
            full
        ));
        let mut stays = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        assert!(!child_ended_by(
            &mut stays,
            Instant::now() + Duration::from_millis(20),
            full
        ));
        drop(stays.stdin.take());
        stays.wait().unwrap();
    }

    /// A write that is still blocked at the limit is left to a process of its own, and no
    /// thread of the prepare is in it: the prepare could not exit, and the host waits for
    /// that. A FIFO without a reader stands in for the blocked write.
    ///
    /// RED BEFORE THE FIX: the write ran on a thread, which was still there.
    #[test]
    fn a_write_past_its_limit_is_left_to_a_process_of_its_own() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        // A thread takes the name of the one that starts it.
        const NAME: &str = "blocked-write";
        let body = || {
            let dir = tempfile::tempdir().unwrap();
            let fifo = dir.path().join("fifo");
            let made = std::process::Command::new("mkfifo").arg(&fifo).status();
            assert!(made.unwrap().success());
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let done = runtime.block_on(write_or_leave(&fifo, Duration::from_millis(100)));
            assert!(!done.unwrap(), "a write nobody reads was done");
            let threads = std::fs::read_dir("/proc/self/task")
                .unwrap()
                .flatten()
                .filter(|task| {
                    std::fs::read_to_string(task.path().join("comm"))
                        .is_ok_and(|name| name.trim() == NAME)
                })
                .count();
            assert_eq!(threads, 1, "a thread of this process is still in the write");

            // It was left, not killed: it finishes once it can.
            let reader = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo)
                .unwrap();
            let mut poll = libc::pollfd {
                fd: reader.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one pollfd, valid for the call.
            assert_eq!(unsafe { libc::poll(&mut poll, 1, 120_000) }, 1);
            assert_ne!(poll.revents & libc::POLLIN, 0, "the writer is gone");
        };
        std::thread::Builder::new()
            .name(NAME.to_string())
            .spawn(body)
            .unwrap()
            .join()
            .unwrap();
    }

    /// The prepare retires the workers when the host asks for it and only then, before the
    /// guest's network closes. A `snapshot create` of a VM in use does not ask.
    #[test]
    fn the_prepare_retires_the_workers_only_when_asked() {
        let main = include_str!("main.rs");
        let main = &main[..main.find("#[cfg(test)]\nmod tests {").unwrap()];
        let squeezed: String = main.split_whitespace().collect();
        let asked = "letretire_workers=args.iter().any(|arg|arg==udev::RETIRE_UDEV_WORKERS_ARG);\
                     ifretire_workers{\
                     ifletErr(error)=tokio::task::spawn_blocking(udev::retire_idle_workers).await{";
        let at = squeezed
            .find(asked)
            .expect("the prepare does not retire the workers");
        assert_eq!(squeezed.matches("retire_idle_workers").count(), 1);
        // Their frees are waited for as late as the open network allows: what the warm-up
        // leaves is freed too.
        let warm = squeezed
            .find("restore_warmup::warm_restore_files).await")
            .unwrap();
        let frees = squeezed
            .find("ifretire_workers{udev::wait_for_the_frees().await;")
            .expect("the prepare does not wait for the workers' frees");
        let network = squeezed
            .find("snapshot_network::prepare_snapshot_network(token,")
            .unwrap();
        assert!(at < warm && warm < frees && frees < network);
    }
}
