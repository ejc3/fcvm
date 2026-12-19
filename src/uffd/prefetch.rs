//! Replaying a recorded working set into a restoring clone.
//!
//! [`plan`] turns a [`PageSet`](super::working_set::PageSet) of snapshot file offsets into the
//! host-address ranges of one particular clone, coalesced into as few pieces as possible;
//! [`populate_chunk`] materialises one piece with a single `UFFDIO_COPY`/`UFFDIO_CONTINUE`.
//!
//! Two properties matter and are enforced here rather than by the caller:
//!
//! * **Speculation never blocks demand.** A piece is populated in bounded chunks so the fault
//!   handler can interleave real faults between them; a guest that resumes mid-prefetch waits
//!   for at most one chunk, not for the whole set.
//! * **Speculation never breaks the guest.** Nothing in here can fail a restore. A page that
//!   is already present, a clone that exits mid-prefetch, or a kernel error all stop the
//!   prefetch and leave the VM to fault on demand, which is exactly the behaviour of a
//!   snapshot with no recording at all.

use std::os::fd::AsRawFd;

use tracing::debug;
use userfaultfd::Uffd;

use super::working_set::{OrderedRuns, PageSet};

/// Bytes populated per ioctl.
///
/// This is the latency a demand fault can spend queued behind speculation, so it is small
/// enough to be invisible (~100 us of `memcpy` on this host) while still amortising the ioctl
/// over 512 4 KiB pages. It is also exactly one 2 MiB granule, so a hugepage clone never gets
/// a chunk that splits a page.
pub const CHUNK_BYTES: usize = 2 * 1024 * 1024;

/// One guest memory region of a clone, as needed to place snapshot offsets in its address
/// space. A view of the handshake's `GuestRegionUffdMapping`, not the wire type.
#[derive(Debug, Clone, Copy)]
pub struct Region {
    /// Where this region starts in the clone's address space.
    pub base_host_virt_addr: u64,
    /// Where this region starts in the snapshot memory file.
    pub file_offset: u64,
    /// Length of the region, in bytes.
    pub size: usize,
}

/// A contiguous piece of prefetch work: `len` bytes of the snapshot at `file_offset`, to be
/// materialised at `host_addr` in the clone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub host_addr: usize,
    pub file_offset: u64,
    pub len: usize,
}

/// Where prefetched bytes come from — the mode-specific half of [`populate`].
#[derive(Clone, Copy)]
pub enum Source<'a> {
    /// A read-only mapping of the snapshot memory file. Pages are copied out of it into the
    /// clone's private anonymous memory (`UFFDIO_COPY`).
    Copy(&'a [u8]),
    /// The clone already maps the shared snapshot memfd `MAP_PRIVATE`; the page only needs a
    /// (read-only) PTE (`UFFDIO_CONTINUE`). No bytes move.
    Minor,
    /// The kernel's shared zero page, mapped read-only (`UFFDIO_ZEROPAGE`). No bytes move and
    /// the clone holds no memory for the range until the guest writes it, and that write is
    /// the kernel's own copy-on-write fault, which a clone registered for MISSING faults only
    /// takes without the server.
    ZeroPage,
}

/// Why a prefetch stopped short. Neither variant is an error the caller propagates: both mean
/// "these pages stay unpopulated and will fault on demand", which is the no-recording
/// behaviour.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// The clone's address space is gone (it exited). Stop prefetching, quietly.
    VmGone,
    /// The kernel refused; the reason is logged.
    Refused,
}

/// Place a recorded working set in one clone's address space.
///
/// Runs are clipped to the regions the clone actually mapped, aligned out to its page size
/// (prefetching a few neighbouring pages is free; a partial page is not addressable), clipped
/// to the memory file, and finally merged so alignment cannot produce overlapping copies.
///
/// The plan is lazy, and every recorded run is planned. The hint is untrusted cache state, so
/// planning keeps a fixed ceiling on what it can cost: it splits the set by first-touch tier
/// once, one bitmap per tier, then holds one pending segment, and its work is a pass over each
/// tier's bitmap, whose length the snapshot's memory size fixes. Runs come earliest tier
/// first, so the pages a clone first needs are mapped first. A warmed 128 GiB guest's restore set fragments into millions
/// of runs a few pages long (one clone recorded 3.7M pages in 1.6M runs), so a plan limited
/// to a fixed number of runs leaves most of that set to demand paging.
#[cfg(test)]
pub fn plan<'a>(set: &PageSet, regions: &'a [Region], page_size: usize, mem_len: u64) -> Plan<'a> {
    plan_ordered(
        std::sync::Arc::new(set.by_first_touch()),
        regions,
        page_size,
        mem_len,
    )
}

/// [`plan`] for a set already split by first-touch tier ([`PageSet::by_first_touch`]), which
/// is what the server replays: the store keeps the split current, so a clone's fault path does
/// not wait for it.
pub fn plan_ordered(
    tiers: std::sync::Arc<Vec<PageSet>>,
    regions: &[Region],
    page_size: usize,
    mem_len: u64,
) -> Plan<'_> {
    let usable = page_size.is_power_of_two() && (4096..=CHUNK_BYTES).contains(&page_size);
    // A clone page larger than a recorded granule can hold granules of several tiers, and each
    // tier would plan it again. A bit per clone page keeps it to its earliest tier.
    let planned = (usable && page_size as u64 > super::working_set::GRANULE).then(|| {
        let pages = mem_len.div_ceil(page_size as u64);
        vec![0u64; usize::try_from(pages.div_ceil(64)).unwrap_or(0)]
    });
    Plan {
        runs: usable.then(|| OrderedRuns::from_tiers(tiers)),
        regions,
        page_size,
        mem_len,
        run: None,
        next_region: 0,
        pending: None,
        planned,
        pieces: std::collections::VecDeque::new(),
    }
}

/// The segments of one [`plan`], produced as they are asked for: runs in first-touch order
/// ([`OrderedRuns`]), each placed in the order the regions are listed.
pub struct Plan<'a> {
    /// `None` when the clone's page size cannot be planned for. The plan is then empty.
    runs: Option<OrderedRuns>,
    regions: &'a [Region],
    page_size: usize,
    mem_len: u64,
    /// The run being placed, as `(start, end)` file offsets clipped to the memory file.
    run: Option<(u64, u64)>,
    /// The next region to place `run` in. One run can span several regions.
    next_region: usize,
    /// The newest segment, held back because the next piece may merge into it.
    pending: Option<Segment>,
    /// With clone pages larger than a granule: the clone pages already planned, by file
    /// offset, one bit each.
    planned: Option<Vec<u64>>,
    /// What is left of a placed segment once its planned pages are cut out.
    pieces: std::collections::VecDeque<Segment>,
}

