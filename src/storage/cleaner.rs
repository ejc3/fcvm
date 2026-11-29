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

use std::os::fd::AsRawFd;
use std::path::Path;

/// `BTRFS_IOC_SUBVOL_SYNC_WAIT`: `_IOW(0x94, 65, struct btrfs_ioctl_subvol_wait)`, Linux 6.8.
const BTRFS_IOC_SUBVOL_SYNC_WAIT: libc::c_ulong = 0x4010_9441;
/// The mode of [`BTRFS_IOC_SUBVOL_SYNC_WAIT`] that counts the deleted subvolumes the cleaner
/// has not dropped yet (`BTRFS_SUBVOL_SYNC_COUNT`).
const BTRFS_SUBVOL_SYNC_COUNT: u32 = 2;
/// `BTRFS_IOC_START_SYNC`: `_IOR(0x94, 24, __u64)`. Asks the transaction kthread to commit
/// and returns without waiting for the commit; the kthread wakes the cleaner on every pass.
const BTRFS_IOC_START_SYNC: libc::c_ulong = 0x8008_9418;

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
/// many were waiting when it asked; None when none were, a request is already in flight, or
/// it could not ask (not btrfs, an older kernel, a path that cannot be opened). Never fails
/// and never waits: a subvolume it cannot hurry is still dropped at the next tick.
///
/// The request (`BTRFS_IOC_START_SYNC`) blocks its caller until the transaction it names
/// begins to commit, and that can be the kthread's next tick, 30 s later: a request made
/// while the kthread is in a commit of its own wakes a task that is already running, which
/// then sleeps its whole interval (observed: teardowns held 30.0 s in
/// `btrfs_commit_transaction_async < btrfs_ioctl_start_sync`). With the request in the
/// deleting process, a bulk `fcvm snapshots prune --all` of 447 snapshots took over 86
/// minutes on CI against 7 s without it (#2307). So the request is made by a grandchild
/// that nothing waits for ([`request_commit_detached`]), and at most one is in flight per
/// filesystem: the grandchild holds an abstract socket named by the filesystem's id until it
/// exits, and a caller that finds the name taken asks nothing.
pub fn drop_deleted_subvolumes(path: &Path) -> Option<u32> {
    let dir = std::fs::File::open(path).ok()?;
    let waiting = queued(&dir).filter(|&count| count > 0)?;
    let in_flight = kick_in_flight_socket(&dir)?;
    request_commit_detached(&dir, &in_flight).then_some(waiting)
}

/// The abstract socket that marks a commit request in flight on the filesystem of `dir`,
/// bound by this call; None when another process holds it or it cannot be made. Abstract
/// names need no file and the kernel frees one when its last holder exits.
fn kick_in_flight_socket(dir: &std::fs::File) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let fsid = nix::sys::statfs::fstatfs(dir).ok()?.filesystem_id();
    // SAFETY: `fsid_t` is two plain integers.
    let id: [u32; 2] = unsafe { std::mem::transmute(fsid) };
    let name = format!("fcvm-btrfs-cleaner-kick-{:08x}{:08x}", id[0], id[1]);
    // SAFETY: plain socket creation; the descriptor is owned below.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is a new descriptor this function owns.
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    // SAFETY: a zeroed sockaddr_un is valid.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as _;
    // sun_path[0] stays 0: an abstract name.
    for (slot, byte) in addr.sun_path[1..].iter_mut().zip(name.bytes()) {
        *slot = byte as _;
    }
    let len = std::mem::size_of::<libc::sa_family_t>() + 1 + name.len();
    // SAFETY: `addr` is a live sockaddr_un and `len` covers the family and the name.
    let rc = unsafe {
        libc::bind(
            std::os::fd::AsRawFd::as_raw_fd(&fd),
            &addr as *const libc::sockaddr_un as *const libc::sockaddr,
            len as libc::socklen_t,
        )
    };
    (rc == 0).then_some(fd)
}

