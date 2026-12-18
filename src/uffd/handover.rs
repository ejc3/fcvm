//! Handing a clone's free memory back to the kernel.
//!
//! A hole in the memory file is guest memory that was all zeros when the snapshot was taken,
//! nearly all of it the guest's free memory. The guest's first touch of it needs no byte of the
//! snapshot, yet through a userfaultfd it costs a sleep of the vCPU, a wakeup of the server and
//! an ioctl, for every 4 KiB. So the server takes the long holes out of the userfaultfd
//! (`UFFDIO_UNREGISTER`): a touch there is then an ordinary anonymous fault, which the kernel
//! answers with zeros by itself, and with a 2 MiB page where the VMM asked for them.
//!
//! What the balloon gives back needs nothing here. `madvise` over a range that was handed over
//! raises no REMOVE event for it, and the next touch of it reads zeros, which is what the server
//! answers for a page that was given back.
//!
//! The zero page (`UFFDIO_ZEROPAGE`) over whole holes is no substitute. It leaves read-only
//! entries, so the guest's first write is a copy-on-write that interrupts every CPU the VMM
//! runs on. 32 threads that wrote 8 GiB took 56.9 s that way and 51.2 s with no preparation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use anyhow::Context;
use tracing::{info, warn};
use userfaultfd::Uffd;

use super::holes::HoleMap;
use super::prefetch::{errno_of, Region};
use crate::utils::read_max_map_count;

/// The shortest hole handed over. Each hole splits a mapping of the VMM, so a hole of a few pages
/// would cost more than the faults it saves.
const MIN_HOLE_BYTES: usize = 64 << 10;

/// The shortest hole and the most holes a server hands over, the longest first. Each adds two
/// mappings to the VMM, so together they take at most half of what `vm.max_map_count` allows it.
pub(super) fn limits() -> (usize, usize) {
    /// What the kernel has when nobody set it.
    const DEFAULT: u64 = 65_530;
    let mappings = read_max_map_count().unwrap_or(DEFAULT);
    (MIN_HOLE_BYTES, (mappings / 4) as usize)
}

/// One hole: where it is in the memory file and in the VMM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Hole {
    pub file_offset: usize,
    pub address: usize,
    pub len: usize,
}

/// The holes a clone's server hands over, in file order.
#[derive(Debug, Default)]
pub(super) struct Holes(Vec<Hole>);

impl Holes {
    /// The holes of `map` of at least `min` bytes inside `regions`, at most `max` of them, the
    /// longest first. A hole that crosses from one region to the next is one in each.
    pub fn of(map: &HoleMap, regions: &[Region], min: usize, max: usize) -> Self {
        let mut holes = Vec::new();
        for region in regions {
            let Ok(start) = usize::try_from(region.file_offset) else {
                continue;
            };
            let Ok(base) = usize::try_from(region.base_host_virt_addr) else {
                continue;
            };
            map.for_each_run(start, region.size, |offset, len| {
                if len >= min {
                    holes.push(Hole {
                        file_offset: offset,
                        address: base + (offset - start),
                        len,
                    });
                }
            });
        }
        if holes.len() > max {
            holes.sort_unstable_by_key(|hole| std::cmp::Reverse(hole.len));
            holes.truncate(max);
        }
        holes.sort_unstable_by_key(|hole| hole.file_offset);
        Self(holes)
    }

    pub fn bytes(&self) -> usize {
        self.0.iter().map(|hole| hole.len).sum()
    }

    /// Whether the byte at `offset` of the memory file is in one of the holes, and how many
    /// bytes from there, up to `max_len`, get the same answer.
    pub fn run_at(&self, offset: usize, max_len: usize) -> (bool, usize) {
        let next = self
            .0
            .partition_point(|hole| hole.file_offset + hole.len <= offset);
        match self.0.get(next) {
            Some(hole) if hole.file_offset <= offset => {
                (true, max_len.min(hole.file_offset + hole.len - offset))
            }
            Some(hole) => (false, max_len.min(hole.file_offset - offset)),
            None => (false, max_len),
        }
    }
}