impl Plan<'_> {
    /// Merge `segment` into the pending one, or make it pending and hand back the previous.
    fn offer(&mut self, segment: Segment) -> Option<Segment> {
        let merged = self
            .pending
            .as_mut()
            .is_some_and(|previous| merge(previous, &segment));
        if merged {
            None
        } else {
            self.pending.replace(segment)
        }
    }

    /// Queue the pages of `segment` not planned yet, as contiguous pieces, and mark them.
    fn queue_unplanned(&mut self, segment: Segment) {
        let Some(planned) = self.planned.as_mut() else {
            self.pieces.push_back(segment);
            return;
        };
        let page = self.page_size;
        let first = (segment.file_offset / page as u64) as usize;
        let mut piece: Option<Segment> = None;
        for index in 0..segment.len / page {
            let bit = first + index;
            let (word, mask) = (bit / 64, 1u64 << (bit % 64));
            let fresh = planned.get(word).is_some_and(|w| w & mask == 0);
            if fresh {
                planned[word] |= mask;
                match piece.as_mut() {
                    Some(open) => open.len += page,
                    None => {
                        piece = Some(Segment {
                            host_addr: segment.host_addr + index * page,
                            file_offset: segment.file_offset + (index * page) as u64,
                            len: page,
                        })
                    }
                }
            } else if let Some(done) = piece.take() {
                self.pieces.push_back(done);
            }
        }
        if let Some(done) = piece {
            self.pieces.push_back(done);
        }
    }
}

#[cfg(test)]
impl Plan<'_> {
    /// How far into the recording planning has read, in bytes.
    fn recording_position(&self) -> Option<u64> {
        self.runs.as_ref().map(OrderedRuns::position)
    }
}

impl Iterator for Plan<'_> {
    type Item = Segment;

    fn next(&mut self) -> Option<Segment> {
        loop {
            if let Some(piece) = self.pieces.pop_front() {
                if let Some(previous) = self.offer(piece) {
                    return Some(previous);
                }
                continue;
            }
            let Some((run_offset, run_end)) = self.run else {
                let Some(run) = self.runs.as_mut().and_then(Iterator::next) else {
                    return self.pending.take();
                };
                let run_end = run.offset.saturating_add(run.len).min(self.mem_len);
                if run_end > run.offset {
                    self.run = Some((run.offset, run_end));
                    self.next_region = 0;
                }
                continue;
            };
            let Some(region) = self.regions.get(self.next_region) else {
                self.run = None;
                continue;
            };
            self.next_region += 1;
            let Some(segment) = place(run_offset, run_end, region, self.page_size, self.mem_len)
            else {
                continue;
            };
            self.queue_unplanned(segment);
        }
    }
}

/// The part of the run `[run_offset, run_end)` that lies in `region`, as whole pages of the
/// clone. `None` when the run misses the region or an address does not fit.
fn place(
    run_offset: u64,
    run_end: u64,
    region: &Region,
    page_size: usize,
    mem_len: u64,
) -> Option<Segment> {
    let region_size = u64::try_from(region.size).ok()?;
    let region_end = region.file_offset.checked_add(region_size)?;
    let start = run_offset.max(region.file_offset);
    // The caller clipped `run_end` to the memory file.
    let end = run_end.min(region_end);
    if end <= start {
        return None;
    }

    // Align within the region: the region base is page-aligned, so aligning the offset
    // *relative to it* keeps host addresses aligned too.
    let rel_start = usize::try_from(start - region.file_offset).ok()? & !(page_size - 1);
    let rel_end = usize::try_from(end - region.file_offset)
        .ok()?
        .checked_next_multiple_of(page_size)?
        .min(region.size);
    if rel_end <= rel_start {
        return None;
    }

    // A page that runs past the end of the memory file cannot be copied whole; leave it to
    // the fault path, which zero-fills the missing tail.
    let rel_start_u64 = u64::try_from(rel_start).ok()?;
    let file_offset = region.file_offset.checked_add(rel_start_u64)?;
    let len = rel_end - rel_start;
    let file_end = file_offset.checked_add(u64::try_from(len).ok()?)?;
    if file_end > mem_len {
        return None;
    }
    let host_addr = usize::try_from(region.base_host_virt_addr.checked_add(rel_start_u64)?).ok()?;

    Some(Segment {
        host_addr,
        file_offset,
        len,
    })
}

/// Extend `previous` over `segment` when alignment made the two overlap or abut (two runs in
/// the same page, or two adjacent pages), so nothing is copied twice.
///
/// The gap is computed with `checked_sub` rather than compared: guest memory regions are
/// separate mmaps, so a region holding LATER file offsets can sit at a LOWER host address, and
/// a plain subtraction would underflow on such a snapshot (panicking in debug, silently
/// wrapping in release).
fn merge(previous: &mut Segment, segment: &Segment) -> bool {
    let Some(gap) = segment.host_addr.checked_sub(previous.host_addr) else {
        return false;
    };
    let Ok(gap_u64) = u64::try_from(gap) else {
        return false;
    };
    let Some(expected_offset) = previous.file_offset.checked_add(gap_u64) else {
        return false;
    };
    if gap > previous.len || segment.file_offset != expected_offset {
        return false;
    }
    let Some(merged_len) = gap.checked_add(segment.len) else {
        return false;
    };
    previous.len = previous.len.max(merged_len);
    true
}

/// What one [`populate_chunk_counted`] call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// How far the caller may advance: the bytes this call populated, or one page that was
    /// already present.
    pub advanced: usize,
    /// Bytes this call made resident. Zero when it only stepped over a present page.
    pub populated: usize,
}

impl Progress {
    fn populated(bytes: usize) -> Self {
        Self {
            advanced: bytes,
            populated: bytes,
        }
    }

    fn stepped_over(bytes: usize) -> Self {
        Self {
            advanced: bytes,
            populated: 0,
        }
    }
}

/// Test only: every thread that has called [`populate_chunk_counted`] since the set was
/// last cleared. Replay's thread count is pinned by the threads that copied.
#[cfg(test)]
pub(crate) fn populate_threads_seen() -> PopulateThreadsSeen {
    static SEEN: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<std::thread::ThreadId>>,
    > = std::sync::OnceLock::new();
    PopulateThreadsSeen(SEEN.get_or_init(Default::default))
}

#[cfg(test)]
pub(crate) struct PopulateThreadsSeen(
    &'static std::sync::Mutex<std::collections::HashSet<std::thread::ThreadId>>,
);

#[cfg(test)]
impl PopulateThreadsSeen {
    pub(crate) fn insert(&self, id: std::thread::ThreadId) {
        self.0.lock().unwrap().insert(id);
    }

    pub(crate) fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    pub(crate) fn ids(&self) -> Vec<std::thread::ThreadId> {
        self.0.lock().unwrap().iter().copied().collect()
    }
}

/// [`populate_chunk_counted`], for a caller that only needs to know how far to advance.
#[cfg(test)]
pub fn populate_chunk(
    uffd: &Uffd,
    source: &Source<'_>,
    segment: &Segment,
    done: usize,
    page_size: usize,
    vm_id: &str,
) -> Result<usize, Stop> {
    populate_chunk_counted(uffd, source, segment, done, page_size, vm_id)
        .map(|progress| progress.advanced)
}

