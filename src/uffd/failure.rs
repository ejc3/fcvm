//! A memory server's fail-closed kill, recorded where the killed clone reads it.
//!
//! A memory server that can no longer serve a clone's page faults SIGKILLs the clone's VMM
//! (`serve_clone_fail_closed` in `server.rs`). The clone's `fcvm snapshot run` sees only a
//! VMM that died of SIGKILL, and its own power-off watchdog sends the same signal to a guest
//! that would not power off after its container exited. When both kills land in the same
//! window, the clone could not tell them apart and reported the server's kill as its own,
//! exiting 0 for a clone whose memory was never served (#1007).
//!
//! So the server writes the reason into the clone's runtime directory before it sends the
//! signal, and the clone reads that file after it has reaped its VMM. The write comes first,
//! so a clone that reaps a VMM the server killed always finds it. A VMM can also exit by
//! itself on a page the server could not fill ([`reason_after_exit`]).
//!
//! The server knows the VMM only by the pidfd its connection handed over. The VMM's parent
//! is the clone's fcvm process, whose state names the clone's runtime directory: when the VMM
//! connects, the server reads the parent from `/proc/<vmm>/stat` (never from the VMM's memory),
//! picks the state whose `(pid, pid_start_time)` is that parent ([`clone_of_vmm`]), and checks
//! that the pidfd still pins a live VMM after those reads, so neither a reused PID nor another
//! VM of that process was found. A record goes to that clone or nowhere.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The file in a clone's runtime directory that holds the reason its memory server killed
/// its VMM.
pub const FAILURE_FILE: &str = "uffd-failure";

/// The parent PID of `pid`, from field 4 of `/proc/<pid>/stat`.
pub(crate) fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Everything after the last ')' is space separated, starting at field 3 (state).
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// The VM id of the state whose fcvm process is `(parent, parent_start)`. None when no state
/// is, and when more than one is: a process running several VMs (a library caller) does not
/// say which of them owns this VMM, and recording the kill in the wrong one would make that
/// clone report a failure it did not have.
pub(crate) fn clone_of_parent(
    states: &[crate::state::VmState],
    parent: u32,
    parent_start: u64,
) -> Option<String> {
    let mut owners = states
        .iter()
        .filter(|state| state.pid == Some(parent) && state.pid_start_time == Some(parent_start));
    let owner = owners.next()?;
    match owners.next() {
        Some(_) => None,
        None => Some(owner.vm_id.clone()),
    }
}

/// The states among which the clone of fcvm process `(parent, parent_start)` is looked for,
/// and whether every VM's state was read to get them.
///
/// The PID index names the states saved by a process, so a clone is found by reading its own
/// state: a memory server refusing many clones at once must not read every VM's state once
/// per refusal on the runtime that serves page faults. All states are listed only when the
/// index names no state of that process, which is a state `save_state` could not enter in
/// the index (it logs that) or one written without it.
pub(crate) async fn states_of_parent(
    manager: &crate::state::StateManager,
    parent: u32,
    parent_start: u64,
) -> Result<(Vec<crate::state::VmState>, bool)> {
    let indexed = manager.indexed_states_of_pid(parent).await;
    if indexed
        .iter()
        .any(|state| state.pid_start_time == Some(parent_start))
    {
        return Ok((indexed, false));
    }
    let listed = manager.list_vms().await.context("listing VM states")?;
    Ok((listed, true))
}

/// The clone a VMM belongs to: where the reason for its end is written.
#[derive(Debug)]
pub(crate) struct BoundClone {
    pub(crate) vm_id: String,
    pub(crate) runtime_dir: PathBuf,
}

/// The clone whose VMM is `vmm`, from its fcvm process's saved state. The caller checks that
/// the VMM still runs afterwards.
pub(crate) async fn clone_of_vmm(vmm: u32, state_dir: PathBuf) -> Result<BoundClone> {
    let parent = parent_pid(vmm).with_context(|| format!("reading the parent of VMM PID {vmm}"))?;
    let parent_start = crate::utils::process_start_time(parent)
        .with_context(|| format!("reading the start time of fcvm PID {parent}"))?;
    // Through the PID index: the clone's own state, not every VM's.
    let manager = crate::state::StateManager::new(state_dir);
    let (states, _) = states_of_parent(&manager, parent, parent_start).await?;
    let vm_id = clone_of_parent(&states, parent, parent_start)
        .with_context(|| format!("no single VM state names fcvm PID {parent} as its process"))?;
    // The clone's runtime directory as its state recorded it.
    let runtime_dir = states
        .iter()
        .find(|state| state.vm_id == vm_id)
        .map(crate::state::VmState::vm_runtime_dir)
        .with_context(|| format!("no VM state for {vm_id}"))?;
    Ok(BoundClone { vm_id, runtime_dir })
}

