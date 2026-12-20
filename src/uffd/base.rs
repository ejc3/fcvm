//! Guest memory that is on this host before a VM asks for it, and that several VMs share.
//!
//! `snapshot hold` takes a snapshot's memory from a sender (`super::arriving` has the protocol)
//! into a memfd and keeps it, or reads it from the snapshot's memory image when that is on this host.
//! No VMM runs for it, so nothing of the snapshot runs either.
//! `snapshot run --memory-base` maps that memfd privately into a VM: a page the guest only reads
//! is the memfd's own, and a page it writes becomes the VM's. A snapshot that was made from the
//! held one brings only the pages in which its memory differs, its overlay. They are put into the
//! VM as pages of its own before the VMM reads any of its memory. After that the kernel answers
//! every fault by itself, and this server only waits for the VMM's end.

use std::ffi::CString;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{ensure, Context, Result};
use tokio::io::unix::AsyncFd;
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use userfaultfd::{Error, Event, EventBuffer, FeatureFlags, Uffd, UffdBuilder};
use uuid::Uuid;

use super::arriving::{Memory, Serving, LIMITS};
use super::handover;
use super::prefetch::errno_of;
use super::server::{
    handshake, kill_unpinned_peer, register_peer_pidfd, register_uffd, seal_read_only, write_map,
    GuestRegionUffdMapping, PeerVmm, HANDSHAKE_TIMEOUT, PRIVATE_SOCKET_NAME,
};
use crate::storage::memory_runs::{MemoryRuns, PAGE};
use crate::storage::overlay::Overlay;

/// How the name of held memory begins. The snapshot generation follows.
const HELD_NAME: &str = "fcvm-base-";

/// What the kernel calls the memory that `hold` keeps of the snapshot generation `of`. A process
/// that opens it by its path in /proc reads this name, and no rename changes it.
fn name_of(of: Uuid) -> String {
    format!("{HELD_NAME}{of}")
}

