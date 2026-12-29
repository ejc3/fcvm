//! Work the snapshot prepare waits for up to a limit and then goes on without.
//!
//! It runs in a child process, not on a thread of the one-shot. The host learns that the
//! prepare finished when the one-shot exits, and a process does not exit while one of its
//! threads is in the kernel: Tokio's runtime waits for a `spawn_blocking` task at shutdown,
//! and the kernel does not reap a thread group while one of its threads is in an
//! uninterruptible wait.

use std::process::{ExitStatus, Stdio};
use std::time::Duration;

/// Run `command` and return its status and what it printed, or `None` when it is not done
/// within `limit`. It is then left to finish on its own, and init reaps it. It holds none of
/// the one-shot's stdio, which the host reads to its end: its stdout is a pipe of its own.
pub async fn run_or_leave(
    limit: Duration,
    mut command: tokio::process::Command,
) -> std::io::Result<Option<(ExitStatus, String)>> {
    use tokio::io::AsyncReadExt;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(false)
        .spawn()?;
    let mut stdout = child.stdout.take();
    let finished = async {
        let mut out = String::new();
        if let Some(stdout) = stdout.as_mut() {
            stdout.read_to_string(&mut out).await?;
        }
        Ok((child.wait().await?, out))
    };
    match tokio::time::timeout(limit, finished).await {
        Ok(result) => result.map(Some),
        Err(_) => Ok(None),
    }
}
