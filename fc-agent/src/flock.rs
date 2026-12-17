//! An exclusive `flock` that its holder releases.
//!
//! A `flock` belongs to an open file description, which every copy of its descriptor
//! shares, so closing one copy does not release it while another copy is open. A child
//! process holds a copy of every descriptor the agent has open, `O_CLOEXEC` ones included,
//! from its fork until its exec: the agent spawns processes from several threads, so a
//! lock released by closing its file stays held for that window by whichever child was
//! forked while it was taken. Traced in fc-agent's tests run as one process: a test's
//! scrub tool was spawned (clone3, CLONE_VFORK) while another test held its freeze lock,
//! the holder closed the lock, and that test's next `LOCK_NB` try was refused before the
//! child's exec returned. [`Held`] unlocks with `LOCK_UN` when dropped, which releases the lock for
//! every copy at once.

use std::fs::{File, TryLockError};

/// The lock on `file`, released when this is dropped.
#[derive(Debug)]
pub struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        // An unlock that fails leaves the lock to the descriptor's close, as before.
        let _ = self.0.unlock();
    }
}

/// Lock `file` exclusively, waiting for a holder to let go.
pub fn exclusive(file: File) -> std::io::Result<Held> {
    file.lock()?;
    Ok(Held(file))
}

/// Lock `file` exclusively if nobody holds it: `None` when someone does.
pub fn try_exclusive(file: File) -> std::io::Result<Option<Held>> {
    match file.try_lock() {
        Ok(()) => Ok(Some(Held(file))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(path: &std::path::Path) -> File {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .unwrap()
    }

    /// A lock is free once its holder drops it, while a copy of its descriptor (the one a
    /// child forked meanwhile holds until its exec) is still open.
    /// RED WITHOUT THE UNLOCK: the copy kept the lock and the next try was refused.
    #[test]
    fn a_dropped_lock_is_free_while_a_copy_of_its_descriptor_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let held = exclusive(open(&path)).unwrap();
        let child_copy = held.0.try_clone().unwrap();
        assert!(try_exclusive(open(&path)).unwrap().is_none());
        drop(held);
        assert!(
            try_exclusive(open(&path)).unwrap().is_some(),
            "a copy of the dropped lock's descriptor kept the lock"
        );
        drop(child_copy);
    }
}
