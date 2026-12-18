//! What each thread of a Firecracker that does not answer its API is doing.
//!
//! The VM is torn down once a request has timed out, so this is read before the caller
//! hears of it. Everything comes from `/proc/<pid>/task`; `/proc/<pid>/cmdline` is not
//! read, because that waits for the lock a stuck process may hold.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::UnixStream;

/// The caller waits this much longer for its error at most.
const READ_LIMIT: Duration = Duration::from_secs(5);

/// One line for each thread of the process that listens on `socket`, or why there is none.
/// The kernel knows that process also when it accepts no connection.
pub(super) async fn behind(socket: &Path) -> Vec<String> {
    let read = async {
        let peer = UnixStream::connect(socket).await?.peer_cred()?;
        let pid = peer.pid().context("the socket names no process")?;
        tokio::task::spawn_blocking(move || of(pid)).await?
    };
    match tokio::time::timeout(READ_LIMIT, read).await {
        Ok(Ok(threads)) => threads,
        Ok(Err(error)) => vec![format!("its threads were not read: {error:#}")],
        Err(_) => vec![format!("its threads were not read within {READ_LIMIT:?}")],
    }
}

fn of(pid: i32) -> Result<Vec<String>> {
    let tasks = format!("/proc/{pid}/task");
    let mut threads = Vec::new();
    for entry in std::fs::read_dir(&tasks).with_context(|| format!("reading {tasks}"))? {
        let dir = entry?.path();
        let tid = dir
            .file_name()
            .and_then(|name| name.to_str()?.parse::<i32>().ok())
            .with_context(|| format!("{} is no thread", dir.display()))?;
        threads.push((tid, describe(tid, &dir)));
    }
    threads.sort();
    Ok(threads.into_iter().map(|(_, line)| line).collect())
}

/// `stack` needs root, and `syscall` and `wchan` the right to trace the thread. What
/// cannot be read is named with its reason.
fn describe(tid: i32, dir: &Path) -> String {
    let file = |name: &str| {
        std::fs::read_to_string(dir.join(name))
            .map(|text| text.trim().replace('\n', " < "))
            .unwrap_or_else(|error| format!("not readable ({error})"))
    };
    let status = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .map_or("unknown", str::trim)
    };
    format!(
        "thread {tid} {}: state={} wchan={} syscall={} SigBlk={} SigCgt={} stack={}",
        file("comm"),
        field("State"),
        file("wchan"),
        file("syscall"),
        field("SigBlk"),
        field("SigCgt"),
        file("stack"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firecracker::FirecrackerClient;

    /// This process listens and never accepts, as a Firecracker whose threads all wait for
    /// one lock does. The request times out, and the log names what the thread that waits
    /// is doing before the caller gets the error.
    #[test]
    fn a_request_that_times_out_logs_what_each_thread_of_the_listener_does() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("firecracker.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let stuck = std::thread::Builder::new()
            .name("stuck-in-load".to_string())
            .spawn(move || held.recv())
            .unwrap();

        let mut error = String::new();
        let log = crate::utils::log_capture::logged("fcvm=warn", || {
            error = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    FirecrackerClient::new(socket.clone())
                        .unwrap()
                        .with_timeout(Duration::from_millis(50))
                        .balloon_device()
                        .await
                        .unwrap_err()
                        .to_string()
                });
        });
        drop(release);
        let _ = stuck.join();

        assert_eq!(error, "Firecracker API GET /vm/config timed out after 50ms");
        let line = log
            .lines()
            .find(|line| line.contains("stuck-in-load"))
            .unwrap_or_else(|| panic!("no line for the stuck thread in: {log}"));
        for part in [
            "state=", "wchan=", "syscall=", "SigBlk=0", "SigCgt=", "stack=",
        ] {
            assert!(line.contains(part), "no {part:?} in {line}");
        }
        assert!(!line.contains("syscall=not readable"), "{line}");
    }

    #[tokio::test]
    async fn a_socket_with_nobody_behind_it_is_said_and_no_error() {
        let dir = tempfile::tempdir().unwrap();
        let said = behind(&dir.path().join("gone.sock")).await;
        assert_eq!(said.len(), 1);
        assert!(
            said[0].starts_with("its threads were not read: "),
            "{said:?}"
        );
    }
}
