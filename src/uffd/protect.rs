//! The userfaultfd write-protection a probe clone's server uses to track the pages the guest
//! writes (`server::WriteTracker`). The `userfaultfd` crate registers and clears it; its copy
//! takes no mode, so the write-protected copy is an ioctl here.
//!
//! Nothing else registers write-protection: a serve and every other restore register missing
//! faults only, as Firecracker does.

use std::os::fd::AsRawFd;
use userfaultfd::{IoctlFlags, RegisterMode, Uffd};

/// `_IOWR(0xAA, 0x03, struct uffdio_copy)`, the struct being 40 bytes.
const UFFDIO_COPY: libc::c_ulong = 0xc028_aa03;
const UFFDIO_COPY_MODE_WP: u64 = 1 << 1;

#[repr(C)]
struct UffdioCopy {
    dst: u64,
    src: u64,
    len: u64,
    mode: u64,
    copy: i64,
}

/// Registers `len` bytes at `start` for write-protect faults as well as missing ones, on the
/// userfaultfd `uffd` that already registered them for missing faults (Firecracker's own
/// registration). The kernel allows it because the range belongs to the same userfaultfd.
/// Fails when the range does not then offer `UFFDIO_WRITEPROTECT`.
pub(crate) fn register_missing_and_protect(
    uffd: &Uffd,
    start: u64,
    len: u64,
) -> anyhow::Result<()> {
    let ioctls = uffd.register_with_mode(
        start as *mut libc::c_void,
        len as usize,
        RegisterMode::MISSING | RegisterMode::WRITE_PROTECT,
    )?;
    anyhow::ensure!(
        ioctls.contains(IoctlFlags::WRITE_PROTECT),
        "the range offers no UFFDIO_WRITEPROTECT ({ioctls:?})"
    );
    Ok(())
}

/// `UFFDIO_COPY` of `len` bytes at `src` to `dst` with `UFFDIO_COPY_MODE_WP`, waking the
/// faulter: the page is installed write-protected. A failure comes back as the `userfaultfd`
/// crate reports a copy that made no progress, the negated errno in `PartiallyCopied`, which
/// `prefetch::errno_of` decodes, so a caller handles it as it handles the crate's own copy.
///
/// # Safety
///
/// `src` must be `len` readable bytes, and `dst` a granule-aligned address inside a range
/// registered with `uffd` for write-protect faults.
pub(crate) unsafe fn copy_protected(
    uffd: &impl AsRawFd,
    src: *const u8,
    dst: usize,
    len: usize,
) -> userfaultfd::Result<usize> {
    let mut copy = UffdioCopy {
        dst: dst as u64,
        src: src as u64,
        len: len as u64,
        mode: UFFDIO_COPY_MODE_WP,
        copy: 0,
    };
    // SAFETY: the caller's contract; `copy` outlives the call.
    if unsafe { libc::ioctl(uffd.as_raw_fd(), UFFDIO_COPY as _, &mut copy) } == 0 {
        return Ok(copy.copy as usize);
    }
    let errno = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    if copy.copy > 0 {
        return Ok(copy.copy as usize);
    }
    Err(userfaultfd::Error::PartiallyCopied(
        (-(errno as isize)) as usize,
    ))
}

/// `_IOWR(0xAA, 0x08, struct uffdio_poison)`, the struct being 32 bytes.
const UFFDIO_POISON: libc::c_ulong = 0xc020_aa08;
const UFFDIO_POISON_MODE_DONTWAKE: u64 = 1 << 0;

#[repr(C)]
struct UffdioPoison {
    start: u64,
    len: u64,
    mode: u64,
    updated: i64,
}

/// Puts a poison marker where the `len` bytes at `start` have no page, and wakes nobody. An
/// access to them then fails instead of faulting to the userfaultfd. Refused with `EEXIST`
/// where there is a page, or a marker. It allocates no page. A failure is reported as in
/// [`copy_protected`].
pub(crate) fn poison_without_waking(
    uffd: &impl AsRawFd,
    start: usize,
    len: usize,
) -> userfaultfd::Result<()> {
    let mut poison = UffdioPoison {
        start: start as u64,
        len: len as u64,
        mode: UFFDIO_POISON_MODE_DONTWAKE,
        updated: 0,
    };
    // SAFETY: `poison` outlives the call, which reads and writes nothing else of this process.
    if unsafe { libc::ioctl(uffd.as_raw_fd(), UFFDIO_POISON as _, &mut poison) } == 0 {
        return Ok(());
    }
    let errno = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    Err(userfaultfd::Error::PartiallyCopied(
        (-(errno as isize)) as usize,
    ))
}

/// Clears the write-protection of `len` bytes at `start` and wakes the threads waiting on
/// them.
pub(crate) fn clear_protection(uffd: &Uffd, start: usize, len: usize) -> userfaultfd::Result<()> {
    uffd.remove_write_protection(start as *mut libc::c_void, len, true)
}