/// The hand-over of one clone's holes, on a thread of its own: each call takes the VMM's
/// address space for writing, and the clone's faults are answered meanwhile.
pub(super) struct HandOver {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HandOver {
    /// Start handing `holes` over. A populate call into one fails with ENOENT from now on.
    pub fn start(uffd: &Uffd, holes: Arc<Holes>, vm_id: &str) -> anyhow::Result<Self> {
        use std::os::fd::{AsFd, FromRawFd, IntoRawFd};
        let fd = uffd
            .as_fd()
            .try_clone_to_owned()
            .context("duplicating the clone's userfaultfd")?;
        // SAFETY: `fd` is a userfaultfd that nothing else owns.
        let uffd = unsafe { Uffd::from_raw_fd(fd.into_raw_fd()) };
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, vm_id) = (Arc::clone(&stop), vm_id.to_string());
        let thread = std::thread::Builder::new()
            .name("fcvm-hand-over".into())
            .spawn(move || hand_over(&uffd, &holes, &stopped, &vm_id))
            .context("starting the thread that hands free memory over")?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    /// Whether the last call has returned. Copies into the clone wait for it: each copy holds
    /// the VMM's address space for reading and each call takes it for writing, so 86,717 calls
    /// beside 64 replay threads took 6.2 s, and slowed replay down.
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

impl Drop for HandOver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn hand_over(uffd: &Uffd, holes: &Holes, stop: &AtomicBool, vm_id: &str) {
    failpoint::hit("uffd.pre_hand_over");
    let started = std::time::Instant::now();
    let (mut handed, mut bytes, mut refused) = (0u64, 0u64, 0u64);
    let mut last_errno = None;
    for hole in &holes.0 {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match unregister(uffd, hole.address, hole.len) {
            Ok(()) => {
                handed += 1;
                bytes += hole.len as u64;
            }
            // The clone has exited, or its mappings are as many as it may have. Either is the
            // same for every hole that is left.
            Err(Some(libc::ENOMEM)) => {
                info!(
                    target: "uffd",
                    vm_id,
                    holes = handed,
                    left = holes.0.len() - handed as usize,
                    "the kernel takes no more of the clone's free memory"
                );
                return;
            }
            Err(errno) => {
                refused += 1;
                last_errno = errno;
            }
        }
    }
    info!(
        target: "uffd",
        vm_id,
        holes = handed,
        mib = bytes >> 20,
        refused,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "handed the clone's free memory to the kernel"
    );
    if refused > 0 {
        // They stay registered, and their faults are answered here as before.
        warn!(target: "uffd", vm_id, refused, errno = ?last_errno, "holes stay in the userfaultfd");
    }
}

/// `UFFDIO_UNREGISTER`: the errno it failed with, if it did.
///
/// It wakes the threads that sleep on a page of the range, but not one whose fault is under way
/// during the call. That thread sleeps on a page that is not registered any more, with its
/// event queued. Whoever reads the event has to wake it: a populate call for the page fails with
/// ENOENT and wakes nobody.
pub(super) fn unregister(uffd: &Uffd, address: usize, len: usize) -> Result<(), Option<i32>> {
    uffd.unregister(address as *mut std::ffi::c_void, len)
        .map_err(|error| errno_of(&error))
}

#[cfg(test)]
mod tests {
    use super::*;

    impl HandOver {
        /// A hand-over that lasts until the sender is dropped.
        pub fn held() -> (Self, std::sync::mpsc::Sender<()>) {
            let (release, held) = std::sync::mpsc::channel::<()>();
            let thread = std::thread::spawn(move || {
                let _ = held.recv();
            });
            let hand_over = Self {
                stop: Arc::new(AtomicBool::new(false)),
                thread: Some(thread),
            };
            (hand_over, release)
        }

        /// Wait until every hole is handed over.
        pub fn join(mut self) {
            let thread = self.thread.take().expect("a thread");
            thread.join().expect("the thread that hands memory over");
        }
    }

    const P: usize = 4096;

    fn at(file_page: usize, address: usize, pages: usize) -> Hole {
        Hole {
            file_offset: file_page * P,
            address,
            len: pages * P,
        }
    }

    /// Two regions, the second at a lower address. Holes at pages 2..6, 7, 10..20 and 30..40;
    /// the regions meet at page 16.
    #[test]
    fn long_holes_are_found_in_each_region_and_the_longest_are_kept() {
        let mut map = HoleMap::new(40 * P);
        for (page, pages) in [(2, 4), (7, 1), (10, 10), (30, 10)] {
            map.insert(page * P, pages * P);
        }
        let region = |page: usize, pages: usize, base: usize| Region {
            base_host_virt_addr: base as u64,
            file_offset: (page * P) as u64,
            size: pages * P,
        };
        let (high, low) = (0x9000_0000, 0x1000_0000);
        let regions = [region(0, 16, high), region(16, 24, low)];
        let all = [
            at(2, high + 2 * P, 4),
            at(10, high + 10 * P, 6),
            at(16, low, 4),
            at(30, low + 14 * P, 10),
        ];
        let holes = Holes::of(&map, &regions, 2 * P, 100);
        assert_eq!(holes.0, all);
        assert_eq!(holes.bytes(), 24 * P);
        assert_eq!(
            Holes::of(&map, &regions, 2 * P, 2).0,
            [all[1], all[3]],
            "the two longest, in file order"
        );

        for (page, want) in [
            (0, (false, 2)),
            (2, (true, 4)),
            (5, (true, 1)),
            (6, (false, 4)),
            (10, (true, 6)),
            (16, (true, 4)),
            (39, (true, 1)),
            (40, (false, 100)),
        ] {
            let (handed, len) = holes.run_at(page * P, 100 * P);
            assert_eq!((handed, len / P), want, "page {page}");
        }
        assert_eq!(holes.run_at(3 * P, P), (true, P), "no longer than asked");
    }
}