/// An empty memfd of `len` bytes that `hold` or `hold_image` fills, for the memory of the snapshot
/// generation `of`.
fn new_memfd(of: Uuid, len: u64) -> Result<(File, memmap2::MmapMut)> {
    let mapped = usize::try_from(len).context("an image larger than an address")?;
    let name = CString::new(name_of(of)).context("naming the memfd")?;
    // SAFETY: the name is a string that ends in a NUL.
    let fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    ensure!(
        fd >= 0,
        "making a memfd: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: a new descriptor that nothing else owns.
    let backing = unsafe { File::from_raw_fd(fd) };
    backing.set_len(len).context("sizing the memfd")?;
    // SAFETY: the memfd is new, and only the caller has it.
    let map = unsafe { memmap2::MmapOptions::new().len(mapped).map_mut(&backing) }
        .context("mapping the memfd")?;
    Ok((backing, map))
}

/// How much of an image is read between two looks at `cancel`.
const READ_BYTES: usize = 8 << 20;

/// Read the `len` bytes of the memory image `image`, which is on this host, into a file that nothing
/// can change. It is the memory of the snapshot generation `of`. Pages of zeros stay holes, as in
/// memory that arrived. Returns None when `cancel` came first.
pub fn hold_image(
    image: &File,
    len: u64,
    of: Uuid,
    cancel: &CancellationToken,
) -> Result<Option<File>> {
    let there = image.metadata().context("reading the image's size")?.len();
    ensure!(
        there == len,
        "the memory image has {there} bytes, and the snapshot has {len} of memory"
    );
    let started = Instant::now();
    let (backing, mut map) = new_memfd(of, len)?;
    let mut buffer = vec![0; READ_BYTES];
    let mut data = 0u64;
    let mut runs = Vec::new();
    super::for_each_data_run(image, len, |start, end| runs.push((start, end)))?;
    for (start, end) in runs {
        for at in (start..end).step_by(READ_BYTES) {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let bytes = &mut buffer[..READ_BYTES.min((end - at) as usize)];
            image
                .read_exact_at(bytes, at)
                .with_context(|| format!("reading the memory image at {at}"))?;
            // A page that is not touched here takes no memory.
            for (index, page) in bytes.chunks(PAGE as usize).enumerate() {
                if page.iter().any(|byte| *byte != 0) {
                    let to = at as usize + index * PAGE as usize;
                    map[to..to + page.len()].copy_from_slice(page);
                    data += page.len() as u64;
                }
            }
        }
    }
    // It may have come during the last read, or the image has no data to read.
    if cancel.is_cancelled() {
        return Ok(None);
    }
    // Sealing refuses while a writable mapping is left.
    drop(map);
    let held = seal_read_only(backing)?;
    info!(
        target: "uffd",
        data_mib = data >> 20,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "holding the memory of a snapshot that is on this host"
    );
    Ok(Some(held))
}

/// Take the memory that `runs` lists from the sender that connects to `from`, and return it as a
/// file that nothing can change. It is the memory of the snapshot generation `of`. `from` is recorded in `owners` for the next launch to remove if
/// this process is killed. Returns None when `cancel` came first.
pub async fn hold(
    runs: MemoryRuns,
    of: Uuid,
    from: &Path,
    owners: &Path,
    cancel: &CancellationToken,
) -> Result<Option<File>> {
    let (backing, map) = new_memfd(of, runs.image_len())?;
    let len = map.len();
    let uffd = UffdBuilder::new()
        .close_on_exec(true)
        .non_blocking(true)
        .user_mode_only(true)
        .require_features(FeatureFlags::MISSING_SHMEM)
        .create()
        .context("making a userfaultfd for the held memory")?;
    let base = map.as_ptr() as usize;
    uffd.register(base as *mut _, len)
        .context("registering the held memory")?;
    // The memfd is one region, and what the sender brings is put into it as into a guest.
    let region = GuestRegionUffdMapping {
        base_host_virt_addr: base as u64,
        size: len,
        offset: 0,
        page_size: PAGE as usize,
    };
    let started = Instant::now();
    let data_mib = runs.data_len() >> 20;
    let memory = Memory::new(uffd, vec![region], runs, LIMITS);
    let mut serving = Serving::start(memory, from, owners)?;
    let came = serving.watch_until_done(cancel.cancelled()).await;
    serving.stop().await;
    if !came.context("the memory to hold did not arrive")? {
        return Ok(None);
    }
    // Sealing refuses while a writable mapping is left.
    drop(map);
    let held = seal_read_only(backing)?;
    info!(
        target: "uffd",
        data_mib,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "holding the snapshot's memory"
    );
    Ok(Some(held))
}

/// Pages of the image to put into the VMM.
#[derive(Debug, Clone, Copy)]
enum Piece<'a> {
    Data(u64, &'a [u8]),
    Zeros(u64, u64),
}

/// Give `base` a page wherever the overlay has one. The VMM registers its memory for minor faults
/// alone, so its touch of a hole would not wait for `fill`: the kernel would answer with zeros.
fn cover_holes(base: &File, overlay: &Overlay) -> Result<()> {
    // SAFETY: the file is sealed against writes and against shrinking.
    let map = unsafe { memmap2::Mmap::map(base) }.context("mapping the held memory")?;
    for (offset, len) in [&overlay.runs, &overlay.zeros]
        .into_iter()
        .flat_map(|it| it.runs())
    {
        // SAFETY: a read of the mapping, whose file is as long as the lists say.
        let filled = unsafe {
            let at = map.as_ptr().add(*offset as usize);
            libc::madvise(at as *mut _, *len as usize, libc::MADV_POPULATE_READ)
        };
        if filled != 0 {
            return Err(std::io::Error::last_os_error())
                .context("filling the held memory's holes under the overlay");
        }
    }
    Ok(())
}

/// Where the byte at `offset` of the image is in the VMM, and how many follow it there.
fn place(regions: &[GuestRegionUffdMapping], offset: u64) -> Result<(u64, u64)> {
    regions
        .iter()
        .find_map(|region| {
            let at = offset.checked_sub(region.offset)?;
            let room = (region.size as u64)
                .checked_sub(at)
                .filter(|room| *room > 0)?;
            Some((region.base_host_virt_addr + at, room))
        })
        .context("a page of the overlay lies outside guest memory")
}

/// Put a piece into the VMM, as pages of its own that hide the held memory's.
fn put(uffd: &Uffd, regions: &[GuestRegionUffdMapping], piece: Piece<'_>) -> Result<()> {
    let (start, len) = match piece {
        Piece::Data(start, bytes) => (start, bytes.len() as u64),
        Piece::Zeros(start, len) => (start, len),
    };
    let mut done = 0;
    while done < len {
        let (address, room) = place(regions, start + done)?;
        let take = room.min(len - done) as usize;
        let at = address as *mut std::ffi::c_void;
        // SAFETY: the bytes are readable, and the range is guest memory that has no page yet:
        // the VMM's touches of it wait for this server.
        let put = unsafe {
            match piece {
                Piece::Data(_, bytes) => {
                    uffd.copy(bytes[done as usize..].as_ptr().cast(), at, take, true)
                }
                Piece::Zeros(..) => uffd.zeropage(at, take, true),
            }
        };
        done += match put {
            Ok(put) => put as u64,
            Err(Error::PartiallyCopied(put)) if put as isize > 0 => put as u64,
            Err(error) => return Err(error).with_context(|| format!("a page at {at:p}")),
        };
    }
    Ok(())
}

/// Why `base` did not open. `snapshot hold` prints `/proc/<its pid>/fd/<n>`, which is gone once
/// that process has ended.
fn open_failure(base: &Path, error: std::io::Error) -> anyhow::Error {
    let held_by = base.strip_prefix("/proc").ok().and_then(|rest| {
        let mut parts = rest.iter();
        let pid = parts.next()?.to_str()?.parse::<u32>().ok()?;
        (parts.next()? == "fd" && parts.next().is_some() && parts.next().is_none()).then_some(pid)
    });
    match held_by {
        Some(pid)
            if error.kind() == std::io::ErrorKind::NotFound
                && !Path::new(&format!("/proc/{pid}")).exists() =>
        {
            anyhow::anyhow!(
                "{}: process {pid} has ended, so the `snapshot hold` that printed this path no \
                 longer holds the memory; start `snapshot hold` again and use the path it prints",
                base.display()
            )
        }
        _ => anyhow::Error::new(error).context(format!("opening {}", base.display())),
    }
}

/// The memory server of one restore on held memory.
pub struct MemoryBase {
    vmm: UnixListener,
    data_dir: PathBuf,
    base: File,
    len: u64,
    overlay: Option<Arc<Overlay>>,
}

impl MemoryBase {
    /// Bind the VMM's socket in `data_dir`, for a snapshot with `len` bytes of memory. `base` is
    /// a file that `hold` made of the snapshot generation `of`: this snapshot's, or with an
    /// `overlay` that of the snapshot it was made from.
    pub fn bind(
        data_dir: &Path,
        base: &Path,
        of: Uuid,
        len: u64,
        overlay: Option<Overlay>,
    ) -> Result<Self> {
        let file = File::open(base).map_err(|error| open_failure(base, error))?;
        let about = file.metadata().context("reading the held memory's size")?;
        ensure!(
            about.len() == len,
            "the snapshot has {len} bytes of memory and {} has {}, so it is not memory that \
             `snapshot hold` holds for this snapshot",
            base.display(),
            about.len()
        );
        if let Some(overlay) = &overlay {
            ensure!(
                overlay.image_len() == len,
                "the snapshot has {len} bytes of memory and its overlay is of an image of {} \
                 bytes",
                overlay.image_len()
            );
        }
        let sealed = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK;
        // SAFETY: a call that only reads the seals of an open descriptor.
        let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        ensure!(
            seals >= 0 && seals & sealed == sealed,
            "{} (inode {}) can still be changed, so it is not memory that `snapshot hold` holds",
            base.display(),
            about.ino()
        );
        let name = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .context("reading the held memory's name")?;
        ensure!(
            name.to_string_lossy().contains(&name_of(of)),
            "{} is {}, the memory of another snapshot or of an earlier one with this name",
            base.display(),
            name.display()
        );
        // Before a VMM can connect, so before it can read any of its memory.
        if let Some(overlay) = &overlay {
            cover_holes(&file, overlay)?;
        }
        let path = data_dir.join(PRIVATE_SOCKET_NAME);
        let vmm = UnixListener::bind(&path)
            .with_context(|| format!("listening on {}", path.display()))?;
        Ok(Self {
            vmm,
            data_dir: data_dir.to_path_buf(),
            base: file,
            len,
            overlay: overlay.map(Arc::new),
        })
    }

    pub fn socket_path(&self) -> PathBuf {
        self.data_dir.join(PRIVATE_SOCKET_NAME)
    }

    /// Give the VMM that connects its memory, and wait for its end. A VMM that cannot get it is
    /// killed, and the error says why. `cancel` ends the wait for a VMM.
    pub async fn run(self, cancel: CancellationToken) -> Result<()> {
        let accepted = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(()),
            accepted = self.vmm.accept() => accepted,
        };
        let (stream, _) = accepted.context("accepting the VMM")?;
        let peer = match PeerVmm::from_stream(&stream) {
            Ok(peer) => peer,
            Err(error) => {
                kill_unpinned_peer(&stream, "base");
                return Err(error);
            }
        };
        let served = match register_peer_pidfd(&peer.pidfd).context("watching the VMM") {
            Ok(pidfd) => {
                let gone = async {
                    let _ = pidfd.readable().await;
                };
                self.serve(stream, &peer, gone).await
            }
            Err(error) => Err(error),
        };
        served.map_err(|error| {
            let error = error.context("the VM did not get its memory");
            let reason = format!("{error:#}");
            if !cancel.is_cancelled() {
                if let Err(error) = super::failure::write_failure(&self.data_dir, &reason) {
                    warn!(target: "uffd", error = %format!("{error:#}"), "could not record why the VM is killed");
                }
            }
            peer.kill_now(&reason);
            error
        })
    }

    async fn serve(
        &self,
        stream: tokio::net::UnixStream,
        peer: &PeerVmm,
        gone: impl std::future::Future<Output = ()>,
    ) -> Result<()> {
        let started = Instant::now();
        let handshake = handshake(stream, Some(&self.base), self.len as usize);
        let (uffd, regions) = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
            .await
            .context("the VMM did not hand over its memory in time")??;
        let size: u64 = regions.iter().map(|region| region.size as u64).sum();
        ensure!(
            size == self.len && regions.iter().all(|region| region.page_size as u64 == PAGE),
            "the VMM has {size} bytes of memory in {} regions, and the image has {} in pages of \
             {PAGE}",
            regions.len(),
            self.len
        );
        write_map(&self.data_dir, peer, &regions);
        // `snapshot run` has one thread for all of its tasks.
        let overlay = self.overlay.clone();
        let base = self.base.try_clone().context("the held memory")?;
        let filled = tokio::task::spawn_blocking(move || {
            fill(overlay.as_deref(), &base, &uffd, &regions).map(|()| uffd)
        });
        let uffd = filled.await.context("putting the memory in")??;
        info!(
            target: "uffd",
            overlay_mib = self.overlay.as_ref().map_or(0, |it| it.runs.data_len() >> 20),
            overlay_runs = self.overlay.as_ref().map_or(0, |it| it.runs.runs().len()),
            overlay_zero_mib = self.overlay.as_ref().map_or(0, |it| it.zeros.data_len() >> 20),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "the VM has its memory"
        );
        let uffd = register_uffd(uffd).context("watching the VM's faults")?;
        tokio::select! {
            () = gone => Ok(()),
            error = wake_late_faults(&uffd) => Err(error),
        }
    }
}