/// Ask for a commit of the running transaction of the filesystem holding `dir` from a
/// grandchild of this process, which holds `in_flight` (and nothing else this process has
/// open) until the request returns, and return without waiting for it. The child exits at
/// once and is reaped here; the grandchild is reparented and reaped by its new parent.
/// Between the forks only async-signal-safe calls are made: this process can have other
/// threads. False when a fork fails.
fn request_commit_detached(dir: &std::fs::File, in_flight: &std::os::fd::OwnedFd) -> bool {
    use std::os::fd::AsRawFd;
    let (dir_fd, sock_fd) = (dir.as_raw_fd(), in_flight.as_raw_fd());
    let (low, high) = (dir_fd.min(sock_fd), dir_fd.max(sock_fd));
    // SAFETY: the child and the grandchild call only fork, setsid, close_range, ioctl and
    // _exit, all async-signal-safe, and touch no memory another thread could hold locked.
    let child = unsafe { libc::fork() };
    if child < 0 {
        return false;
    }
    if child == 0 {
        unsafe {
            if libc::fork() == 0 {
                libc::setsid();
                // Keep only the two descriptors the request needs: an inherited lock or
                // pipe end must not outlive this process by the request's wait.
                // (A range whose first is past its last is refused and closes nothing.)
                if low > 0 {
                    libc::syscall(libc::SYS_close_range, 0u32, low as u32 - 1, 0u32);
                }
                libc::syscall(libc::SYS_close_range, low as u32 + 1, high as u32 - 1, 0u32);
                libc::syscall(libc::SYS_close_range, high as u32 + 1, u32::MAX, 0u32);
                let mut transid = 0u64;
                libc::ioctl(dir_fd, BTRFS_IOC_START_SYNC as _, &mut transid as *mut u64);
            }
            libc::_exit(0);
        }
    }
    let mut status = 0;
    // SAFETY: `child` is this process's child, which exits at once.
    unsafe { libc::waitpid(child, &mut status, 0) };
    true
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

    /// The deleting process never makes the commit request itself: it can wait out the
    /// transaction kthread's whole interval, and a bulk prune that made it once per deleted
    /// snapshot ran for over 86 minutes (#2307). The request is made only in the grandchild
    /// of `request_commit_detached`, which nothing waits for, and only by a caller that holds
    /// the filesystem's in-flight name. A kernel that loses the kthread's wakeup is not
    /// something a unit test can produce on every run, so the structure is held here.
    #[test]
    fn the_commit_request_is_made_by_a_detached_grandchild() {
        let source = include_str!("cleaner.rs");
        let drop_now = body(source, "pub fn drop_deleted_subvolumes(");
        assert!(
            !drop_now.contains("BTRFS_IOC_START_SYNC as"),
            "drop_deleted_subvolumes makes the commit request in the deleting process"
        );
        let named = drop_now
            .find("kick_in_flight_socket(&dir)?")
            .expect("one request in flight");
        let detached = drop_now
            .find("request_commit_detached(")
            .expect("the request is detached");
        assert!(
            named < detached,
            "the in-flight name is taken before the request"
        );
        let request = body(source, "fn request_commit_detached(");
        let grandchild = request
            .find("if libc::fork() == 0 {")
            .expect("a grandchild");
        let ioctl = request
            .find("BTRFS_IOC_START_SYNC as")
            .expect("the request");
        let reaped = request
            .find("libc::waitpid(child")
            .expect("the child is reaped");
        assert!(grandchild < ioctl && ioctl < reaped, "{request}");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        assert_eq!(code.matches("BTRFS_IOC_START_SYNC as").count(), 1);
    }

    /// While another process holds the filesystem's in-flight name, a caller asks nothing,
    /// and once the name is free it is taken again.
    #[test]
    fn one_commit_request_in_flight_per_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::open(dir.path()).unwrap();
        let held = kick_in_flight_socket(&file).expect("the name is free");
        assert!(
            kick_in_flight_socket(&file).is_none(),
            "a second request while one is in flight"
        );
        drop(held);
        assert!(kick_in_flight_socket(&file).is_some());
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
