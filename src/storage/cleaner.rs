//! Ask btrfs to drop deleted subvolumes when fcvm deletes them, not at the next tick of the
//! transaction kthread.
//!
//! `btrfs subvolume delete` only detaches a subvolume. Its tree and every extent reference
//! it holds are dropped later by the filesystem's cleaner thread, and the cleaner runs when
//! the transaction kthread wakes it: once a commit interval, 30 s by default. A snapshot
//! create deletes the generation it replaces (`<tag>.old` and its `disk/`), so on a host
//! that sleeps VMs all the time the cleaner finds every generation deleted in the last 30 s
//! at once. Each generation's subvolume holds a reference on every extent of its memory
//! file, because the diff written into the next generation copied every leaf of the file's
//! extent items: in `potatobench burst` at 8 wakes and 8 sleeps a trial, a dead generation
//! cost the cleaner 6,008 data reference drops at the median and its `disk/` 1,162, about
//! 4 million in 70 trials (#2266).
//!
//! btrfs reserves metadata for every pending delayed reference head, so a pass that drops
//! a few hundred generations holds the metadata space at its reservation ceiling for two
//! to four seconds (bytes_may_use 8.7 GiB against 1 GiB of metadata on a 165 GiB store).
//! Every other reservation then waits on a ticket behind the cleaner's: a restore's
//! `mkdir` of its disk directory, its extent count's xattr and its reflink all waited 0.6
//! to 1.3 s together, ending at the same instant, about one trial in 30 to 150.
//!
//! [`drop_deleted_subvolumes`] wakes the cleaner when a deleted subvolume is queued for it.
//! The same work then runs in pieces of one generation, right after each deletion, instead
//! of all at once every 30 s.

use std::ffi::CStr;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// `BTRFS_IOC_SUBVOL_SYNC_WAIT`: `_IOW(0x94, 65, struct btrfs_ioctl_subvol_wait)`, Linux 6.8.
const BTRFS_IOC_SUBVOL_SYNC_WAIT: libc::c_ulong = 0x4010_9441;
/// The mode of [`BTRFS_IOC_SUBVOL_SYNC_WAIT`] that counts the deleted subvolumes the cleaner
/// has not dropped yet (`BTRFS_SUBVOL_SYNC_COUNT`).
const BTRFS_SUBVOL_SYNC_COUNT: u32 = 2;
/// `BTRFS_IOC_START_SYNC`: `_IOR(0x94, 24, __u64)`. Asks the transaction kthread to commit
/// the running transaction and returns once that commit has started; the kthread wakes the
/// cleaner on every pass.
const BTRFS_IOC_START_SYNC: libc::c_ulong = 0x8008_9418;

/// The name of the process that asks for the commit ([`start_sync_detached`]). Not `fcvm`,
/// so CI's stray-VM guard (`VM_SCAN_RE` in scripts/lib/vm-evidence.sh) does not take one
/// that is still waiting for a commit for a leaked VM.
const KICK_PROCESS_NAME: &CStr = c"btrfs-kick";

/// `struct btrfs_ioctl_subvol_wait` (include/uapi/linux/btrfs.h).
#[repr(C)]
#[derive(Default)]
struct SubvolWait {
    subvolid: u64,
    mode: u32,
    count: u32,
}

/// How many deleted subvolumes on the filesystem holding `dir` wait for the cleaner. None
/// where the filesystem cannot say: not btrfs, or a kernel older than 6.8.
fn queued(dir: &std::fs::File) -> Option<u32> {
    let mut args = SubvolWait {
        mode: BTRFS_SUBVOL_SYNC_COUNT,
        ..Default::default()
    };
    // SAFETY: the descriptor is open and `args` is a live, writable struct of the layout
    // the request number encodes.
    let rc = unsafe {
        libc::ioctl(
            dir.as_raw_fd(),
            BTRFS_IOC_SUBVOL_SYNC_WAIT as _,
            &mut args as *mut SubvolWait,
        )
    };
    (rc == 0).then_some(args.count)
}

