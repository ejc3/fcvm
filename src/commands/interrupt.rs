//! Ctrl-C, SIGTERM and SIGHUP during a `snapshot create` that stops its source (`--stop`, `--move`).
//!
//! Such a create has no source guard, and its source is paused from the save until it is stopped.
//! A signal that ended the create in between left the VM paused for good (#3337). From before the
//! guest is touched the create takes these signals itself: one that comes before the VM's end has
//! begun ([`Interrupt::too_late`]) gives the VM back, running and with no snapshot published, and
//! a later one is ignored. SIGKILL still leaves the VM paused.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::SeqCst};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::signal::unix::{signal, SignalKind};
use tracing::warn;

/// No signal has come. Above it is the number of the first one.
const NONE: i32 = 0;
/// The VM's end has begun.
const TOO_LATE: i32 = -1;

/// Nothing has taken from the paused VM what it needs to run on. What resumes the VM of a create
/// that stops it asks for this, and only [`Interrupt::whole`] makes one.
#[must_use]
pub struct Whole(());

/// The VM never runs again. What gives its memory away or has it go on elsewhere asks for this,
/// and only [`Interrupt::end`] makes one, after which there is no [`Whole`] for the VM any more.
pub struct Ended(());

/// Whether a signal or the VM's end came first, which the other does not change, and whether
/// the VM can still run on. Both are kept here and never read back from the store, which other
/// commands change as soon as this one has given up its locks.
#[derive(Default)]
pub struct Interrupt(Arc<AtomicI32>, AtomicBool);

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

    /// From here the VM cannot run on.
    pub(crate) fn end(&self) -> Ended {
        self.1.store(true, SeqCst);
        Ended(())
    }

    /// Leave to resume the VM, unless it has ended.
    pub(crate) fn whole(&self) -> Option<Whole> {
        (!self.1.load(SeqCst)).then_some(Whole(()))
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

#[cfg(test)]
impl Ended {
    /// For a test of what uses a VM up, where there is no VM.
    pub(crate) fn of_no_vm() -> Self {
        Self(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vm_that_has_ended_cannot_be_resumed() {
        let vm = Interrupt::default();
        vm.too_late().unwrap();
        assert!(vm.whole().is_some(), "only signals are too late");
        let _ended = vm.end();
        assert!(vm.whole().is_none());
    }
}