/// Write `reason` to `dir`'s failure file, atomically.
pub(crate) fn write_failure(dir: &Path, reason: &str) -> Result<PathBuf> {
    let path = dir.join(FAILURE_FILE);
    let tmp = dir.join(format!(".{FAILURE_FILE}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, reason).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("renaming to {}", path.display()))?;
    Ok(path)
}

/// The reason a memory server recorded for killing the VMM of the clone whose runtime
/// directory is `dir`, if one did.
pub fn read_failure(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(FAILURE_FILE)).ok()
}

/// Firecracker's exit status after a SIGBUS (`FcExitCode::SIGBUS`): the host had no page for
/// an address its guest or it touched.
const FIRECRACKER_SIGBUS: i32 = 149;

/// How long [`reason_after_exit`] waits: the server's bound on one record (2 s) and the time to
/// get to it.
const REASON_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// [`read_failure`] for a clone whose VMM has exited with `status`.
///
/// A memory server that finds the huge page pool empty leaves a marker on the page
/// (`ReplayGate::is_there`), and a vCPU that touches it ends the VMM before the server has
/// recorded why. So after a VMM that ended on SIGBUS the reason may still be on its way, and
/// this waits for it when the clone has a memory server (`served`).
pub(crate) async fn reason_after_exit(
    dir: &Path,
    status: &Result<std::process::ExitStatus>,
    served: bool,
) -> Option<String> {
    let on_its_way =
        served && matches!(status, Ok(status) if status.code() == Some(FIRECRACKER_SIGBUS));
    let deadline = tokio::time::Instant::now() + REASON_WAIT;
    loop {
        let reason = read_failure(dir);
        if reason.is_some() || !on_its_way || tokio::time::Instant::now() >= deadline {
            return reason;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// The signal Firecracker caught and ended on, from its exit status (`FcExitCode` in
/// `src/vmm/src/lib.rs`): its handlers exit with a code of their own, so the status shows no
/// signal. An orderly end is 0 or 1.
pub(crate) fn firecracker_signal(status: &std::process::ExitStatus) -> Option<&'static str> {
    Some(match status.code()? {
        148 => "SIGSYS",
        149 => "SIGBUS",
        150 => "SIGSEGV",
        151 => "SIGXFSZ",
        154 => "SIGXCPU",
        156 => "SIGHUP",
        157 => "SIGILL",
        _ => return None,
    })
}

/// In the chain of an error that the VMM's exit caused: how it exited.
#[derive(Debug)]
pub(crate) struct VmmExited(pub(crate) std::process::ExitStatus);

impl std::fmt::Display for VmmExited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match firecracker_signal(&self.0) {
            Some(signal) => write!(f, "the VMM exited on {signal} ({})", self.0),
            None => write!(f, "the VMM exited ({})", self.0),
        }
    }
}

impl std::error::Error for VmmExited {}

/// [`reason_after_exit`] for a start that ended with `error`, which holds a [`VmmExited`] when
/// it was the VMM's exit that ended it.
pub(crate) async fn reason_for_error(
    dir: &Path,
    error: &anyhow::Error,
    served: bool,
) -> Option<String> {
    match error.downcast_ref::<VmmExited>() {
        Some(VmmExited(status)) => reason_after_exit(dir, &Ok(*status), served).await,
        None => read_failure(dir),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #3137: the reason of a VMM that a marker ended is written after its exit.
    #[tokio::test(start_paused = true)]
    async fn the_reason_of_a_vmm_that_ended_on_sigbus_is_waited_for() {
        use std::os::unix::process::ExitStatusExt;
        let exited = |code: i32| Ok(std::process::ExitStatus::from_raw(code << 8));
        let dir = tempfile::tempdir().unwrap();
        let started = tokio::time::Instant::now();
        // Neither an orderly exit nor a clone without a memory server waits.
        for (code, served) in [(0, true), (1, true), (FIRECRACKER_SIGBUS, false)] {
            assert_eq!(
                reason_after_exit(dir.path(), &exited(code), served).await,
                None
            );
        }
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);

        let sigbus = exited(FIRECRACKER_SIGBUS);
        let (reason, ()) = tokio::join!(reason_after_exit(dir.path(), &sigbus, true), async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            write_failure(dir.path(), "the pool is used up").unwrap();
        });
        assert_eq!(reason.as_deref(), Some("the pool is used up"));

        // A SIGBUS with another cause: no reason comes, and the wait ends.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(reason_after_exit(empty.path(), &sigbus, true).await, None);
    }

    /// #3224: a start that a marker ended names the server's reason, also when the reason is
    /// written after the exit was seen. An error that is not the VMM's exit does not wait.
    #[tokio::test(start_paused = true)]
    async fn the_reason_of_a_vmm_that_ended_during_its_start_is_waited_for() {
        use std::os::unix::process::ExitStatusExt;
        let sigbus = VmmExited(std::process::ExitStatus::from_raw(FIRECRACKER_SIGBUS << 8));
        let dir = tempfile::tempdir().unwrap();
        let started = tokio::time::Instant::now();
        let other = anyhow::anyhow!("no such command");
        assert_eq!(reason_for_error(dir.path(), &other, true).await, None);
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);

        let error = anyhow::Error::new(sigbus).context("VM exited before the ACK");
        let (reason, ()) = tokio::join!(reason_for_error(dir.path(), &error, true), async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            write_failure(dir.path(), "the pool is used up").unwrap();
        });
        assert_eq!(reason.as_deref(), Some("the pool is used up"));
    }

    #[test]
    fn the_parent_pid_is_read_from_stat() {
        assert_eq!(
            parent_pid(std::process::id()),
            Some(std::os::unix::process::parent_id())
        );
    }

    /// The server finds the clone by its fcvm process's identity, PID and start time, so a
    /// stale state that only shares the PID is not it.
    #[test]
    fn the_clone_is_the_state_of_the_vmm_s_parent() {
        let mut stale = crate::state::VmState::new("vm-stale".into(), "alpine".into(), 1, 128);
        stale.pid = Some(100);
        stale.pid_start_time = Some(1);
        let mut live = crate::state::VmState::new("vm-live".into(), "alpine".into(), 1, 128);
        live.pid = Some(100);
        live.pid_start_time = Some(2);
        let mut states = vec![stale, live];
        assert_eq!(clone_of_parent(&states, 100, 2).as_deref(), Some("vm-live"));
        assert_eq!(clone_of_parent(&states, 100, 3), None);
        assert_eq!(clone_of_parent(&states, 101, 2), None);
        // Two VMs of one process: the VMM's owner is not known, so neither is chosen.
        let mut sibling = crate::state::VmState::new("vm-sibling".into(), "alpine".into(), 1, 128);
        sibling.pid = Some(100);
        sibling.pid_start_time = Some(2);
        states.push(sibling);
        assert_eq!(clone_of_parent(&states, 100, 2), None);
    }

    /// A clone whose state went through `save_state` is found through the PID index, without
    /// listing every VM's state; a state the index does not name is still found, by listing.
    #[tokio::test]
    async fn the_clone_is_found_through_the_pid_index_without_listing() {
        let dir = tempfile::tempdir().unwrap();
        let manager = crate::state::StateManager::new(dir.path().to_path_buf());
        manager.init().await.unwrap();
        let pid = std::process::id();
        let start = crate::utils::process_start_time(pid).unwrap();
        let mut clone = crate::state::VmState::new("vm-clone".into(), "alpine".into(), 1, 128);
        clone.pid = Some(pid);
        manager.save_state(&clone).await.unwrap();

        let (states, listed) = states_of_parent(&manager, pid, start).await.unwrap();
        assert!(
            !listed,
            "every VM's state was read to find an indexed clone"
        );
        assert_eq!(
            clone_of_parent(&states, pid, start).as_deref(),
            Some("vm-clone")
        );

        // A state the index does not name: written where states go, with no index entry.
        let parent = std::os::unix::process::parent_id();
        let parent_start = crate::utils::process_start_time(parent).unwrap();
        let mut unindexed =
            crate::state::VmState::new("vm-unindexed".into(), "alpine".into(), 1, 128);
        unindexed.pid = Some(parent);
        unindexed.pid_start_time = Some(parent_start);
        let unindexed_path = manager.state_file("vm-unindexed");
        std::fs::create_dir_all(unindexed_path.parent().unwrap()).unwrap();
        std::fs::write(unindexed_path, serde_json::to_string(&unindexed).unwrap()).unwrap();
        let (states, listed) = states_of_parent(&manager, parent, parent_start)
            .await
            .unwrap();
        assert!(listed);
        assert_eq!(
            clone_of_parent(&states, parent, parent_start).as_deref(),
            Some("vm-unindexed")
        );
    }

    #[test]
    fn a_written_failure_is_read_back() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_failure(dir.path()), None);
        write_failure(dir.path(), "page fault service failed").unwrap();
        assert_eq!(
            read_failure(dir.path()).as_deref(),
            Some("page fault service failed")
        );
    }
}