/// Wake the btrfs cleaner of the filesystem holding `path` when deleted subvolumes wait for
/// it, so it drops them now rather than at the transaction kthread's next tick. Returns how
/// many were waiting when it asked; None when none were or it could not ask (not btrfs, an
/// older kernel, a path that cannot be opened, a fork that failed). Never fails and never
/// waits for the commit: a subvolume it cannot hurry is still dropped at the next tick.
///
/// The ask is START_SYNC, made by a process of its own ([`start_sync_detached`]), because
/// START_SYNC can wait for a whole commit interval. It sets a flag for the transaction
/// kthread and wakes it, and the kthread reads the flag only at the top of its loop: woken
/// while it is still in a pass (finishing a commit), it goes back to sleep for the full
/// interval, and START_SYNC waits that long for the next periodic commit
/// (`transaction_kthread` and `btrfs_commit_transaction_async`, Linux 7.3). Made in the
/// caller, every ask but the first of a loop of deletions like `snapshots prune`'s landed
/// in the commit the previous ask had started and waited 30.2 s, and a prune of the 447
/// snapshots CI leaves ran past the job's 120 minutes (#2277). Waiting for the commit in
/// flight first is not enough: the kthread still runs a few instructions between
/// finishing a commit and sleeping, and one of 12 asks made back to back from here landed
/// there. A thread is not enough either, because a process does not finish exiting while
/// one of its threads waits in the ioctl: a process that exited 3 s after such an ask was
/// reaped 30.5 s after it started.
pub fn drop_deleted_subvolumes(path: &Path) -> Option<u32> {
    let dir = std::fs::File::open(path).ok()?;
    let waiting = queued(&dir).filter(|&count| count > 0)?;
    start_sync_detached(path).then_some(waiting)
}

/// Make START_SYNC on the filesystem holding `path` from a grandchild that nothing waits
/// for, and return once it is started. The child forks the grandchild and exits at once,
/// and only the child is reaped here, so neither this caller nor this process's exit waits
/// for the commit. The grandchild closes every descriptor it inherited before it opens
/// `path` (so it holds no socket, pipe or lock of this process's), names itself
/// [`KICK_PROCESS_NAME`], asks, and exits. An ask the kthread missed keeps it until the
/// next commit of the transaction it attached to: the next ask that is not missed, or the
/// periodic commit, 30 s at most by default.
fn start_sync_detached(path: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: between the fork and their `_exit` the child and the grandchild make only
    // system calls, on memory prepared before the fork; they allocate nothing and take no
    // lock another thread of this process could hold.
    let child = unsafe { libc::fork() };
    if child == 0 {
        // SAFETY: as above.
        unsafe { kick_from_grandchild(&path) }
    }
    if child < 0 {
        return false;
    }
    let mut status = 0;
    loop {
        // SAFETY: `child` is this process's child and `status` is writable.
        let rc = unsafe { libc::waitpid(child, &mut status, 0) };
        if rc == child {
            return libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
        }
        if rc < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return false;
        }
    }
}

/// The child of [`start_sync_detached`]: fork the grandchild that asks, and exit.
///
/// # Safety
///
/// Called only in a child just forked from a process that may have other threads, so it
/// may use nothing but system calls.
unsafe fn kick_from_grandchild(path: &CStr) -> ! {
    // SAFETY: the caller's contract; each call below is a system call.
    unsafe {
        let grandchild = libc::fork();
        if grandchild != 0 {
            libc::_exit(if grandchild > 0 { 0 } else { 1 });
        }
        libc::syscall(libc::SYS_close_range, 0u32, u32::MAX, 0u32);
        libc::prctl(
            libc::PR_SET_NAME,
            KICK_PROCESS_NAME.as_ptr() as libc::c_ulong,
        );
        let fd = libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        );
        if fd >= 0 {
            let mut transid = 0u64;
            libc::ioctl(fd, BTRFS_IOC_START_SYNC as _, &mut transid as *mut u64);
        }
        libc::_exit(0)
    }
}

