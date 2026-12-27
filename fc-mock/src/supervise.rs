//! Owner of one `podman run`, so that its container ends with fc-mock.
//!
//! conmon detaches from the `podman run` that started it, so no parent-death
//! signal reaches the container. fc-mock starts `podman run` through this process
//! and holds the write end of its stdin. The kernel closes that end when fc-mock
//! exits, however it exits, SIGKILL included, and this process then removes the
//! container. It runs in a session of its own, so a kill of fc-mock's process
//! group does not take it along.

use std::io::{Read, Write};
use std::os::unix::ffi::OsStringExt;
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
    /// `podman run` exited and waits to be reaped.
    Exited,
    /// fc-mock is gone.
    Orphaned,
}

/// The arguments of this mode: how many of the rest are podman's storage options
/// (which `podman rm` needs too), those, then `podman`'s arguments.
pub fn command_line(storage: &[String], run: &[String]) -> Vec<String> {
    let mut args = vec![ARG.to_string(), storage.len().to_string()];
    args.extend_from_slice(storage);
    args.extend_from_slice(run);
    args
}

/// Run the mode and return the exit code to leave with.
pub fn run(args: &[String]) -> i32 {
    let [storage_len, rest @ ..] = args else {
        return 125;
    };
    let Some(storage) = storage_len.parse().ok().and_then(|n| rest.get(..n)) else {
        return 125;
    };
    // SAFETY: setsid has no arguments. It fails only for a process group leader,
    // which a freshly spawned child is not.
    unsafe { libc::setsid() };
    // The id in this file is passed to `podman rm`, so the file is in a directory
    // that only this user can write.
    let Ok(dir) = private_dir() else {
        return 125;
    };
    let cidfile = dir.join("cid");
    let mut podman_args = rest[storage.len()..].to_vec();
    podman_args.insert(1, format!("--cidfile={}", cidfile.display()));
    let code = supervise(storage, &podman_args, &cidfile);
    let _ = std::fs::remove_dir_all(&dir);
    code
}

fn private_dir() -> std::io::Result<PathBuf> {
    let template = std::env::temp_dir().join("fc-mock-XXXXXX");
    let mut template = template.into_os_string().into_vec();
    template.push(0);
    // SAFETY: a NUL-terminated buffer, which mkdtemp rewrites in place.
    if unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    template.pop();
    Ok(PathBuf::from(std::ffi::OsString::from_vec(template)))
}

/// Run `podman run`, and remove its container once it or fc-mock has ended.
fn supervise(storage: &[String], podman_args: &[String], cidfile: &Path) -> i32 {
    let mut child = match Command::new("podman")
        .args(podman_args)
        .stdin(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return 127,
    };

    let (events, received) = mpsc::channel();
    let exited = events.clone();
    let pid = child.id();
    std::thread::spawn(move || {
        wait_without_reaping(pid);
        let _ = exited.send(Event::Exited);
    });
    std::thread::spawn(move || {
        // fc-mock writes nothing: only the end of the stream matters.
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        let _ = events.send(Event::Orphaned);
    });

    if let Ok(Event::Orphaned) = received.recv() {
        // The container may not exist yet, so keep removing until `podman run`
        // itself has exited. A removal that keeps failing ends with the grace too.
        let orphaned_at = Instant::now();
        loop {
            remove(storage, cidfile);
            if orphaned_at.elapsed() > PULL_GRACE {
                // The child is not reaped before the `wait` below, so its pid
                // is still its own.
                let _ = child.kill();
            }
            if let Ok(Event::Exited) = received.recv_timeout(Duration::from_millis(100)) {
                break;
            }
        }
    }
    let code = child.wait().map_or(1, |status| {
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
    });
    remove(storage, cidfile);
    code
}

/// Block until `pid`, a child of this process, has exited, and leave it unreaped.
fn wait_without_reaping(pid: u32) {
    // SAFETY: an all-zero siginfo_t is valid, and waitid writes only into it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    while unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) } != 0
        && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
    {}
}

/// Remove the container the cidfile names, if it names one yet.
fn remove(storage: &[String], cidfile: &Path) {
    let Ok(id) = std::fs::read_to_string(cidfile) else {
        return;
    };
    let id = id.trim();
    if id.is_empty() {
        return;
    }
    let output = Command::new("podman")
        .args(storage)
        .args(["rm", "-f", "-i", "-t", "0", id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output();
    let why = match output {
        Ok(output) if output.status.success() => return,
        Ok(output) => String::from_utf8_lossy(&output.stderr).trim().to_string(),
        Err(error) => error.to_string(),
    };
    // Not eprintln!, which panics once fc-mock and the read end of this pipe are gone.
    let _ = writeln!(std::io::stderr(), "fc-mock: removing container {id}: {why}");
}
