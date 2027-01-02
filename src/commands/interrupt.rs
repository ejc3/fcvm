//! Ctrl-C, SIGTERM and SIGHUP during a `snapshot create` that stops its source (`--stop`, `--move`).
//!
//! Such a create has no source guard, and its source is paused from the save until it is stopped.
//! A signal that ended the create in between left the VM paused for good (#3337). From before the
//! guest is touched the create takes these signals itself: one that comes before the VM's end has
//! begun ([`Interrupt::too_late`]) gives the VM back, running and with no snapshot published, and
//! a later one is ignored. SIGKILL still leaves the VM paused.

use std::sync::atomic::{AtomicI32, Ordering::SeqCst};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::signal::unix::{signal, SignalKind};
use tracing::warn;

/// No signal has come. Above it is the number of the first one.
const NONE: i32 = 0;
/// The VM's end has begun.
const TOO_LATE: i32 = -1;

/// Whether a signal or the VM's end came first. Whichever did is not changed by the other.
#[derive(Default)]
pub struct Interrupt(Arc<AtomicI32>);

impl Interrupt {
    /// Take the signals, for the rest of this process. One that the process was started to
    /// ignore (`nohup`) stays ignored.
    pub(crate) fn listen(&self) -> Result<()> {
        for number in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if is_ignored(number)? {
                continue;
            }
            let mut signals = signal(SignalKind::from_raw(number))
                .with_context(|| format!("handling {}", name(number)))?;
            let first = self.0.clone();
            tokio::spawn(async move {
                while signals.recv().await.is_some() {
                    let signal = name(number);
                    match first.compare_exchange(NONE, number, SeqCst, SeqCst) {
                        Ok(_) => warn!("{signal}: no snapshot will be made; resuming the VM after the current step"),
                        Err(TOO_LATE) => warn!("{signal} ignored: the VM is being stopped and its snapshot published"),
                        Err(_) => warn!("{signal}: already resuming the VM"),
                    }
                }
            });
        }
        Ok(())
    }

    /// The VM's end begins: no signal ends the create any more. An error if one came before.
    pub(crate) fn too_late(&self) -> Result<()> {
        match self.0.compare_exchange(NONE, TOO_LATE, SeqCst, SeqCst) {
            Err(number) if number != TOO_LATE => anyhow::bail!("{} came", name(number)),
            _ => Ok(()),
        }
    }

    /// The signal that came before the VM's end began.
    pub(crate) fn came(&self) -> Option<&'static str> {
        let first = self.0.load(SeqCst);
        (first > NONE).then(|| name(first))
    }
}

fn name(number: i32) -> &'static str {
    nix::sys::signal::Signal::try_from(number).map_or("a signal", |signal| signal.as_str())
}

fn is_ignored(number: i32) -> std::io::Result<bool> {
    // SAFETY: a zeroed sigaction is a valid one, and sigaction(2) with no new action only
    // writes the present one to it.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(number, std::ptr::null(), &mut action) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(action.sa_sigaction == libc::SIG_IGN)
    }
}

/// The error, or its context, of a create that was interrupted and whose VM runs again. `--stop`
/// leaves that VM running.
#[derive(Debug)]
pub struct StillRuns {
    pub(crate) signal: &'static str,
    pub(crate) vm_id: String,
}

impl std::fmt::Display for StillRuns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { signal, vm_id } = self;
        write!(
            f,
            "{signal} interrupted the create: no snapshot was made, and VM {vm_id} still runs"
        )
    }
}

impl std::error::Error for StillRuns {}