/// Materialise up to [`CHUNK_BYTES`] of `segment`, starting `done` bytes into it, in ONE
/// ioctl.
///
/// Returns how far the caller may advance from that point and how much of that this call
/// populated, or the outcome that stopped it.
/// The caller drives this one chunk at a time so it can serve demand faults in between.
/// Partial progress is normal and is reported so the caller can continue from there:
///
/// * `EAGAIN` after progress — the kernel stopped early (`mmap_changing`, or it hit a page
///   that is already present); the copied prefix still counts.
/// * `EAGAIN` with no progress: `mmap_changing` is raised. A balloon's REMOVE event raises
///   it, and it drops only when the thread inside `madvise` runs again, which it can do
///   once the handler has read the event. The kernel populates nothing until then. That
///   is [`Stop::Refused`], never a byte count.
/// * `EEXIST` with no progress — the page is already resident (a demand fault beat us to it,
///   or a previous chunk covered it). Skip exactly one page and carry on.
/// * `ESRCH` — the clone's mm is gone.
pub fn populate_chunk_counted(
    uffd: &Uffd,
    source: &Source<'_>,
    segment: &Segment,
    done: usize,
    page_size: usize,
    vm_id: &str,
) -> Result<Progress, Stop> {
    #[cfg(test)]
    populate_threads_seen().insert(std::thread::current().id());
    let Some(remaining) = segment
        .len
        .checked_sub(done)
        .filter(|remaining| *remaining > 0)
    else {
        return Err(Stop::Refused);
    };
    let Some(host_addr) = segment.host_addr.checked_add(done) else {
        return Err(Stop::Refused);
    };
    let Ok(done_u64) = u64::try_from(done) else {
        return Err(Stop::Refused);
    };
    let Some(file_offset) = segment.file_offset.checked_add(done_u64) else {
        return Err(Stop::Refused);
    };
    let len = CHUNK_BYTES.min(remaining);
    let dst = host_addr as *mut std::ffi::c_void;
    let _call = super::stall::enter(super::stall::Call::Fill);
    let filled = match source {
        Source::Copy(mmap) => {
            // Checked, not indexed. `plan` bounds segments by the `mem_len` it was given,
            // which is a DIFFERENT value from this mapping's length (the caller passes
            // `ctx.mem_size` and `&mmap[..]` separately). They are equal today - both come
            // from the same `metadata().len()` - but nothing enforces it here, and this
            // module promises at the top of the file that it can never fail a restore. A
            // slice index would make a broken invariant a panic inside the fault-handler
            // task, which hangs the guest; refusing degrades to demand paging instead.
            let Ok(file_start) = usize::try_from(file_offset) else {
                return Err(Stop::Refused);
            };
            let Some(file_end) = file_start.checked_add(len) else {
                return Err(Stop::Refused);
            };
            let Some(chunk) = mmap.get(file_start..file_end) else {
                debug!(
                    target: "uffd",
                    vm_id = %vm_id,
                    file_offset,
                    len,
                    mapped = mmap.len(),
                    "prefetch chunk runs past the snapshot mapping"
                );
                return Err(Stop::Refused);
            };
            // SAFETY: `chunk` is a `len`-byte slice of the snapshot mapping, and `dst` is a
            // page-aligned range inside a region the clone registered with this uffd.
            ioctl_progress(unsafe {
                uffd.copy(chunk.as_ptr() as *const std::ffi::c_void, dst, len, true)
            })
        }
        Source::Minor => ioctl_progress(
            uffd.r#continue(dst, len, true)
                .map(|mapped| mapped as usize),
        ),
        Source::ZeroPage => zero_page_range(uffd, host_addr, len),
    };

    match filled {
        Ok(copied) if copied > 0 => Ok(Progress::populated(copied)),
        // The kernel never reports zero-byte success; treat it as no progress rather than
        // spinning on the same address forever.
        Ok(_) => Ok(Progress::stepped_over(page_size.min(len))),
        Err(errno) => match errno {
            Some(libc::EEXIST) => Ok(Progress::stepped_over(page_size.min(len))),
            // The range reaches into memory that was handed to the kernel (`super::handover`),
            // where nothing may be installed. The kernel then installs none of it, so what
            // comes before that memory goes page by page.
            Some(libc::ENOENT) if len > page_size => {
                let page = Segment {
                    len: done.saturating_add(page_size),
                    ..*segment
                };
                populate_chunk_counted(uffd, source, &page, done, page_size, vm_id)
            }
            Some(libc::ENOENT) => Ok(Progress::stepped_over(page_size)),
            Some(libc::ESRCH) => Err(Stop::VmGone),
            // Zero-progress EAGAIN: an event-generating operation is in flight
            // (`mmap_changing`). Nothing is waiting on a speculative page, so give up on
            // this segment rather than spinning; the pages fault on demand.
            Some(libc::EAGAIN) => {
                debug!(
                    target: "uffd",
                    vm_id = %vm_id,
                    addr = format!("0x{host_addr:x}"),
                    "prefetch chunk deferred (mmap_changing)"
                );
                Err(Stop::Refused)
            }
            _ => {
                debug!(
                    target: "uffd",
                    vm_id = %vm_id,
                    addr = format!("0x{host_addr:x}"),
                    errno = ?errno,
                    "prefetch chunk refused by kernel"
                );
                Err(Stop::Refused)
            }
        },
    }
}

/// The bytes a populate ioctl of the `userfaultfd` crate populated, the prefix it populated
/// when it stopped part way included, or the errno it failed with having populated nothing.
fn ioctl_progress(result: userfaultfd::Result<usize>) -> Result<usize, Option<i32>> {
    match result {
        Ok(populated) => Ok(populated),
        // The variant carries the ioctl's signed `copy` field. Only a positive one is a byte
        // count; `errno_of` decodes the rest.
        Err(userfaultfd::Error::PartiallyCopied(copied)) if copied as isize > 0 => Ok(copied),
        Err(e) => Err(errno_of(&e)),
    }
}

