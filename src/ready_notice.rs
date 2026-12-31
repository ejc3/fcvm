//! How an `fcvm` child tells the process that started it that its VM is healthy, or why it is
//! ending without one.
//!
//! The parent gives the child the write end of a pipe as its stdin and sets
//! [`NOTICE_ENV`]. The child takes the pipe before it starts anything of its own, leaves
//! /dev/null as its stdin, and writes the VM's state (one JSON object) once the state file says
//! Healthy or Stopped. It is written once and then closed, so the parent reads to the end of
//! the pipe. A child that ends with an error before that writes the error's last line instead,
//! as `{"failed": "..."}`. An end with nothing before it means the child went without any of these.
//!
//! The pipe is passed as stdin because std places it there itself. Any other descriptor would
//! need a `pre_exec` hook, and with one std forks instead of using `posix_spawn` (see
//! `crate::utils::EXIT_WITH_PARENT_ENV`).

use crate::state::VmState;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Mutex;
use tokio::io::AsyncReadExt;

/// Set on a child whose stdin is the pipe of [`channel`].
pub const NOTICE_ENV: &str = "FCVM_READY_NOTICE_ON_STDIN";

/// This process's side of the pipe, until the notice is sent.
static NOTICE: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// The most characters of an error that [`send_failure`] sends.
const FAILURE_CHARS: usize = 500;

/// What a child wrote about itself.
#[derive(Debug)]
pub enum Notice {
    /// The state of its VM, Healthy or Stopped.
    State(Box<VmState>),
    /// The last line of the error it is ending with.
    Failed(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    failed: String,
}

/// The parent's end of a child's pipe.
pub struct ReadyNotice(tokio::net::unix::pipe::Receiver);

/// A pipe for one child: the parent's end, and what the child gets as stdin. Give the child
/// [`NOTICE_ENV`] as well.
pub fn channel() -> Result<(ReadyNotice, std::process::Stdio)> {
    let (reader, writer) = std::io::pipe().context("making the pipe for a ready notice")?;
    let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(reader))
        .context("watching the pipe for a ready notice")?;
    Ok((ReadyNotice(reader), OwnedFd::from(writer).into()))
}

impl ReadyNotice {
    /// What the child reported, or None when it closed the pipe without a word.
    pub async fn received(mut self) -> Result<Option<Notice>> {
        let mut json = Vec::new();
        self.0
            .read_to_end(&mut json)
            .await
            .context("reading a ready notice")?;
        if json.is_empty() {
            return Ok(None);
        }
        if let Ok(failure) = serde_json::from_slice::<Failure>(&json) {
            return Ok(Some(Notice::Failed(failure.failed)));
        }
        serde_json::from_slice(&json)
            .context("parsing a ready notice")
            .map(|state| Some(Notice::State(Box::new(state))))
    }
}

/// Take the pipe a parent passed as stdin, if it did. Called from `main` while the process has
/// one thread. Removes the variable, so this process's children do not look for a pipe.
pub fn take_from_env() {
    if std::env::var_os(NOTICE_ENV).is_none() {
        return;
    }
    std::env::remove_var(NOTICE_ENV);
    match take_stdin() {
        Ok(pipe) => *NOTICE.lock().unwrap() = Some(pipe),
        // The parent sees the pipe close at the latest when this process exits.
        Err(error) => eprintln!("[fcvm] taking the ready notice's pipe from stdin: {error}"),
    }
}

/// A close-on-exec copy of stdin, with /dev/null left in its place.
fn take_stdin() -> std::io::Result<std::fs::File> {
    let null = std::fs::File::open("/dev/null")?;
    // SAFETY: fcntl and dup2 take no pointers, and the descriptor F_DUPFD_CLOEXEC returns is
    // new, so nothing else owns it.
    unsafe {
        let copy = libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 3);
        if copy < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let copy = std::fs::File::from_raw_fd(copy);
        if libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(copy)
    }
}

/// Whether a parent is still waiting for this process's notice.
pub fn is_wanted() -> bool {
    NOTICE.lock().unwrap().is_some()
}

