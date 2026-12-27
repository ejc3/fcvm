//! Owner of one `podman run`, so that its container ends with fc-mock.
//!
//! conmon detaches from the `podman run` that started it, so no parent-death
//! signal reaches the container. fc-mock starts `podman run` through this process
//! and holds the write end of its stdin. The kernel closes that end when fc-mock
//! exits, however it exits, SIGKILL included, and this process then removes the
//! container. It runs in a session of its own, so a kill of fc-mock's process
//! group does not take it along.

use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// First argument that selects this mode.
pub const ARG: &str = "__supervise";

/// How long a `podman run` with no container yet (an image pull) may keep going
/// after fc-mock is gone.
const PULL_GRACE: Duration = Duration::from_secs(30);

enum Event {
    /// `podman run` exited with this code.
    Exited(i32),
    /// fc-mock is gone.
    Orphaned,
}

/// The arguments of this mode: the cidfile, how many of the rest are podman's
/// storage options (which `podman rm` needs too), those, then `podman`'s arguments.
pub fn command_line(cidfile: &Path, storage: &[String], run: &[String]) -> Vec<String> {
    let mut args = vec![
        ARG.to_string(),
        cidfile.to_string_lossy().into_owned(),
        storage.len().to_string(),
    ];
    args.extend_from_slice(storage);
    args.extend_from_slice(run);
    args
}

/// Run the mode and return the exit code to leave with.
pub fn run(args: &[String]) -> i32 {
    let [cidfile, storage_len, rest @ ..] = args else {
        return 125;
    };
    let Some(storage) = storage_len.parse().ok().and_then(|n| rest.get(..n)) else {
        return 125;
    };
    let podman_args = &rest[storage.len()..];
    let cidfile = PathBuf::from(cidfile);
    // SAFETY: setsid has no arguments. It fails only for a process group leader,
    // which a freshly spawned child is not.
    unsafe { libc::setsid() };
    // podman refuses a cidfile that exists.
    let _ = std::fs::remove_file(&cidfile);

    let mut child = match Command::new("podman")
        .args(podman_args)
        .stdin(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return 127,
    };
    // A pidfd, taken before anything can reap the child: a kill through it cannot
    // reach another process that got the number.
    // SAFETY: pidfd_open takes our own child's pid and no flags.
    let podman = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0) };

    let (events, received) = mpsc::channel();
    let exited = events.clone();
    std::thread::spawn(move || {
        let code = child.wait().map_or(1, |status| {
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
        });
        let _ = exited.send(Event::Exited(code));
    });
    std::thread::spawn(move || {
        // fc-mock writes nothing: only the end of the stream matters.
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        let _ = events.send(Event::Orphaned);
    });

    let code = match received.recv() {
        Ok(Event::Exited(code)) => code,
        _ => {
            // The container may not exist yet, so keep removing until `podman run`
            // itself has exited.
            let orphaned_at = Instant::now();
            loop {
                if !remove(storage, &cidfile) && orphaned_at.elapsed() > PULL_GRACE {
                    // SAFETY: a signal to a pidfd, with no siginfo and no flags.
                    unsafe {
                        libc::syscall(libc::SYS_pidfd_send_signal, podman, libc::SIGKILL, 0, 0)
                    };
                }
                if let Ok(Event::Exited(code)) = received.recv_timeout(Duration::from_millis(100)) {
                    break code;
                }
            }
        }
    };
    remove(storage, &cidfile);
    let _ = std::fs::remove_file(&cidfile);
    code
}

/// Remove the container the cidfile names. False while it names none.
fn remove(storage: &[String], cidfile: &Path) -> bool {
    let Ok(id) = std::fs::read_to_string(cidfile) else {
        return false;
    };
    let id = id.trim();
    if id.is_empty() {
        return false;
    }
    let _ = Command::new("podman")
        .args(storage)
        .args(["rm", "-f", "-i", "-t", "0", id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    true
}