/// `UFFDIO_ZEROPAGE` over the `len` bytes at `dst`: the bytes it mapped, the prefix it mapped
/// when it stopped part way included, or the errno it failed with having mapped nothing.
///
/// The kernel reports a fill that stopped part way, at a page already present for one, as
/// `EAGAIN` with the bytes done in the struct's `zeropage` field. The `userfaultfd` crate's
/// `zeropage` returns that as a bare `EAGAIN`, and replay advances by what was mapped, so this
/// issues the ioctl itself.
fn zero_page_range(uffd: &Uffd, dst: usize, len: usize) -> Result<usize, Option<i32>> {
    /// `struct uffdio_zeropage` of `<linux/userfaultfd.h>`.
    #[repr(C)]
    struct UffdioZeropage {
        start: u64,
        len: u64,
        mode: u64,
        zeropage: i64,
    }
    const _: () = assert!(std::mem::size_of::<UffdioZeropage>() == 32);
    /// `UFFDIO_ZEROPAGE`, `_IOWR(0xAA, 0x04, struct uffdio_zeropage)`. x86_64 and arm64 share
    /// the generic ioctl encoding, so the number is the same on both.
    const UFFDIO_ZEROPAGE: u32 = (3 << 30) | (32 << 16) | (0xAA << 8) | 0x04;

    let mut zeropage = UffdioZeropage {
        start: dst as u64,
        len: len as u64,
        // Wake the faulters in the range.
        mode: 0,
        zeropage: 0,
    };
    // SAFETY: an ioctl on a userfaultfd this process holds, with a pointer to a live struct of
    // the layout the kernel reads and writes back.
    let rc = unsafe {
        libc::ioctl(
            uffd.as_raw_fd(),
            UFFDIO_ZEROPAGE as _,
            &mut zeropage as *mut UffdioZeropage,
        )
    };
    if rc == 0 {
        return Ok(len);
    }
    let errno = std::io::Error::last_os_error().raw_os_error();
    match usize::try_from(zeropage.zeropage) {
        Ok(mapped) if mapped > 0 => Ok(mapped),
        _ => Err(errno),
    }
}