/// [`drop_deleted_subvolumes`] on a blocking thread.
pub async fn drop_deleted_subvolumes_async(path: &Path) {
    let path = path.to_path_buf();
    let started = std::time::Instant::now();
    let asked = tokio::task::spawn_blocking({
        let path = path.clone();
        move || drop_deleted_subvolumes(&path)
    })
    .await
    .ok()
    .flatten();
    if let Some(waiting) = asked {
        tracing::debug!(path = %path.display(), waiting, elapsed_ms = started.elapsed().as_millis() as u64,
            "asked btrfs to drop the deleted subvolumes now");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `_IOC(dir, type, nr, size)` as asm-generic/ioctl.h encodes it, which arm64 and x86 use.
    fn ioc(dir: libc::c_ulong, ty: u8, nr: u8, size: usize) -> libc::c_ulong {
        (dir << 30)
            | ((size as libc::c_ulong) << 16)
            | ((ty as libc::c_ulong) << 8)
            | nr as libc::c_ulong
    }

    /// The request numbers are the kernel's: a wrong size changes the number itself, and the
    /// kernel then answers ENOTTY, which [`drop_deleted_subvolumes`] takes for "not btrfs"
    /// and never hurries the cleaner.
    #[test]
    fn the_cleaner_requests_have_the_kernels_numbers() {
        const WRITE: libc::c_ulong = 1;
        const READ: libc::c_ulong = 2;
        assert_eq!(std::mem::size_of::<SubvolWait>(), 16);
        assert_eq!(std::mem::offset_of!(SubvolWait, mode), 8);
        assert_eq!(std::mem::offset_of!(SubvolWait, count), 12);
        assert_eq!(
            BTRFS_IOC_SUBVOL_SYNC_WAIT,
            ioc(WRITE, 0x94, 65, std::mem::size_of::<SubvolWait>())
        );
        assert_eq!(BTRFS_IOC_START_SYNC, ioc(READ, 0x94, 24, 8));
    }

    mod hang_guard {
        include!("../../tests/common/hang_guard.rs");
    }

    /// Delete subvolumes back to back and ask for each to be dropped, as `snapshots prune`
    /// does through `remove_snapshot_dir`. Each ask but the first lands while the commit the
    /// previous one started is still running; the transaction kthread is awake then, so the
    /// kick is lost and START_SYNC waits for the next periodic commit, 30 s, once per
    /// subvolume. A prune of the 447 snapshots CI leaves ran past the job's 120 minutes that
    /// way (#2277). Healthy asks take milliseconds, so the guard only fires on that wait.
    #[test]
    fn asking_after_each_of_many_deletions_never_waits_for_the_periodic_commit() {
        const DELETIONS: usize = 12;
        let root = tempfile::tempdir_in("/mnt/fcvm-btrfs").expect("temp dir on the btrfs store");
        assert_eq!(
            nix::sys::statfs::statfs(root.path())
                .unwrap()
                .filesystem_type(),
            nix::sys::statfs::BTRFS_SUPER_MAGIC,
            "/mnt/fcvm-btrfs is not btrfs here, so this test would not cover a deletion"
        );
        let dir = root.path().to_path_buf();
        let (done, deletions) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for i in 0..DELETIONS {
                let subvolume = dir.join(format!("generation-{i}"));
                for verb in ["create", "delete"] {
                    let status = std::process::Command::new("btrfs")
                        .args(["subvolume", verb])
                        .arg(&subvolume)
                        .stdout(std::process::Stdio::null())
                        .status()
                        .expect("running btrfs");
                    assert!(status.success(), "btrfs subvolume {verb} {i}: {status}");
                }
                if done.send(drop_deleted_subvolumes(&dir)).is_err() {
                    return;
                }
            }
        });
        let guard = hang_guard::HangGuard::start();
        let mut asked = 0;
        for i in 0..DELETIONS {
            let waiting = guard.recv(
                &deletions,
                &format!("the ask after deletion {i} of {DELETIONS} to return"),
            );
            asked += usize::from(waiting.is_some());
        }
        assert!(
            asked > 0,
            "no deletion was ever queued for the cleaner, so nothing here asked for a commit"
        );
    }

    /// A path that cannot be opened asks nothing and fails nothing.
    #[test]
    fn a_missing_path_asks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(drop_deleted_subvolumes(&dir.path().join("gone")), None);
    }

    /// The body of `name` in `source`, up to the closing brace at the start of a line.
    fn body<'a>(source: &'a str, name: &str) -> &'a str {
        let start = source
            .find(name)
            .unwrap_or_else(|| panic!("{name} is not in the source"));
        let rest = &source[start..];
        &rest[..rest.find("\n}\n").expect("the end of the function")]
    }

    /// Every deletion of a snapshot subvolume asks the cleaner to drop it now (#2266). A
    /// generation the deletion left mapped by a running VM is queued for the cleaner only when
    /// that VM's VMM exits, so a VM's teardown asks too, after its processes are gone. Without
    /// either, the generations deleted in 30 s are dropped in one pass that stalls every
    /// restore on the host for up to 1.3 s; the stall is a kernel timing a unit test cannot
    /// produce on every run, so the two call sites are held here.
    #[test]
    fn deleting_a_generation_asks_the_cleaner_to_drop_it_now() {
        let disk = include_str!("disk.rs");
        let remove = body(disk, "pub async fn remove_snapshot_dir(");
        let deleted = remove
            .find("delete_subvolume(dir).await")
            .expect("remove_snapshot_dir deletes the snapshot's subvolume");
        let asked = remove
            .find("crate::storage::cleaner::drop_deleted_subvolumes_async(")
            .expect("remove_snapshot_dir asks the cleaner to drop what it deleted");
        assert!(asked > deleted, "the cleaner is asked after the delete");

        let common = include_str!("../commands/common.rs");
        let teardown = body(common, "async fn cleanup_vm_inner(");
        let reaped = teardown
            .find("--- Phase 3")
            .expect("the teardown's processes are gone before its network phase");
        let asked = teardown
            .find("crate::storage::cleaner::drop_deleted_subvolumes_async(")
            .expect("a VM's teardown asks the cleaner to drop the generation its VMM held");
        assert!(
            asked > reaped,
            "the cleaner is asked once the VMM has exited"
        );
    }
}