/// Send `state` to the parent that asked for it, once.
pub fn send(state: &VmState) {
    let Some(pipe) = NOTICE.lock().unwrap().take() else {
        return;
    };
    if let Err(error) = write_notice(pipe, state) {
        // The parent is gone, or it gave up on this VM. Either way it stops this process.
        tracing::warn!(error = %format!("{error:#}"), "sending the ready notice");
    }
}

/// Send a waiting parent the last line of the error this process is ending with. `said` must
/// already have its URL queries cut.
pub fn send_failure(said: &str) {
    let Some(pipe) = NOTICE.lock().unwrap().take() else {
        return;
    };
    let failure = Failure {
        failed: last_line(said),
    };
    if let Err(error) = write_notice(pipe, &failure) {
        tracing::debug!(error = %format!("{error:#}"), "sending the failure to the parent");
    }
}

/// The last line of `said` that says something, without control characters, cut to
/// [`FAILURE_CHARS`].
fn last_line(said: &str) -> String {
    said.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(FAILURE_CHARS)
        .collect()
}

fn write_notice(mut pipe: std::fs::File, notice: &impl Serialize) -> Result<()> {
    let json = serde_json::to_vec(notice).context("encoding the notice")?;
    pipe.write_all(&json).context("writing to the parent")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> VmState {
        let mut state = VmState::new("vm-notice".into(), "alpine".into(), 1, 256);
        state.health_status = crate::state::HealthStatus::Healthy;
        state
    }

    fn state_of(notice: Option<Notice>) -> VmState {
        match notice {
            Some(Notice::State(state)) => *state,
            other => panic!("not a state: {other:?}"),
        }
    }

    #[test]
    fn a_failure_is_the_last_line_cut_short() {
        assert_eq!(last_line("Error: a: b\nwhy it failed\n\n"), "why it failed");
        assert_eq!(last_line("one\x1b[31m"), "one[31m");
        assert_eq!(last_line(&"é".repeat(600)).chars().count(), FAILURE_CHARS);
    }

    /// The parent hears the state as it was written, from a child that got the pipe as stdin.
    #[tokio::test]
    async fn the_parent_receives_what_the_child_wrote() {
        let (notice, stdin) = channel().unwrap();
        let json = serde_json::to_string(&state()).unwrap();
        // The child's fd 0 is the write end.
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "printf %s \"$1\" >&0", "sh", &json])
            .stdin(stdin)
            .spawn()
            .unwrap();
        let heard = state_of(notice.received().await.unwrap());
        assert_eq!(serde_json::to_string(&heard).unwrap(), json);
        assert!(child.wait().await.unwrap().success());
    }

    /// A child that exits without a notice ends the wait, and so does half a notice.
    #[tokio::test]
    async fn a_child_that_goes_without_a_notice_ends_the_wait() {
        for (script, quiet) in [("exit 3", true), ("printf %s '{\"vm_id\"' >&0", false)] {
            let (notice, stdin) = channel().unwrap();
            let mut child = tokio::process::Command::new("sh")
                .args(["-c", script])
                .stdin(stdin)
                .spawn()
                .unwrap();
            let heard = notice.received().await;
            assert_eq!(matches!(heard, Ok(None)), quiet, "{script}: {heard:?}");
            assert_eq!(heard.is_err(), !quiet, "{script}: {heard:?}");
            child.wait().await.unwrap();
        }
    }

    /// A notice goes out once, and nothing is wanted before or after.
    #[tokio::test]
    async fn a_notice_is_sent_once() {
        assert!(!is_wanted());
        send(&state());
        let (reader, writer) = std::io::pipe().unwrap();
        *NOTICE.lock().unwrap() = Some(OwnedFd::from(writer).into());
        assert!(is_wanted());
        send(&state());
        assert!(!is_wanted());
        send(&state());
        let heard = ReadyNotice(
            tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(reader)).unwrap(),
        );
        assert_eq!(state_of(heard.received().await.unwrap()).vm_id, "vm-notice");
    }
}