/// The raw errno behind a `userfaultfd` error, whichever variant it arrived in.
///
/// The crate pins its own `nix`, so the `Errno` values cannot be matched directly against
/// fcvm's — compare the raw integer instead.
///
/// `PartiallyCopied` is the variant that hides one. The crate builds it from a `UFFDIO_COPY`
/// that failed with `EAGAIN`, and stores the ioctl's signed `copy` field in it as a `usize`.
/// A positive field is a byte count: the kernel copied a prefix, which is progress for the
/// caller to count and not an errno. Otherwise nothing was copied, and the kernel either
/// wrote `-EAGAIN` into the field (6.15 and later) or did not write it at all, which leaves
/// the crate's initial 0 (earlier kernels, in the `mmap_changing` exit taken before the copy
/// starts). Issue #961 was the negated errno read as a byte count.
pub(super) fn errno_of(e: &userfaultfd::Error) -> Option<i32> {
    match e {
        userfaultfd::Error::CopyFailed(errno) | userfaultfd::Error::ZeropageFailed(errno) => {
            Some(*errno as i32)
        }
        userfaultfd::Error::SystemError(errno) => Some(*errno as i32),
        userfaultfd::Error::PartiallyCopied(copy) => match *copy as isize {
            1.. => None,
            0 => Some(libc::EAGAIN),
            negated => i32::try_from(negated.unsigned_abs()).ok(),
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uffd::working_set::GRANULE;

    const G: u64 = GRANULE;
    const PAGE: usize = 4096;

    fn set_of(mem_len: u64, granules: &[u64]) -> PageSet {
        let mut set = PageSet::empty(mem_len);
        for g in granules {
            set.insert_range(g * G, G);
        }
        set
    }

    /// One region at a non-zero host address: file offsets must land at the right host
    /// addresses, and contiguous granules must become ONE segment.
    #[test]
    fn plan_maps_file_offsets_into_the_clone_and_coalesces() {
        let mem_len = 64 * G;
        let regions = [Region {
            base_host_virt_addr: 0x7f00_0000_0000,
            file_offset: 0,
            size: (64 * G) as usize,
        }];
        let set = set_of(mem_len, &[0, 1, 2, 9]);

        assert_eq!(
            plan(&set, &regions, PAGE, mem_len).collect::<Vec<_>>(),
            vec![
                Segment {
                    host_addr: 0x7f00_0000_0000,
                    file_offset: 0,
                    len: 3 * PAGE
                },
                Segment {
                    host_addr: 0x7f00_0000_0000 + 9 * PAGE,
                    file_offset: 9 * G,
                    len: PAGE
                },
            ]
        );
    }

    /// Firecracker splits guest memory into several regions with their own host bases; a run
    /// that spans the boundary must be split at it, not copied across it.
    #[test]
    fn plan_splits_runs_at_region_boundaries() {
        let mem_len = 32 * G;
        let regions = [
            Region {
                base_host_virt_addr: 0x1000_0000,
                file_offset: 0,
                size: (16 * G) as usize,
            },
            Region {
                base_host_virt_addr: 0x9000_0000, // deliberately NOT contiguous with region 0
                file_offset: 16 * G,
                size: (16 * G) as usize,
            },
        ];
        // One run straddling the boundary: granules 15,16,17.
        let set = set_of(mem_len, &[15, 16, 17]);

        assert_eq!(
            plan(&set, &regions, PAGE, mem_len).collect::<Vec<_>>(),
            vec![
                Segment {
                    host_addr: 0x1000_0000 + 15 * PAGE,
                    file_offset: 15 * G,
                    len: PAGE
                },
                Segment {
                    host_addr: 0x9000_0000,
                    file_offset: 16 * G,
                    len: 2 * PAGE
                },
            ]
        );
    }

    /// Guest memory regions are independent mmaps: the region holding LATER file offsets can
    /// sit at a LOWER host address. Planning must handle that without underflowing the
    /// merge arithmetic, and must place every page at its own region's base.
    #[test]
    fn plan_handles_regions_whose_host_addresses_descend() {
        let mem_len = 32 * G;
        let regions = [
            Region {
                base_host_virt_addr: 0x9000_0000, // low file offset, HIGH host address
                file_offset: 0,
                size: (16 * G) as usize,
            },
            Region {
                base_host_virt_addr: 0x1000_0000, // high file offset, LOW host address
                file_offset: 16 * G,
                size: (16 * G) as usize,
            },
        ];
        let set = set_of(mem_len, &[15, 16, 17]);

        assert_eq!(
            plan(&set, &regions, PAGE, mem_len).collect::<Vec<_>>(),
            vec![
                Segment {
                    host_addr: 0x9000_0000 + 15 * PAGE,
                    file_offset: 15 * G,
                    len: PAGE
                },
                Segment {
                    host_addr: 0x1000_0000,
                    file_offset: 16 * G,
                    len: 2 * PAGE
                },
            ]
        );
    }

    /// A 4 KiB-granular recording replayed into a 2 MiB-backed clone: every segment must be
    /// hugepage-aligned and hugepage-sized, and two granules in the same huge page must
    /// produce ONE segment rather than two overlapping ones.
    #[test]
    fn plan_aligns_up_to_the_clone_page_size_without_overlapping() {
        const HUGE: usize = 2 * 1024 * 1024;
        let mem_len = 8 * HUGE as u64;
        let regions = [Region {
            base_host_virt_addr: 0x4000_0000,
            file_offset: 0,
            size: 8 * HUGE,
        }];
        // Granules 1 and 300 are both inside the FIRST 2 MiB page (512 granules); 700 is in
        // the second.
        let set = set_of(mem_len, &[1, 300, 700]);

        let segments: Vec<Segment> = plan(&set, &regions, HUGE, mem_len).collect();
        assert_eq!(
            segments,
            vec![Segment {
                host_addr: 0x4000_0000,
                file_offset: 0,
                len: 2 * HUGE
            }],
            "three scattered 4 KiB granules in two adjacent huge pages = one 4 MiB copy"
        );
        for s in &segments {
            assert_eq!(s.host_addr % HUGE, 0, "segment must be hugepage-aligned");
            assert_eq!(
                s.len % HUGE,
                0,
                "segment must be a whole number of huge pages"
            );
        }
    }

    /// Pages outside what the clone mapped, and pages past the end of the memory file, are
    /// dropped rather than turned into an out-of-bounds copy.
    #[test]
    fn plan_drops_pages_outside_the_regions_and_the_file() {
        let mem_len = 8 * G;
        let regions = [Region {
            base_host_virt_addr: 0x2000_0000,
            file_offset: 2 * G,
            size: (4 * G) as usize, // covers file [2G, 6G)
        }];
        // 0 and 1 are before the region, 6 and 7 after it.
        let set = set_of(mem_len, &[0, 1, 3, 6, 7]);

        assert_eq!(
            plan(&set, &regions, PAGE, mem_len).collect::<Vec<_>>(),
            vec![Segment {
                host_addr: 0x2000_0000 + PAGE,
                file_offset: 3 * G,
                len: PAGE
            }]
        );

        // A region that claims more than the file holds: the tail page is not copyable.
        let short_file = 3 * G + 100;
        let set = set_of(mem_len, &[3]);
        assert!(
            plan(&set, &regions, PAGE, short_file).next().is_none(),
            "a page that runs past the end of the memory file must be left to the fault path"
        );
    }

    #[test]
    fn plan_of_an_empty_set_is_empty() {
        let regions = [Region {
            base_host_virt_addr: 0x1000,
            file_offset: 0,
            size: (8 * G) as usize,
        }];
        assert!(plan(&PageSet::empty(8 * G), &regions, PAGE, 8 * G)
            .next()
            .is_none());
    }

    #[test]
    fn plan_rejects_host_address_overflow() {
        let mem_len = 4 * G;
        let set = set_of(mem_len, &[1]);
        let regions = [Region {
            base_host_virt_addr: u64::MAX - 2047,
            file_offset: 0,
            size: (4 * G) as usize,
        }];
        assert!(
            plan(&set, &regions, PAGE, mem_len).next().is_none(),
            "mapping a file offset must never wrap the clone's host address"
        );
    }

    #[test]
    fn plan_covers_every_run_of_a_badly_fragmented_hint() {
        // A warmed large guest's restore set is millions of runs a few pages long (see `plan`).
        // Every run has to be planned. A plan that keeps only some of them leaves the rest of
        // the recorded set to demand paging.
        let run_count: u64 = 200_000;
        let mem_len = run_count * 2 * G;
        let mut set = PageSet::empty(mem_len);
        for run in 0..run_count {
            set.insert_range(run * 2 * G, G);
        }
        let regions = [Region {
            base_host_virt_addr: 0x4000_0000,
            file_offset: 0,
            size: usize::try_from(mem_len).unwrap(),
        }];
        let mut planned = 0u64;
        let mut bytes = 0u64;
        for segment in plan(&set, &regions, PAGE, mem_len) {
            planned += 1;
            bytes += u64::try_from(segment.len).unwrap();
        }
        assert_eq!(planned, run_count, "every recorded run becomes a segment");
        assert_eq!(bytes, run_count * G, "and every recorded page is planned");
    }

    #[test]
    fn plan_maps_the_earliest_touched_pages_first() {
        // The guest first touched pages at the top of its memory, then the bottom; replay
        // must map them in that order, not in file offset order.
        let mem_len = 1024 * G;
        let mut set = PageSet::empty(mem_len);
        set.insert_range_at(0, 8 * G, 900);
        set.insert_range_at(512 * G, 8 * G, 30);
        set.insert_range_at(1000 * G, 8 * G, 1);
        let regions = [Region {
            base_host_virt_addr: 0x4000_0000,
            file_offset: 0,
            size: usize::try_from(mem_len).unwrap(),
        }];
        let order: Vec<u64> = plan(&set, &regions, PAGE, mem_len)
            .map(|segment| segment.file_offset / G)
            .collect();
        assert_eq!(
            order,
            vec![1000, 512, 0],
            "replay order is not first-touch order"
        );
    }

    /// A clone page larger than a granule that holds granules of several tiers is planned
    /// once, in its earliest tier. Planned again in each later tier, a 2 MiB page replayed
    /// twice and a replay limit spent its budget on the repeat.
    #[test]
    fn a_large_clone_page_is_planned_once_across_tiers() {
        const HUGE: usize = 2 * 1024 * 1024;
        let mem_len = 4 * HUGE as u64;
        let mut set = PageSet::empty(mem_len);
        for (granule, time) in [(1u64, 1), (1025, 1), (300, 15), (1537, 15)] {
            set.insert_range_at(granule * G, G, time);
        }
        let regions = [Region {
            base_host_virt_addr: 0x4000_0000,
            file_offset: 0,
            size: usize::try_from(mem_len).unwrap(),
        }];
        let pages: Vec<u64> = plan(&set, &regions, HUGE, mem_len)
            .flat_map(|segment| {
                let first = segment.file_offset / HUGE as u64;
                first..first + (segment.len / HUGE) as u64
            })
            .collect();
        assert_eq!(
            pages,
            vec![0, 2, 3],
            "a clone page was planned more than once"
        );
    }

    #[test]
    fn plan_reads_the_recording_no_further_than_it_is_consumed() {
        // Replay populates from the first segment on, so planning must not walk the whole
        // recording first.
        let run_count: u64 = 10_000;
        let mem_len = run_count * 2 * G;
        let mut set = PageSet::empty(mem_len);
        for run in 0..run_count {
            set.insert_range(run * 2 * G, G);
        }
        let regions = [Region {
            base_host_virt_addr: 0x4000_0000,
            file_offset: 0,
            size: usize::try_from(mem_len).unwrap(),
        }];
        let mut planned = plan(&set, &regions, PAGE, mem_len);
        assert!(planned.next().is_some());
        let read = planned
            .recording_position()
            .expect("a usable page size plans from the recording");
        assert!(
            read <= 3 * G,
            "a segment needs its own run and the one after it, which might have merged into \
             it, but planning read {read} bytes into a {mem_len}-byte recording"
        );
    }

    // =========================================================================
    // Against a real userfaultfd. These stand in for a clone's guest memory:
    // anonymous MAP_PRIVATE pages registered MISSING, exactly what Firecracker
    // hands the server in COPY mode.
    // =========================================================================

    use std::os::unix::io::AsRawFd;

    /// Anonymous private memory, like a clone's guest RAM before restore.
    fn guest_memory(len: usize) -> usize {
        // SAFETY: a fresh anonymous mapping; the address is returned to the caller.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED, "mmap guest memory");
        p as usize
    }

    fn register_missing(base: usize, len: usize) -> Uffd {
        register_missing_with(base, len, userfaultfd::FeatureFlags::empty())
    }

    /// [`register_missing`] on a userfaultfd that also asked the kernel for `features`.
    /// Firecracker asks for `EVENT_REMOVE` when the clone has a balloon:
    /// `madvise(MADV_DONTNEED)` on the range then queues a REMOVE event and blocks until the
    /// handler reads it.
    fn register_missing_with(base: usize, len: usize, features: userfaultfd::FeatureFlags) -> Uffd {
        let uffd = userfaultfd::UffdBuilder::new()
            .close_on_exec(true)
            .non_blocking(true)
            .user_mode_only(true)
            .require_features(features)
            .create()
            .expect("creating userfaultfd (via /dev/userfaultfd)");
        uffd.register(base as *mut std::ffi::c_void, len)
            .expect("registering guest memory");
        uffd
    }

    /// Block until the uffd has an event, or give up. Event-driven, never a sleep:
    /// `poll` returns the instant the kernel queues the fault.
    fn wait_for_event(uffd: &Uffd, timeout_ms: i32) -> bool {
        let mut pfd = libc::pollfd {
            fd: uffd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialised pollfd, owned fd.
        unsafe { libc::poll(&mut pfd, 1, timeout_ms) > 0 }
    }

    fn read_u8(addr: usize) -> u8 {
        // SAFETY: `addr` is inside a live mapping.
        unsafe { std::ptr::read_volatile(addr as *const u8) }
    }

    /// Populate a whole plan, asserting nothing refuses it.
    fn run_plan(uffd: &Uffd, source: &Source<'_>, segments: &[Segment], page_size: usize) {
        for segment in segments {
            let mut done = 0usize;
            while done < segment.len {
                match populate_chunk(uffd, source, segment, done, page_size, "test") {
                    Ok(progress) => done += progress,
                    Err(stop) => panic!("prefetch stopped: {stop:?}"),
                }
            }
        }
    }

    /// The planner's memory length and the COPY mapping length are separate inputs. A broken
    /// caller invariant must refuse the speculative range, not panic the clone handler while
    /// its VMM remains blocked on userfaultfd memory.
    #[test]
    fn populate_chunk_refuses_a_copy_range_past_the_source() {
        let base = guest_memory(PAGE);
        let uffd = register_missing(base, PAGE);
        let snapshot = vec![0xAB; PAGE];
        let segment = Segment {
            host_addr: base,
            file_offset: PAGE as u64,
            len: PAGE,
        };

        assert_eq!(
            populate_chunk(
                &uffd,
                &Source::Copy(&snapshot),
                &segment,
                0,
                PAGE,
                "copy-range-boundary",
            ),
            Err(Stop::Refused),
            "an unavailable source range must fall back to demand paging"
        );

        // SAFETY: unmapping our own mapping.
        unsafe { libc::munmap(base as *mut std::ffi::c_void, PAGE) };
    }

    /// The crate reports every `UFFDIO_COPY` that failed with `EAGAIN` as `PartiallyCopied`,
    /// carrying the ioctl's `copy` field cast to `usize`. With nothing copied the kernel
    /// leaves `-EAGAIN` there (6.15 and later) or does not write the field at all, so the
    /// crate's initial 0 comes back (earlier kernels). Both are an errno, and only a positive
    /// field is a byte count. Issue #961: the wrapped `-EAGAIN` was read as progress.
    #[test]
    fn errno_of_reads_a_copy_that_made_no_progress_as_eagain() {
        let negated = userfaultfd::Error::PartiallyCopied(-(libc::EAGAIN as isize) as usize);
        assert_eq!(
            errno_of(&negated),
            Some(libc::EAGAIN),
            "the copy field holds -EAGAIN; it is an errno, not a byte count"
        );
        assert_eq!(
            errno_of(&userfaultfd::Error::PartiallyCopied(0)),
            Some(libc::EAGAIN),
            "a copy field the kernel never wrote is the same EAGAIN with no progress"
        );
        assert_eq!(
            errno_of(&userfaultfd::Error::PartiallyCopied(PAGE)),
            None,
            "a positive copy field is progress for the caller to count, not an error"
        );
    }

    /// Issue #961, replay half. While a REMOVE event is unread the context's `mmap_changing`
    /// stays raised, and the kernel answers every `UFFDIO_COPY` with `EAGAIN` and no
    /// progress. That is a refusal: the replay loop drains the queue before its next
    /// populate. Counted as progress it advanced `done` by the wrapped
    /// `-EAGAIN`, which overflows in a debug build and reports pages nobody copied in release.
    #[test]
    fn populate_chunk_refuses_while_a_remove_event_is_unread() {
        const PAGES: usize = 4;
        let len = PAGES * PAGE;
        let snapshot = vec![0xC3u8; len];
        let base = guest_memory(len);
        let uffd = register_missing_with(base, len, userfaultfd::FeatureFlags::EVENT_REMOVE);

        // The balloon. madvise raises mmap_changing, queues the REMOVE and sleeps until the
        // event is read.
        let balloon = std::thread::spawn(move || {
            // SAFETY: advising this test's own live mapping.
            unsafe { libc::madvise(base as *mut std::ffi::c_void, PAGE, libc::MADV_DONTNEED) }
        });
        assert!(
            wait_for_event(&uffd, 5000),
            "the REMOVE event never reached the userfaultfd"
        );

        let segment = Segment {
            host_addr: base + PAGE,
            file_offset: PAGE as u64,
            len: 2 * PAGE,
        };
        let populate = || {
            populate_chunk(
                &uffd,
                &Source::Copy(&snapshot),
                &segment,
                0,
                PAGE,
                "remove-unread",
            )
        };
        let while_unread = populate();

        // Read the event and let madvise return before asserting, so a failure here cannot
        // leave the balloon thread asleep in the kernel.
        let event = uffd.read_event().expect("reading the REMOVE event");
        assert_eq!(balloon.join().expect("balloon thread"), 0, "madvise");
        assert!(
            matches!(event, Some(userfaultfd::Event::Remove { .. })),
            "expected the queued REMOVE, got {event:?}"
        );

        assert_eq!(
            while_unread,
            Err(Stop::Refused),
            "UFFDIO_COPY copied nothing while the REMOVE event was unread; that is a \
             refusal, never a byte count"
        );

        // Control: the unread event was the only thing in the way. With it read and madvise
        // returned, the same chunk populates and carries the snapshot's bytes.
        assert_eq!(populate(), Ok(2 * PAGE));
        assert_eq!(read_u8(base + PAGE), 0xC3);

        // SAFETY: unmapping our own mapping.
        unsafe { libc::munmap(base as *mut std::ffi::c_void, len) };
    }

    /// A page in the recorded set is resident with the right contents and produces NO fault
    /// when the guest reads it; a page outside the set still faults normally. This is the
    /// whole feature in one test.
    #[test]
    fn prefetched_pages_carry_snapshot_content_and_never_fault() {
        const PAGES: usize = 8;
        let len = PAGES * PAGE;
        // "Snapshot": page i is filled with byte i + 1.
        let snapshot: Vec<u8> = (0..PAGES)
            .flat_map(|i| std::iter::repeat_n(i as u8 + 1, PAGE))
            .collect();

        let base = guest_memory(len);
        let uffd = register_missing(base, len);
        let regions = [Region {
            base_host_virt_addr: base as u64,
            file_offset: 0,
            size: len,
        }];

        let recorded = set_of(len as u64, &[0, 1, 2, 5]);
        let segments: Vec<Segment> = plan(&recorded, &regions, PAGE, len as u64).collect();
        assert_eq!(segments.len(), 2, "0-2 coalesce, 5 stands alone");
        run_plan(&uffd, &Source::Copy(&snapshot), &segments, PAGE);

        for page in [0usize, 1, 2, 5] {
            assert_eq!(
                read_u8(base + page * PAGE),
                page as u8 + 1,
                "prefetched page {page} must hold snapshot content"
            );
        }
        assert!(
            !wait_for_event(&uffd, 0),
            "reading a prefetched page must not generate a fault - that is the point"
        );

        // A page that was NOT recorded still faults, proving the registration is live and
        // that prefetch degrades to demand paging for anything it missed.
        let reader = std::thread::spawn(move || read_u8(base + 3 * PAGE));
        assert!(
            wait_for_event(&uffd, 5000),
            "an unrecorded page must still fault"
        );
        let event = uffd.read_event().unwrap().expect("queued fault");
        let fault_addr = match event {
            userfaultfd::Event::Pagefault { addr, .. } => addr as usize & !(PAGE - 1),
            other => panic!("expected a page fault, got {other:?}"),
        };
        assert_eq!(fault_addr, base + 3 * PAGE);
        // SAFETY: resolving the pending fault at a registered address.
        unsafe {
            uffd.copy(
                snapshot[3 * PAGE..].as_ptr() as *const std::ffi::c_void,
                fault_addr as *mut std::ffi::c_void,
                PAGE,
                true,
            )
        }
        .unwrap();
        assert_eq!(reader.join().unwrap(), 4);

        // SAFETY: unmapping our own mapping.
        unsafe { libc::munmap(base as *mut std::ffi::c_void, len) };
    }

    /// A corrupt record must cost nothing but the prefetch: the clone restores on demand,
    /// with the RIGHT BYTES, and never hangs.
    ///
    /// Ported from the closed #742 branch, which had it as an end-to-end serve test. Valid
    /// magic is the dangerous shape — it is exactly what a length or checksum check can wave
    /// through — and a bitmap that silently replayed the WRONG pages into a guest would look
    /// like success from the outside. So every case here pins all three outcomes: nothing
    /// replayed, every page faulted on demand, and the bytes the guest reads are correct.
    #[test]
    fn a_corrupt_working_set_falls_back_to_on_demand_faulting() {
        use crate::uffd::working_set::WorkingSetStore;

        const PAGES: usize = 6;
        let len = PAGES * PAGE;
        // "Snapshot": page i is filled with byte i + 1.
        let snapshot: Vec<u8> = (0..PAGES)
            .flat_map(|i| std::iter::repeat_n(i as u8 + 1, PAGE))
            .collect();

        // Each case writes a working-set file that has a VALID `FCVMWSET` magic and is
        // unusable after it. Building the bytes by hand (rather than via the encoder) means
        // the test cannot be fooled by a change to the encoder itself.
        type Corrupt = Box<dyn Fn(&std::path::Path, u64)>;
        let cases: Vec<(&str, Corrupt)> = vec![
            // The #742 payload: valid magic, garbage after it, shorter than a header.
            (
                "valid magic, garbage body",
                Box::new(|ws: &std::path::Path, _len: u64| {
                    std::fs::write(ws, b"FCVMWSET this is not a working set").unwrap();
                }),
            ),
            // Structurally perfect for ANOTHER image: right magic, version, granule, image
            // size, granule count and bitmap length, claiming every page. A length or
            // checksum check waves this through; only the identity key rejects it. If it
            // were replayed, a foreign bitmap would populate this guest.
            (
                "well-formed but foreign",
                Box::new(|ws: &std::path::Path, len: u64| {
                    let granules = len.div_ceil(GRANULE);
                    let mut buf = Vec::new();
                    buf.extend_from_slice(b"FCVMWSET");
                    buf.extend_from_slice(&1u64.to_le_bytes()); // version
                    buf.extend_from_slice(&GRANULE.to_le_bytes());
                    buf.extend_from_slice(&len.to_le_bytes());
                    buf.extend_from_slice(&granules.to_le_bytes());
                    buf.extend_from_slice(&[0xAAu8; 32]); // a key that is not this image's
                    for _ in 0..granules.div_ceil(64) {
                        buf.extend_from_slice(&u64::MAX.to_le_bytes()); // every page "recorded"
                    }
                    std::fs::write(ws, &buf).unwrap();
                }),
            ),
            // A genuine record for THIS image, one byte short. Produced through the real API
            // so the header and key are authentic and only the bitmap is truncated.
            (
                "authentic header, truncated bitmap",
                Box::new(|ws: &std::path::Path, len: u64| {
                    let image = ws.with_file_name("memory.bin");
                    let store = WorkingSetStore::open(
                        &image,
                        len,
                        &image.with_file_name("config.json"),
                        &image.with_file_name("snapshot.lock"),
                        &crate::uffd::WorkingSetKey::UNKEYED,
                    )
                    .unwrap();
                    let mut observed = store.recorder();
                    observed.insert_range(0, len);
                    assert!(store.merge_and_persist(&observed).unwrap().persisted);
                    let mut good = std::fs::read(ws).unwrap();
                    good.truncate(good.len() - 1);
                    std::fs::write(ws, &good).unwrap();
                }),
            ),
        ];

        for (label, write_corrupt) in cases {
            let dir = tempfile::tempdir().unwrap();
            let image = dir.path().join("memory.bin");
            let generation_config = dir.path().join("config.json");
            std::fs::write(&generation_config, b"generation-1").unwrap();
            std::fs::write(&image, &snapshot).unwrap();
            write_corrupt(
                &WorkingSetStore::path_for(&image, &crate::uffd::WorkingSetKey::UNKEYED),
                len as u64,
            );

            // 1. Nothing is replayed: the record is refused, so there is no plan at all.
            let generation_lock = dir.path().join("snapshot.lock");
            let store = WorkingSetStore::open(
                &image,
                len as u64,
                &generation_config,
                &generation_lock,
                &crate::uffd::WorkingSetKey::UNKEYED,
            )
            .unwrap();
            let recorded = store.to_prefetch();
            assert!(
                recorded.is_empty(),
                "[{label}] a corrupt record must never be replayed"
            );

            let base = guest_memory(len);
            let uffd = register_missing(base, len);
            let regions = [Region {
                base_host_virt_addr: base as u64,
                file_offset: 0,
                size: len,
            }];
            let segments: Vec<Segment> = plan(&recorded, &regions, PAGE, len as u64).collect();
            assert!(
                segments.is_empty(),
                "[{label}] nothing to prefetch means no segments"
            );
            run_plan(&uffd, &Source::Copy(&snapshot), &segments, PAGE);

            // 2. Every page is served on demand, and 3. carries the right bytes.
            let mut faults = 0u64;
            for page in 0..PAGES {
                let reader = std::thread::spawn(move || read_u8(base + page * PAGE));
                assert!(
                    wait_for_event(&uffd, 5000),
                    "[{label}] page {page} must fault - the fallback is demand paging"
                );
                let event = uffd.read_event().unwrap().expect("queued fault");
                let fault_addr = match event {
                    userfaultfd::Event::Pagefault { addr, .. } => addr as usize & !(PAGE - 1),
                    other => panic!("[{label}] expected a page fault, got {other:?}"),
                };
                assert_eq!(fault_addr, base + page * PAGE, "[{label}] wrong fault addr");
                faults += 1;
                // SAFETY: resolving the pending fault at a registered address.
                unsafe {
                    uffd.copy(
                        snapshot[page * PAGE..].as_ptr() as *const std::ffi::c_void,
                        fault_addr as *mut std::ffi::c_void,
                        PAGE,
                        true,
                    )
                }
                .unwrap();
                assert_eq!(
                    reader.join().unwrap(),
                    page as u8 + 1,
                    "[{label}] page {page} must hold its snapshot byte"
                );
            }
            assert_eq!(
                faults, PAGES as u64,
                "[{label}] every page must have been served on demand"
            );

            // The corrupt file is REPAIRED rather than left to poison every later restore:
            // the image is unchanged, so publication passes the identity gate and the next
            // server replays a correct record.
            let mut observed = store.recorder();
            observed.insert_range(0, 2 * GRANULE);
            let outcome = store.merge_and_persist(&observed).unwrap();
            assert!(
                outcome.persisted && !outcome.superseded,
                "[{label}] recording over a corrupt record must repair it"
            );
            let repaired = WorkingSetStore::open(
                &image,
                len as u64,
                &generation_config,
                &generation_lock,
                &crate::uffd::WorkingSetKey::UNKEYED,
            )
            .unwrap()
            .to_prefetch();
            assert_eq!(repaired.len(), 2, "[{label}] the repaired record must load");

            // SAFETY: unmapping our own mapping.
            unsafe { libc::munmap(base as *mut std::ffi::c_void, len) };
        }
    }

    /// Prefetching a page the guest already faulted (EEXIST) is a no-op, not a failure: the
    /// two paths race by design.
    #[test]
    fn prefetch_tolerates_an_already_resident_page() {
        let len = 4 * PAGE;
        let snapshot = vec![0xABu8; len];
        let base = guest_memory(len);
        let uffd = register_missing(base, len);
        let segment = Segment {
            host_addr: base,
            file_offset: 0,
            len,
        };

        // Populate once...
        run_plan(&uffd, &Source::Copy(&snapshot), &[segment], PAGE);
        // ...and again over the same range. Every page is present now, so each chunk reports
        // EEXIST with no progress and the loop must still terminate having covered it.
        let mut done = 0usize;
        let mut iterations = 0;
        while done < segment.len {
            done += populate_chunk(
                &uffd,
                &Source::Copy(&snapshot),
                &segment,
                done,
                PAGE,
                "test",
            )
            .expect("EEXIST must not abort a prefetch");
            iterations += 1;
            assert!(iterations <= len / PAGE, "must not spin on a present page");
        }
        assert_eq!(read_u8(base), 0xAB);

        // SAFETY: unmapping our own mapping.
        unsafe { libc::munmap(base as *mut std::ffi::c_void, len) };
    }

    /// ISOLATION. Prefetch touches pages the guest never asked for, so it must be proven that
    /// a prefetched page is private: two clones prefetched from ONE snapshot mapping, one
    /// writes, and the other clone AND the snapshot file on disk must be untouched.
    ///
    /// This is the mechanism-level version of `test_snapshot_clone_isolation_*`; it fails in
    /// milliseconds if someone maps the snapshot writable or shared.
    #[test]
    fn prefetched_pages_are_private_to_each_clone() {
        use std::io::Write;

        const PAGES: usize = 4;
        let len = PAGES * PAGE;

        // A real snapshot file, mapped read-only exactly the way the server maps it.
        let fixture = tempfile::Builder::new()
            .prefix("fcvm-prefetch-iso-")
            .tempdir()
            .unwrap();
        let path = fixture.path().join("memory.bin");
        let mut f = std::fs::File::create(&path).unwrap();
        for page in 0..PAGES {
            f.write_all(&vec![0x10u8 + page as u8; PAGE]).unwrap();
        }
        f.sync_all().unwrap();
        drop(f);
        let original = std::fs::read(&path).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        // SAFETY: read-only mapping of a file nothing else writes.
        let snapshot = unsafe { memmap2::MmapOptions::new().len(len).map(&file).unwrap() };

        // Two clones, each prefetching the whole recorded set.
        let mut recorded = PageSet::empty(len as u64);
        recorded.insert_range(0, len as u64);
        let mut clones = Vec::new();
        for _ in 0..2 {
            let base = guest_memory(len);
            let uffd = register_missing(base, len);
            let regions = [Region {
                base_host_virt_addr: base as u64,
                file_offset: 0,
                size: len,
            }];
            let segments: Vec<Segment> = plan(&recorded, &regions, PAGE, len as u64).collect();
            run_plan(&uffd, &Source::Copy(&snapshot), &segments, PAGE);
            clones.push((base, uffd));
        }

        let (a, _uffd_a) = &clones[0];
        let (b, _uffd_b) = &clones[1];
        assert_eq!(read_u8(*a), 0x10);
        assert_eq!(read_u8(*b), 0x10);

        // Clone A writes to a prefetched page.
        // SAFETY: writing inside clone A's own mapping.
        unsafe { std::ptr::write_volatile(*a as *mut u8, 0xEE) };

        assert_eq!(read_u8(*a), 0xEE, "clone A must see its own write");
        assert_eq!(
            read_u8(*b),
            0x10,
            "MEMORY LEAKED BETWEEN CLONES: clone B saw clone A's write to a prefetched page"
        );
        assert_eq!(
            snapshot[0], 0x10,
            "SNAPSHOT CORRUPTED: clone A's write reached the shared snapshot mapping"
        );
        drop(snapshot);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "SNAPSHOT CORRUPTED: the memory file changed after a clone wrote to a prefetched page"
        );

        for (base, _) in &clones {
            // SAFETY: unmapping our own mapping.
            unsafe { libc::munmap(*base as *mut std::ffi::c_void, len) };
        }
    }
}