/// Put the overlay's pages in, unpacked against `base`, and leave the rest to the kernel.
fn fill(
    overlay: Option<&Overlay>,
    base: &File,
    uffd: &Uffd,
    regions: &[GuestRegionUffdMapping],
) -> Result<()> {
    if let Some(overlay) = overlay {
        overlay
            .unpack(base, |at, bytes| put(uffd, regions, Piece::Data(at, bytes)))
            .context("putting the overlay's pages in")?;
        for (at, len) in overlay.zeros.runs() {
            put(uffd, regions, Piece::Zeros(*at, *len))
                .context("putting the overlay's zeros in")?;
        }
    }
    for region in regions {
        handover::unregister(uffd, region.base_host_virt_addr as usize, region.size).map_err(
            |errno| anyhow::anyhow!("the kernel does not take a region over: errno {errno:?}"),
        )?;
        // The call wakes the sleepers of a region that is registered for missing faults only.
        uffd.wake(region.base_host_virt_addr as *mut _, region.size)
            .context("waking the threads that wait for a region")?;
    }
    Ok(())
}

/// Wake each thread whose fault was under way when its region was given to the kernel: `fill`
/// wakes only those that slept already (`handover::unregister`). Returns only when it fails.
async fn wake_late_faults(uffd: &AsyncFd<Uffd>) -> anyhow::Error {
    let mut buffer = EventBuffer::new(64);
    loop {
        let mut ready = match uffd.readable().await {
            Ok(ready) => ready,
            Err(error) => return anyhow::Error::from(error).context("watching the VM's faults"),
        };
        ready.clear_ready();
        let events = match uffd.get_ref().read_events(&mut buffer) {
            Ok(events) => events,
            Err(error) => return anyhow::Error::from(error).context("reading the VM's faults"),
        };
        for event in events {
            let woken = match event {
                Ok(Event::Pagefault { addr, .. }) => {
                    let page = addr as u64 & !(PAGE - 1);
                    uffd.get_ref().wake(page as *mut _, PAGE as usize)
                }
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            };
            match woken {
                Err(error) if errno_of(&error) != Some(libc::ESRCH) => {
                    return anyhow::Error::from(error).context("waking a thread of the VM");
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::memory_runs::{list_of, overlay_list_of};
    use crate::storage::overlay::{write, MEMORY_NAME};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    const P: usize = PAGE as usize;
    const PAGES: usize = 16;
    const LEN: u64 = (PAGES * P) as u64;
    /// The snapshot generation whose memory the tests hold.
    const OF: Uuid = Uuid::from_u128(7);

    fn page(byte: u8) -> [u8; P] {
        [byte; P]
    }

    fn runs(list: &[(usize, usize)]) -> Vec<(u64, u64)> {
        let bytes = |pages: usize| (pages * P) as u64;
        list.iter().map(|(at, n)| (bytes(*at), bytes(*n))).collect()
    }

    /// An image on this host is held as the same bytes. Its pages of zeros take no memory, whether
    /// the image stores them or not, and an image of another length is refused.
    #[tokio::test]
    async fn an_image_on_this_host_is_held_without_its_zeros() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.bin");
        let image = File::create_new(&path).unwrap();
        image.set_len(LEN).unwrap();
        for (at, byte) in [(1, 0xAB), (2, 0), (3, 0xCD), (PAGES - 1, 0xEF)] {
            image.write_all_at(&page(byte), (at * P) as u64).unwrap();
        }
        let image = File::open(&path).unwrap();
        let go_on = CancellationToken::new();
        let held = hold_image(&image, LEN, OF, &go_on).unwrap().unwrap();
        let mut bytes = vec![1; LEN as usize];
        held.read_exact_at(&mut bytes, 0).unwrap();
        assert!(bytes == std::fs::read(&path).unwrap());
        let mut data = Vec::new();
        crate::uffd::for_each_data_run(&held, LEN, |start, end| data.push((start, end))).unwrap();
        let ends = |at: usize| ((at * P) as u64, ((at + 1) * P) as u64);
        assert_eq!(data, [ends(1), ends(3), ends(PAGES - 1)]);

        let path = PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd()));
        MemoryBase::bind(dir.path(), &path, OF, LEN, None).unwrap();

        let error = hold_image(&image, LEN + PAGE, OF, &go_on).unwrap_err();
        assert!(
            error.to_string().contains("the memory image has"),
            "{error}"
        );
        go_on.cancel();
        assert!(hold_image(&image, LEN, OF, &go_on).unwrap().is_none());
        let of_holes = File::create_new(dir.path().join("holes.bin")).unwrap();
        of_holes.set_len(LEN).unwrap();
        assert!(hold_image(&of_holes, LEN, OF, &go_on).unwrap().is_none());
    }

    /// A file of another length is refused by saying it is not held memory, and with no
    /// overlay the message says nothing of one (#2774: it printed "its overlay is of None").
    #[test]
    fn a_file_of_another_length_is_not_held_memory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hostname");
        std::fs::write(&file, b"example-name\n").unwrap();
        let error = MemoryBase::bind(dir.path(), &file, OF, LEN, None)
            .err()
            .map(|error| format!("{error:#}"))
            .unwrap();
        assert_eq!(
            error,
            format!(
                "the snapshot has {LEN} bytes of memory and {} has 13, so it is not memory \
                 that `snapshot hold` holds for this snapshot",
                file.display()
            )
        );
    }

    /// The path a `snapshot hold` printed, once that process has ended, is refused by saying so
    /// (#2774: it was a bare ENOENT on the /proc path).
    #[test]
    fn the_path_of_a_hold_that_ended_says_the_hold_ended() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        let gone = PathBuf::from(format!("/proc/{pid}/fd/3"));
        let error = MemoryBase::bind(dir.path(), &gone, OF, LEN, None)
            .err()
            .map(|error| format!("{error:#}"))
            .unwrap();
        assert!(
            error.contains(&format!("process {pid} has ended"))
                && error.contains("start `snapshot hold` again"),
            "{error}"
        );
        // Any other path that is not there keeps the system's reason.
        let missing = dir.path().join("missing");
        let error = MemoryBase::bind(dir.path(), &missing, OF, LEN, None)
            .err()
            .map(|error| format!("{error:#}"))
            .unwrap();
        assert!(error.starts_with("opening "), "{error}");
    }

    /// Held memory with pages 1 to 3 and 6 to 11 of data, each filled with its number plus 1.
    async fn held(dir: &Path) -> File {
        let list = dir.join("image.runs");
        let data = runs(&[(1, 3), (6, 6)]);
        std::fs::write(&list, list_of(LEN, &data)).unwrap();
        let from = dir.join("sender.sock");
        let sender = {
            let from = from.clone();
            std::thread::spawn(move || {
                let connect = || loop {
                    match UnixStream::connect(&from) {
                        Ok(stream) => return stream,
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(1)),
                    }
                };
                let mut control = connect();
                control.write_all(b"C{\"hello\":1}\n").unwrap();
                let mut stream = connect();
                stream.write_all(b"D").unwrap();
                for (at, len) in data {
                    let mut frame = 1u32.to_le_bytes().to_vec();
                    frame.extend((len as u32).to_le_bytes());
                    frame.extend(at.to_le_bytes());
                    frame.extend(len.to_le_bytes());
                    for number in at / PAGE..(at + len) / PAGE {
                        frame.extend(page(number as u8 + 1));
                    }
                    stream.write_all(&frame).unwrap();
                }
                let mut line = String::new();
                BufReader::new(control).read_line(&mut line).unwrap();
                assert_eq!(line, "{\"done\":true}\n");
            })
        };
        let runs = MemoryRuns::read(&list).unwrap();
        let file = hold(runs, OF, &from, dir, &CancellationToken::new()).await;
        sender.join().unwrap();
        file.unwrap().expect("the memory is held")
    }

    /// Memory of this process that maps `base` as a VMM does, registered as one registers it.
    fn mapped(base: &File) -> (usize, Uffd, [GuestRegionUffdMapping; 2]) {
        // SAFETY: a new private mapping, which stays for the life of the process.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGES * P,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                base.as_raw_fd(),
                0,
            )
        };
        assert_ne!(at, libc::MAP_FAILED);
        let uffd = UffdBuilder::new()
            .close_on_exec(true)
            .non_blocking(true)
            // As Firecracker's: a copy made ahead faults in the kernel, and that fault waits too.
            .user_mode_only(false)
            .create()
            .unwrap();
        // As Firecracker does for this backend: a touch of a hole in the file does not wait.
        let mode = userfaultfd::RegisterMode::MINOR;
        uffd.register_with_mode(at, PAGES * P, mode).unwrap();
        let half = |second: u64| GuestRegionUffdMapping {
            base_host_virt_addr: at as u64 + second * LEN / 2,
            size: PAGES * P / 2,
            offset: second * LEN / 2,
            page_size: P,
        };
        (at as usize, uffd, [half(0), half(1)])
    }

    /// The overlay of an image that has these pages of `base` changed: each to its number plus
    /// 101, or to zeros.
    fn overlay(
        dir: &Path,
        base: &File,
        data: &[(usize, usize)],
        zeros: &[(usize, usize)],
    ) -> Overlay {
        let mut image = vec![0; LEN as usize];
        base.read_exact_at(&mut image, 0).unwrap();
        for (list, is_zero) in [(data, false), (zeros, true)] {
            for number in list.iter().flat_map(|(at, n)| *at..at + n) {
                let byte = if is_zero { 0 } else { number as u8 + 101 };
                image[number * P..][..P].copy_from_slice(&page(byte));
            }
        }
        let changed = tempfile::tempfile().unwrap();
        changed.write_all_at(&image, 0).unwrap();
        let all = [(0, LEN)];
        write(base, &changed, LEN, &all, &[1; 32], dir, MEMORY_NAME).unwrap();
        let overlay = Overlay::open(dir, MEMORY_NAME).unwrap();
        assert_eq!(overlay.runs.runs(), runs(data));
        assert_eq!(overlay.zeros.runs(), runs(zeros));
        overlay
    }

    /// What a VM with the overlay reads, a second VM on the same memory, and the held memory
    /// after the first has written all of its own. A third VM has its copies made ahead of pages
    /// that the overlay brings, as a list of pages asks for.
    #[tokio::test]
    async fn an_overlay_hides_the_held_pages_in_its_own_vm_only() {
        let dir = tempfile::tempdir().unwrap();
        let base = held(dir.path()).await;
        // It crosses the regions, covers a hole of the image and turns data into zeros.
        let overlay = overlay(
            dir.path(),
            &base,
            &[(2, 1), (4, 1), (7, 2)],
            &[(3, 1), (10, 1)],
        );
        let start = |overlay: Option<Overlay>, touched: &[usize], copied: bool| {
            let dir = tempfile::tempdir().unwrap();
            let name = PathBuf::from(format!("/proc/self/fd/{}", base.as_raw_fd()));
            let server = MemoryBase::bind(dir.path(), &name, OF, LEN, overlay).unwrap();
            let (at, uffd, regions) = mapped(&server.base);
            // Threads of the VMM that touch a page too early wait for the right one.
            let early: Vec<_> = touched
                .iter()
                .map(|number| {
                    let page = at + number * P;
                    // SAFETY: a page of the mapping. The call changes none of its bytes.
                    std::thread::spawn(move || unsafe {
                        if copied {
                            let copy = libc::MADV_POPULATE_WRITE;
                            assert_eq!(libc::madvise(page as *mut _, P, copy), 0);
                        }
                        std::ptr::read_volatile(page as *const u8)
                    })
                })
                .collect();
            std::thread::sleep(std::time::Duration::from_millis(50));
            let there: Vec<_> = early.iter().map(|it| it.is_finished()).collect();
            fill(server.overlay.as_deref(), &server.base, &uffd, &regions).unwrap();
            let early: Vec<_> = early.into_iter().map(|it| it.join().unwrap()).collect();
            assert!(
                !there.contains(&true),
                "pages {touched:?} were there before the server put them in: {there:?}, {early:?}"
            );
            (at, uffd, early)
        };
        let read = |at: usize| -> Vec<u8> {
            // SAFETY: the mapping, which the kernel serves by now.
            let bytes = unsafe { std::slice::from_raw_parts(at as *const u8, PAGES * P) };
            bytes
                .chunks(P)
                .map(|page| {
                    assert!(page.iter().all(|byte| *byte == page[0]));
                    page[0]
                })
                .collect()
        };
        let whole = [0, 2, 3, 4, 0, 0, 7, 8, 9, 10, 11, 12, 0, 0, 0, 0];
        let changed = [0, 2, 103, 0, 105, 0, 7, 108, 109, 10, 0, 12, 0, 0, 0, 0];
        let (first, _keep, early) = start(Some(overlay), &[4, 7], false);
        assert_eq!((read(first), early), (changed.to_vec(), vec![105, 108]));
        // SAFETY: the first VM's own mapping.
        unsafe { std::ptr::write_bytes(first as *mut u8, 0xee, PAGES * P) };
        let (second, _keep, early) = start(None, &[7], false);
        assert_eq!((read(second), early), (whole.to_vec(), vec![8]));
        let overlay = Overlay::open(dir.path(), MEMORY_NAME).unwrap();
        let (third, _keep, early) = start(Some(overlay), &[2, 3, 4, 7, 8, 10], true);
        let brought = vec![103, 0, 105, 108, 109, 0];
        assert_eq!((read(third), early), (changed.to_vec(), brought));
        assert_eq!(read(first), [0xee; PAGES]);
    }

    #[test]
    fn an_overlay_that_does_not_fit_together_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let says = |result: Result<Overlay>| format!("{:#}", result.unwrap_err());
        let base = tempfile::tempfile().unwrap();
        base.write_all_at(&page(1).repeat(PAGES), 0).unwrap();
        overlay(dir.path(), &base, &[(2, 1)], &[(3, 1)]);
        let list = |of: &str, list: &[(usize, usize)]| {
            let path = dir.path().join(format!("memory.{of}"));
            std::fs::write(path, overlay_list_of(LEN, &runs(list))).unwrap();
        };
        list("zero", &[(2, 1)]);
        let twice = says(Overlay::open(dir.path(), MEMORY_NAME));
        assert!(
            twice.contains("has the page at 8192 of memory twice"),
            "{twice}"
        );
        list("zero", &[]);
        list("runs", &[(2, 2)]);
        let other = says(Overlay::open(dir.path(), MEMORY_NAME));
        assert!(other.contains("does not fit its list of runs"), "{other}");
        // The list of a whole image is not one of an overlay.
        std::fs::write(dir.path().join("memory.runs"), list_of(LEN, &[])).unwrap();
        let image = says(Overlay::open(dir.path(), MEMORY_NAME));
        assert!(image.contains("another header"), "{image}");
    }

    /// A snapshot that took the held one's name has a VM state that does not go with its memory.
    #[tokio::test]
    async fn the_memory_of_another_generation_is_refused_with_an_overlay_too() {
        let dir = tempfile::tempdir().unwrap();
        let base = held(dir.path()).await;
        let name = PathBuf::from(format!("/proc/self/fd/{}", base.as_raw_fd()));
        let later = Uuid::from_u128(8);
        let of_page_2 = |dir: &Path| overlay(dir, &base, &[(2, 1)], &[]);
        let one = tempfile::tempdir().unwrap();
        for overlay in [None, Some(of_page_2(one.path()))] {
            let refused = MemoryBase::bind(dir.path(), &name, later, LEN, overlay)
                .err()
                .expect("memory of another generation");
            assert!(
                format!("{refused:#}").contains("the memory of another snapshot"),
                "{refused:#}"
            );
        }
        let overlay = of_page_2(dir.path());
        MemoryBase::bind(dir.path(), &name, OF, LEN, Some(overlay)).unwrap();
    }

    #[tokio::test]
    async fn memory_that_can_still_change_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        std::fs::write(&plain, vec![0; PAGES * P]).unwrap();
        // A VM on memory that shrinks is killed by SIGBUS.
        let options = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
        // SAFETY: the name is a string that ends in a NUL.
        let fd = unsafe { libc::memfd_create(c"shrinks".as_ptr(), options) };
        assert!(fd >= 0);
        // SAFETY: a new descriptor that nothing else owns.
        let shrinks = unsafe { File::from_raw_fd(fd) };
        shrinks.set_len(LEN).unwrap();
        // SAFETY: a call on an open descriptor.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_WRITE) },
            0
        );
        for file in [plain, format!("/proc/self/fd/{fd}").into()] {
            let refused = MemoryBase::bind(dir.path(), &file, OF, LEN, None)
                .err()
                .unwrap();
            assert!(
                format!("{refused:#}").contains("can still be changed"),
                "{refused:#}"
            );
        }
    }
}
