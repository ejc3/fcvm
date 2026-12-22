//! Guest memory that is on this host before a VM asks for it, and that several VMs share.
//!
//! `snapshot hold` takes a snapshot's memory from a sender (`super::arriving` has the protocol)
//! into a memfd and keeps it, or reads it from the snapshot's memory image when that is on this host.
//! No VMM runs for it, so nothing of the snapshot runs either.
//! `snapshot run --memory-base` maps that memfd privately into a VM: a page the guest only reads
//! is the memfd's own, and a page it writes becomes the VM's. A snapshot that was made from the
//! held one brings only the pages in which its memory differs, its overlay. They are put into the
//! VM as pages of its own before the VMM touches any of its memory: it waits for its list of pages
//! first (`MemoryBase::give_list`). The kernel answers every fault on a page that the memfd has.
//!
//! The memfd has no page where the snapshot has zeros. The kernel would add one for the VM's first
//! touch, for as long as the memory is held, and copy it for a write. So this server answers those
//! faults, with a page of zeros of the VM's own. It does not answer with the shared zero page: a
//! write replaces that, which interrupts every CPU that the VM runs on. The pages of zeros that the
//! snapshot's list names (`crate::storage::prefault_list`) are there before the VM asks.
//!
//! So a VM adds no page to the memfd, but for two cases. A VMM that takes no list does not wait, and
//! can touch memory before `fill`. And when this process is killed while a fault waits, the host's KVM
//! finishes that one for the dying VM, and the kernel answers it.

use std::ffi::CString;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{ensure, Context, Result};
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use userfaultfd::{Error, Event, EventBuffer, FeatureFlags, RegisterMode, Uffd, UffdBuilder};
use uuid::Uuid;

use super::arriving::{Memory, Serving, LIMITS};
use super::prefetch::errno_of;
use super::server::{
    handshake, kill_unpinned_peer, register_peer_pidfd, seal_read_only, write_map,
    GuestRegionUffdMapping, PeerVmm, HANDSHAKE_TIMEOUT, PRIVATE_SOCKET_NAME,
};
use crate::storage::memory_runs::{list_of, MemoryRuns, PAGE};
use crate::storage::overlay::{on_threads, Overlay};
use crate::storage::prefault_list::{self, MOST_WRITTEN};

/// Stretches of an image, each with where it begins and how many bytes it has.
type Stretches = Vec<(u64, u64)>;

/// The pipe in a VM's runtime directory through which its VMM gets the list of pages.
const LIST_PIPE: &str = "prefault.pipe";

/// How the name of held memory begins. The snapshot generation follows, and after a dot the descriptor
/// of its `HELD_DATA` in the process that holds both.
const HELD_NAME: &str = "fcvm-base-";

/// How the name of a list begins that says where held memory has data, in the format of `memory.runs`.
/// The snapshot generation follows.
const HELD_DATA: &str = "fcvm-base-data-";

/// Memory that is held, for as long as this lives.
#[derive(Debug)]
pub struct Held {
    memory: File,
    /// `data_of` opens it. To ask the kernel takes a second for each VM of a large snapshot.
    _data: File,
}

impl std::ops::Deref for Held {
    type Target = File;

    fn deref(&self) -> &File {
        &self.memory
    }
}

/// What the kernel calls the memory that `hold` keeps of the snapshot generation `of`. A process
/// that opens it by its path in /proc reads this name, and no rename changes it.
fn name_of(of: Uuid) -> String {
    format!("{HELD_NAME}{of}")
}

/// An empty memfd that can be sealed.
fn new_memfd(name: String) -> Result<File> {
    let name = CString::new(name).context("naming the memfd")?;
    // SAFETY: the name is a string that ends in a NUL.
    let fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    ensure!(
        fd >= 0,
        "making a memfd: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Memory of `len` bytes that `hold` or `hold_image` fills, of the snapshot generation `of`, and the
/// empty list of its data.
fn new_memory(of: Uuid, len: u64) -> Result<(File, memmap2::MmapMut, File)> {
    let mapped = usize::try_from(len).context("an image larger than an address")?;
    let data = new_memfd(format!("{HELD_DATA}{of}"))?;
    let backing = new_memfd(format!("{}.{}", name_of(of), data.as_raw_fd()))?;
    backing.set_len(len).context("sizing the memfd")?;
    // SAFETY: the memfd is new, and only the caller has it.
    let map = unsafe { memmap2::MmapOptions::new().len(mapped).map_mut(&backing) }
        .context("mapping the memfd")?;
    Ok((backing, map, data))
}

/// Let nothing change `memory` any more. It has pages for `runs`, and `data` gets them as its list.
fn seal(memory: File, mut data: File, len: u64, runs: &[(u64, u64)]) -> Result<Held> {
    data.write_all(&list_of(len, runs))
        .context("writing where the held memory has data")?;
    // SAFETY: a call on an open descriptor.
    let sealed = unsafe { libc::fcntl(data.as_raw_fd(), libc::F_ADD_SEALS, SEALED) };
    ensure!(
        sealed == 0,
        "sealing the list of the held memory's data: {}",
        std::io::Error::last_os_error()
    );
    Ok(Held {
        memory: seal_read_only(memory)?,
        _data: data,
    })
}

/// The seals of held memory and of its list.
const SEALED: i32 = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK;

/// Where the held memory `base` of the snapshot generation `of`, which `bind` accepts, has data. All
/// other pages of it are zeros. The list comes from the process that filled the memory, and is sealed
/// as the memory is. If that process ended meanwhile, the path can be another one's: its list is taken
/// only for the same generation, which has the same data.
fn data_of(base: &Path, of: Uuid) -> Result<MemoryRuns> {
    let name = std::fs::read_link(base).context("reading the held memory's name")?;
    let name = name.to_string_lossy();
    let of_data = name
        .rsplit_once('.')
        .and_then(|(_, rest)| rest.split(' ').next()?.parse::<u32>().ok())
        .with_context(|| format!("{name} does not say where its list of data is"))?;
    let path = base.with_file_name(of_data.to_string());
    let file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
    let name = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    // SAFETY: a call that only reads the seals of an open descriptor.
    let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
    ensure!(
        name.to_string_lossy().contains(&format!("{HELD_DATA}{of}"))
            && seals >= 0
            && seals & SEALED == SEALED,
        "{} is {}, not the sealed list of this snapshot's data",
        path.display(),
        name.display()
    );
    MemoryRuns::read(Path::new(&format!("/proc/self/fd/{}", file.as_raw_fd())))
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
) -> Result<Option<Held>> {
    let there = image.metadata().context("reading the image's size")?.len();
    ensure!(
        there == len,
        "the memory image has {there} bytes, and the snapshot has {len} of memory"
    );
    let started = Instant::now();
    let (backing, mut map, list) = new_memory(of, len)?;
    let mut buffer = vec![0; READ_BYTES];
    let mut data: Stretches = Vec::new();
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
                    match data.last_mut() {
                        Some((start, len)) if *start + *len == to as u64 => *len += PAGE,
                        _ => data.push((to as u64, PAGE)),
                    }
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
    let held = seal(backing, list, len, &data)?;
    info!(
        target: "uffd",
        data_mib = data.iter().map(|(_, len)| len).sum::<u64>() >> 20,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "holding the memory of a snapshot that is on this host"
    );
    Ok(Some(held))
}

/// Take the memory that `runs` lists from the sender that connects to `from`, and return it as a
/// file that nothing can change. It is the memory of the snapshot generation `of`. `from` is recorded
/// in `owners` for the next launch to remove if this process is killed. Returns None when `cancel` came
/// first.
pub async fn hold(
    runs: MemoryRuns,
    of: Uuid,
    from: &Path,
    owners: &Path,
    cancel: &CancellationToken,
) -> Result<Option<Held>> {
    let (backing, map, list) = new_memory(of, runs.image_len())?;
    let data = runs.clone();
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
    let held = seal(backing, list, data.image_len(), data.runs())?;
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
    /// The list of the pages that an earlier VM used.
    list: Option<PathBuf>,
    /// The path of the held memory, and its snapshot's generation.
    held: (PathBuf, Uuid),
    /// Finds the pages of zeros on it, as `listed_zeros` does.
    zeros: Mutex<Option<JoinHandle<Result<Stretches>>>>,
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
        let host_page = super::warmup::host_page_size();
        ensure!(
            host_page == PAGE,
            "this host has pages of {host_page} bytes, and held memory is for pages of {PAGE}"
        );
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
        // SAFETY: a call that only reads the seals of an open descriptor.
        let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        ensure!(
            seals >= 0 && seals & SEALED == SEALED,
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
        let pipe = data_dir.join(LIST_PIPE);
        nix::unistd::mkfifo(
            &pipe,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .with_context(|| format!("making {}", pipe.display()))?;
        let path = data_dir.join(PRIVATE_SOCKET_NAME);
        let vmm = UnixListener::bind(&path)
            .with_context(|| format!("listening on {}", path.display()))?;
        Ok(Self {
            vmm,
            data_dir: data_dir.to_path_buf(),
            base: file,
            len,
            overlay: overlay.map(Arc::new),
            list: None,
            held: (base.to_path_buf(), of),
            zeros: Mutex::new(None),
        })
    }

    /// The list of the pages that an earlier VM used. Those of zeros are looked up from now on, for the
    /// VMM not to come to them first.
    pub fn with_list(mut self, list: PathBuf) -> Result<Self> {
        self.list = Some(list.clone());
        let (base, of) = self.held.clone();
        let finding = std::thread::Builder::new()
            .name("fcvm-list".into())
            .spawn(move || listed_zeros(&list, &data_of(&base, of)?))
            .context("starting the thread that reads the list")?;
        *self.zeros.lock().expect("nothing panics with it") = Some(finding);
        Ok(self)
    }

    /// Whether the VMM gets the list of an earlier VM, and not an empty one.
    pub fn has_list(&self) -> bool {
        self.list.is_some()
    }

    /// Whether the VMM has to wait until its memory has the pages of an overlay.
    pub fn has_overlay(&self) -> bool {
        self.overlay.is_some()
    }

    pub fn socket_path(&self) -> PathBuf {
        self.data_dir.join(PRIVATE_SOCKET_NAME)
    }

    /// Where the VMM gets its list. It reads that to its end after it has given its userfaultfd away
    /// and before it touches its memory, so it waits here until `give_list`.
    pub fn list_pipe(&self) -> PathBuf {
        self.data_dir.join(LIST_PIPE)
    }

    /// Let the VMM go on with its load, with the list or with one that names no page. The thread waits
    /// for the VMM to open the pipe, which one that takes no list never does (`end_giving`).
    fn give_list(&self) -> Result<Giving> {
        let (list, pipe) = (self.list.clone(), self.list_pipe());
        let (stopped, stop) =
            nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).context("making a pipe")?;
        let give = move || {
            let bytes = list.map(std::fs::read).transpose().unwrap_or_else(|error| {
                warn!(target: "uffd", %error, "the VM runs without its list of pages");
                None
            });
            let pipe = File::options().write(true).open(pipe)?;
            write_unless_stopped(&pipe, &bytes.unwrap_or_else(prefault_list::empty), &stopped)
        };
        let thread = std::thread::Builder::new()
            .name("fcvm-give".into())
            .spawn(give)
            .context("starting the thread that gives the VMM its list")?;
        Ok(Giving { thread, stop })
    }

    /// End the thread of `give_list` once the VMM is gone, or will be killed. Closing `stop` ends its
    /// wait for room in the pipe, which a VMM that still has the pipe open and reads no more never
    /// makes. A thread that still waits for a reader goes on once there is one, and so this one is
    /// held until the thread has ended: a reader that came and went before the thread opened the
    /// pipe would leave it waiting (#2848).
    async fn end_giving(&self, giving: Giving) {
        let Giving { thread, stop } = giving;
        let taken = thread.is_finished();
        drop(stop);
        let reader = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(self.list_pipe());
        let reader = match reader {
            Ok(reader) => reader,
            Err(error) => {
                warn!(target: "uffd", %error, "could not end the thread that gives the list of pages");
                return;
            }
        };
        let ended = tokio::task::spawn_blocking(move || {
            let ended = thread.join();
            drop(reader);
            ended
        });
        match ended.await {
            Ok(Ok(Ok(()))) if taken => {}
            Ok(Ok(Err(error))) if taken => {
                warn!(target: "uffd", %error, "the VMM did not take its whole list of pages");
            }
            Ok(Ok(_)) => debug!(target: "uffd", "the VMM never took its list of pages"),
            Ok(Err(_)) | Err(_) => {
                warn!(target: "uffd", "the thread that gives the list of pages panicked")
            }
        }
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
            fill(overlay.as_deref(), &base, &uffd, &regions).map(|()| (uffd, regions))
        });
        let (uffd, regions) = filled.await.context("putting the memory in")??;
        info!(
            target: "uffd",
            overlay_mib = self.overlay.as_ref().map_or(0, |it| it.runs.data_len() >> 20),
            overlay_runs = self.overlay.as_ref().map_or(0, |it| it.runs.runs().len()),
            overlay_zero_mib = self.overlay.as_ref().map_or(0, |it| it.zeros.data_len() >> 20),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "the VM has its memory"
        );
        let vm = Arc::new(Vm {
            base: self.base.try_clone().context("the held memory")?,
            uffd,
            regions,
            answered: AtomicU64::new(0),
        });
        let mut answers = Answers::start(Arc::clone(&vm))?;
        let zeros = self.zeros.lock().expect("nothing panics with it").take();
        if let Some(zeros) = zeros {
            let vm = Arc::clone(&vm);
            // The VMM asks for the same pages meanwhile, and the answers go on beside this.
            tokio::task::spawn_blocking(move || {
                let started = Instant::now();
                let found = zeros
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("its thread panicked")));
                let waited_ms = started.elapsed().as_millis() as u64;
                match found.and_then(|zeros| vm.zeros_ahead(&zeros)) {
                    Ok(bytes) => info!(
                        target: "uffd",
                        zeros_mib = bytes >> 20,
                        waited_ms,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        touches = vm.answered.load(Ordering::Relaxed),
                        "the VM has the pages of zeros that an earlier VM used"
                    ),
                    // Each is then answered at its first touch.
                    Err(error) => warn!(
                        target: "uffd",
                        error = %format!("{error:#}"),
                        "the VM does not have all pages of zeros that an earlier VM used"
                    ),
                }
            });
        }
        let giving = self.give_list()?;
        let ended = tokio::select! {
            () = gone => Ok(()),
            error = answers.failed() => Err(error),
        };
        self.end_giving(giving).await;
        info!(
            target: "uffd",
            touches = vm.answered.load(Ordering::Relaxed),
            "the VM's touches of pages of zeros were answered"
        );
        ended
    }
}

/// Have the VM's touches of pages that `base` has not wait for this server, and put the overlay's
/// pages in, unpacked against `base`. The kernel answers a touch of a page that `base` has, so with an
/// overlay nothing may touch the memory before this is done (`give_list`).
fn fill(
    overlay: Option<&Overlay>,
    base: &File,
    uffd: &Uffd,
    regions: &[GuestRegionUffdMapping],
) -> Result<()> {
    for region in regions {
        let at = region.base_host_virt_addr as *mut std::ffi::c_void;
        // The VMM registered the region for minor faults. The kernel replaces that in one step.
        uffd.register_with_mode(at, region.size, RegisterMode::MISSING)
            .context("asking for the VM's touches of pages that the held memory has not")?;
        // A VMM that takes no list can wait for a page of the held memory by now.
        uffd.wake(at, region.size)
            .context("waking the threads that wait for a region")?;
    }
    if let Some(overlay) = overlay {
        overlay
            .unpack(base, |at, bytes| put(uffd, regions, Piece::Data(at, bytes)))
            .context("putting the overlay's pages in")?;
        for (at, len) in overlay.zeros.runs() {
            put(uffd, regions, Piece::Zeros(*at, *len))
                .context("putting the overlay's zeros in")?;
        }
    }
    Ok(())
}

/// The memory of a VMM that runs on held memory.
struct Vm {
    base: File,
    uffd: Uffd,
    regions: Vec<GuestRegionUffdMapping>,
    /// How many of its touches got an answer.
    answered: AtomicU64,
}

/// The pages that `list` names and in which held memory with this `data` has none, in pieces of `ZEROS`
/// at most.
fn listed_zeros(list: &Path, data: &MemoryRuns) -> Result<Stretches> {
    let len = data.image_len();
    let mut end = 0;
    let mut holes: Stretches = Vec::with_capacity(data.runs().len() + 1);
    for (at, len) in data.runs() {
        holes.push((end, *at));
        end = at + len;
    }
    holes.push((end, len));
    let pieces = common(&prefault_list::pages(list)?, &holes, ZEROS.len() as u64);
    let listed: u64 = pieces.iter().map(|(_, len)| len).sum();
    // As for the pages that the VMM copies: a list can come with an archive.
    ensure!(
        listed <= len / MOST_WRITTEN,
        "it lists {listed} bytes of zeros, more than 1/{MOST_WRITTEN} of the VM's memory"
    );
    Ok(pieces)
}

/// How much of a stretch of zeros a VM gets for one touch, in bytes.
const BLOCK: u64 = 64 << 10;

/// What a page of zeros is copied from.
static ZEROS: [u8; 1 << 20] = [0; 1 << 20];

impl Vm {
    /// Where the byte at `address` of the VMM is in the image.
    fn offset_of(&self, address: u64) -> Option<u64> {
        self.regions.iter().find_map(|region| {
            let into = address.checked_sub(region.base_host_virt_addr)?;
            (into < region.size as u64).then_some(region.offset + into)
        })
    }

    /// Where the held memory has its next page of data, from `offset` on. Its data never changes, so
    /// before that the snapshot has zeros. A page that somebody else's touch adds has zeros too.
    fn next_data(&self, offset: u64) -> Result<u64> {
        use nix::unistd::{lseek, Whence};
        match lseek(&self.base, i64::try_from(offset)?, Whence::SeekData) {
            Ok(data) => Ok(data as u64),
            Err(nix::errno::Errno::ENXIO) => Ok(self.base.metadata()?.len()),
            Err(error) => Err(error).context("asking where the held memory has data"),
        }
    }

    /// Answer the fault of a thread on the page at `address`, which is in a hole of the held memory or
    /// was asked for before the kernel answered for the others.
    fn answer(&self, address: u64) -> Result<()> {
        let page = address & !(PAGE - 1);
        let at = page as *mut std::ffi::c_void;
        let offset = self
            .offset_of(page)
            .context("a fault outside guest memory")?;
        let zeros = || {
            // SAFETY: a page of zeros to read, for a page of guest memory that has none.
            unsafe {
                self.uffd
                    .copy(ZEROS.as_ptr().cast(), at, PAGE as usize, true)
            }
            .map(|_| ())
        };
        let data = self.next_data(offset)?;
        let put = if data == offset {
            match self.uffd.r#continue(at, PAGE as usize, true) {
                // Not the held memory: a balloon gave the page back before `fill`, and the VMM mapped
                // ordinary memory there.
                Err(error) if errno_of(&error) == Some(libc::EINVAL) => zeros(),
                put => put.map(|_| ()),
            }
        } else {
            zeros()
        };
        match put {
            Ok(()) => {
                self.answered.fetch_add(1, Ordering::Relaxed);
                self.rest_of_block(offset, data);
                return Ok(());
            }
            Err(error) => match errno_of(&error) {
                // It is there by now, the VMM took its memory back, or it changes its mappings.
                // The thread looks again, and asks again if it has to.
                Some(libc::EEXIST | libc::ENOENT | libc::EAGAIN) => {}
                Some(libc::ESRCH) => return Ok(()),
                _ => return Err(error).context("giving the VM a page"),
            },
        }
        match self.uffd.wake(at, PAGE as usize) {
            Err(error) if errno_of(&error) != Some(libc::ESRCH) => {
                Err(error).context("waking a thread of the VM")
            }
            _ => Ok(()),
        }
    }

    /// Give the VM the pages of zeros behind the one at `offset`, to the end of its `BLOCK` and at most
    /// to the next `data`. The thread that asked runs by now, and most often goes on to those. Whatever
    /// the kernel does not take is answered when the VM touches it.
    fn rest_of_block(&self, offset: u64, data: u64) {
        let from = offset + PAGE;
        let end = data.min((offset | (BLOCK - 1)) + 1);
        let Ok((address, room)) = place(&self.regions, from) else {
            return;
        };
        let len = end.saturating_sub(from).min(room) as usize;
        if len > 0 {
            // SAFETY: zeros to read, for guest memory. A page that is there is not replaced.
            let _ = unsafe {
                self.uffd
                    .copy(ZEROS.as_ptr().cast(), address as *mut _, len, true)
            };
        }
    }

    /// Give the VM the pages of zeros in `pieces`. Returns how many bytes.
    fn zeros_ahead(&self, pieces: &[(u64, u64)]) -> Result<u64> {
        let given = AtomicU64::new(0);
        on_threads(
            pieces.len(),
            || Ok(()),
            |(), number| {
                let (at, len) = pieces[number];
                given.fetch_add(self.give_zeros(at, len)?, Ordering::Relaxed);
                Ok(())
            },
        )?;
        Ok(given.into_inner())
    }

    /// Give the VM pages of zeros for those of the `len` bytes at `at` of the image that it does not
    /// have yet, and return how many bytes.
    fn give_zeros(&self, at: u64, len: u64) -> Result<u64> {
        let (mut done, mut given) = (0, 0);
        let mut most = ZEROS.len() as u64;
        while done < len {
            let (address, room) = place(&self.regions, at + done)?;
            let take = room.min(len - done).min(most) as usize;
            // SAFETY: zeros to read, for guest memory. A page that is there is not replaced.
            let put = unsafe {
                self.uffd
                    .copy(ZEROS.as_ptr().cast(), address as *mut _, take, true)
            };
            match put {
                Ok(bytes) => {
                    done += bytes as u64;
                    given += bytes as u64;
                }
                Err(Error::PartiallyCopied(bytes)) if bytes as isize > 0 => {
                    done += bytes as u64;
                    given += bytes as u64;
                }
                Err(error) => match errno_of(&error) {
                    // Some of it is memory that the VM gave back. The kernel then fills none of it.
                    Some(libc::ENOENT) if take as u64 > PAGE => most = PAGE,
                    // The VM asked for it already, or gave this page back.
                    Some(libc::EEXIST | libc::ENOENT) => done += PAGE,
                    // The VMM changes its mappings.
                    Some(libc::EAGAIN) => std::thread::yield_now(),
                    Some(libc::ESRCH) => return Ok(given),
                    _ => return Err(error).with_context(|| format!("zeros at {}", at + done)),
                },
            }
        }
        Ok(given)
    }
}

/// The parts that are in both lists of (offset, length) and (start, end), each at most `most` bytes.
/// Both lists are in order.
fn common(pages: &[(u64, u64)], holes: &[(u64, u64)], most: u64) -> Vec<(u64, u64)> {
    let mut both = Vec::new();
    let mut holes = holes.iter().peekable();
    for (at, len) in pages {
        let mut at = *at;
        let end = at + len;
        while let Some((start, stop)) = holes.peek() {
            let from = at.max(*start);
            let to = end.min(*stop);
            for piece in (from..to).step_by(most as usize) {
                both.push((piece, most.min(to - piece)));
            }
            if *stop > end {
                break;
            }
            at = at.max(*stop);
            holes.next();
        }
    }
    both
}

/// The thread of `give_list`, and the end of a pipe that tells it to stop when it is closed.
struct Giving {
    thread: JoinHandle<std::io::Result<()>>,
    stop: OwnedFd,
}

/// Write all of `bytes` to `pipe`, waiting for room in it until the other end of `stopped` is closed.
fn write_unless_stopped(pipe: &File, mut bytes: &[u8], stopped: &OwnedFd) -> std::io::Result<()> {
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    // SAFETY: `pipe` is open for this call, and F_SETFL changes only its status flags.
    if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    while !bytes.is_empty() {
        match (&*pipe).write(bytes) {
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let mut fds = [
                    PollFd::new(pipe.as_fd(), PollFlags::POLLOUT),
                    PollFd::new(stopped.as_fd(), PollFlags::POLLIN),
                ];
                match poll(&mut fds, PollTimeout::NONE) {
                    Ok(_) | Err(nix::errno::Errno::EINTR) => {}
                    Err(error) => return Err(error.into()),
                }
                if fds[1].revents().is_some_and(|events| !events.is_empty()) {
                    return Err(std::io::Error::other(
                        "the VM ended before it took its list",
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// The thread that answers a VM's faults, for as long as this lives.
struct Answers {
    failed: tokio::sync::oneshot::Receiver<anyhow::Error>,
    /// Closing it ends the thread.
    stop: Option<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

impl Answers {
    fn start(vm: Arc<Vm>) -> Result<Self> {
        let (stopped, stop) =
            nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).context("making a pipe")?;
        let (fail, failed) = tokio::sync::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("fcvm-zeros".into())
            .spawn(move || {
                if let Err(error) = answer_until(&vm, &stopped) {
                    let _ = fail.send(error);
                }
            })
            .context("starting the thread that answers the VM's faults")?;
        Ok(Self {
            failed,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// Returns only when the thread cannot go on.
    async fn failed(&mut self) -> anyhow::Error {
        (&mut self.failed)
            .await
            .unwrap_or_else(|_| anyhow::anyhow!("the thread that answers the VM's faults ended"))
    }
}

impl Drop for Answers {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Answer the faults of `vm` until the other end of `stopped` is closed.
fn answer_until(vm: &Vm, stopped: &OwnedFd) -> Result<()> {
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    let mut buffer = EventBuffer::new(64);
    loop {
        let mut fds = [
            PollFd::new(vm.uffd.as_fd(), PollFlags::POLLIN),
            PollFd::new(stopped.as_fd(), PollFlags::POLLIN),
        ];
        match poll(&mut fds, PollTimeout::NONE) {
            Ok(_) => {}
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(error).context("waiting for the VM's faults"),
        }
        if fds[1].revents().is_some_and(|events| !events.is_empty()) {
            return Ok(());
        }
        for event in vm
            .uffd
            .read_events(&mut buffer)
            .context("reading the VM's faults")?
        {
            if let Event::Pagefault { addr, .. } = event.context("reading a fault of the VM")? {
                vm.answer(addr as u64)?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::memory_runs::overlay_list_of;
    use crate::storage::overlay::{write, MEMORY_NAME};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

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

        let path = path_of(&held);
        let listed = data_of(&path, OF).unwrap();
        assert_eq!(listed.runs(), runs(&[(1, 1), (3, 1), (PAGES - 1, 1)]));
        assert_eq!(listed.image_len(), LEN);
        let other = data_of(&path, Uuid::from_u128(8)).unwrap_err();
        assert!(
            format!("{other:#}").contains("not the sealed list of this"),
            "{other:#}"
        );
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

    /// Where `snapshot run --memory-base` finds it.
    fn path_of(held: &Held) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd()))
    }

    /// Held memory with pages 1 to 3 and 6 to 11 of data, each filled with its number plus 1.
    async fn held(dir: &Path) -> Held {
        // The owner-record check refuses a group-writable directory, which a tempdir is under umask 002.
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let list = dir.join("image.runs");
        let data = runs(&[(1, 3), (6, 6)]);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        std::fs::write(&list, list_of(LEN, &data)).unwrap();
        let from = dir.join("sender.sock");
        let sender = {
            let from = from.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                // None once the test has given up on `hold`, so a refusal ends this thread too.
                let connect = || loop {
                    match UnixStream::connect(&from) {
                        Ok(stream) => return Some(stream),
                        Err(_) if stop.load(std::sync::atomic::Ordering::Acquire) => return None,
                        Err(_) => std::thread::sleep(Duration::from_millis(1)),
                    }
                };
                let Some(mut control) = connect() else { return };
                control.write_all(b"C{\"hello\":1}\n").unwrap();
                let Some(mut stream) = connect() else { return };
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
        // A refusal leaves nothing to connect to: stop the sender and report the error at once.
        stop.store(true, std::sync::atomic::Ordering::Release);
        let file = match file {
            Ok(file) => file,
            Err(error) => panic!("hold refused the memory: {error:#}"),
        };
        sender.join().unwrap();
        file.expect("the memory is held")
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
        uffd.register_with_mode(at, PAGES * P, RegisterMode::MINOR)
            .unwrap();
        let half = |second: u64| GuestRegionUffdMapping {
            base_host_virt_addr: at as u64 + second * LEN / 2,
            size: PAGES * P / 2,
            offset: second * LEN / 2,
            page_size: P,
        };
        (at as usize, uffd, [half(0), half(1)])
    }

    /// Does what Firecracker does with the socket and the pipe in `dir`: it gives its userfaultfd away,
    /// reads its list, has the kernel copy the pages that the list names, and then touches its memory.
    /// Returns where that is, the first byte that it saw of each page, and the list.
    fn stand_in_vmm(dir: &Path) -> (usize, [u8; PAGES], Vec<u8>) {
        use vmm_sys_util::sock_ctrl_msg::ScmSocket;
        let socket = UnixStream::connect(dir.join(PRIVATE_SOCKET_NAME)).unwrap();
        let (_, file) = socket.recv_with_fd(&mut [0; 64]).unwrap();
        let (at, uffd, regions) = mapped(&file.unwrap());
        let said = serde_json::to_vec(&regions).unwrap();
        socket.send_with_fd(&said[..], uffd.as_raw_fd()).unwrap();
        let list = dir.join("list.of.the.vmm");
        std::fs::write(&list, std::fs::read(dir.join(LIST_PIPE)).unwrap()).unwrap();
        for (page, len) in prefault_list::pages(&list).unwrap() {
            let from = (at as u64 + page) as *mut libc::c_void;
            // SAFETY: pages of the mapping.
            let copied = unsafe { libc::madvise(from, len as usize, libc::MADV_POPULATE_WRITE) };
            assert_eq!(copied, 0, "{}", std::io::Error::last_os_error());
        }
        let list = std::fs::read(list).unwrap();
        // SAFETY: the mapping, which stays.
        let seen = std::array::from_fn(|page| unsafe {
            std::ptr::read_volatile((at + page * P) as *const u8)
        });
        (at, seen, list)
    }

    /// A VM on `base` that `fill` is done with, and where its memory is.
    fn vm_on(base: &File) -> (usize, Arc<Vm>) {
        let (at, uffd, regions) = mapped(base);
        fill(None, base, &uffd, &regions).unwrap();
        let vm = Vm {
            base: base.try_clone().unwrap(),
            uffd,
            regions: Vec::from(regions),
            answered: AtomicU64::new(0),
        };
        (at, Arc::new(vm))
    }

    /// The first byte of each of these pages of the memory at `at`, which have to be there or get an
    /// answer.
    fn first_bytes<const N: usize>(at: usize, pages: [usize; N]) -> [u8; N] {
        let (say, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: pages of a mapping that stays.
            say.send(
                pages.map(|page| unsafe { std::ptr::read_volatile((at + page * P) as *const u8) }),
            )
        });
        let seen = seen.recv_timeout(Duration::from_secs(10));
        seen.expect("a touch of one of the pages has no answer")
    }

    /// What Firecracker does with `pages` pages that a balloon gives back: ordinary memory instead.
    fn give_back(at: usize, pages: usize) {
        let flags = libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
        let access = libc::PROT_READ | libc::PROT_WRITE;
        // SAFETY: memory of the mapping that nobody uses.
        let there = unsafe { libc::mmap(at as *mut _, pages * P, access, flags, -1, 0) };
        assert_eq!(there as usize, at);
    }

    /// VMs read and write pages that the snapshot has as zeros. Each has them to itself, and the
    /// held memory, which outlives them, gets no page for it.
    #[tokio::test]
    async fn a_vm_adds_no_page_to_the_held_memory() {
        let dir = tempfile::tempdir().unwrap();
        let base = held(dir.path()).await;
        let blocks = || base.metadata().unwrap().blocks();
        let before = blocks();
        assert_eq!(before * 512, 9 * PAGE, "only the pages of data");
        let (first, vm) = vm_on(&base);
        let _first = Answers::start(vm).unwrap();
        let (second, vm) = vm_on(&base);
        let _second = Answers::start(vm).unwrap();
        for at in [first, second] {
            assert_eq!(first_bytes(at, [0, 5, 15]), [0; 3]);
        }
        // SAFETY: pages of the first VM's own mapping: two that it read, one that it did not.
        unsafe {
            for page in [0, 5, 12] {
                std::ptr::write_bytes((first + page * P) as *mut u8, 0xee, P);
            }
        }
        assert_eq!(first_bytes(first, [0, 5, 12]), [0xee; 3]);
        assert_eq!(first_bytes(second, [0, 5, 12]), [0; 3]);
        assert_eq!(first_bytes(second, [1, 6]), [2, 7]);
        assert_eq!(
            blocks(),
            before,
            "a VM's touch added pages to the held memory"
        );
    }

    /// A thread can ask for a page of data just before the kernel has the memory, and the server reads
    /// that after it. Zeros for an answer would be other bytes than the snapshot's.
    #[tokio::test]
    async fn a_late_fault_on_a_held_page_keeps_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let base = held(dir.path()).await;
        let (at, vm) = vm_on(&base);
        for page in [1, 11] {
            vm.answer((at + page * P + 8) as u64).unwrap();
        }
        assert_eq!(first_bytes(at, [1, 11]), [2, 12]);
        // Twice for one page of zeros: two threads can ask for it.
        for _ in 0..2 {
            vm.answer((at + 4 * P) as u64).unwrap();
        }
        assert_eq!(first_bytes(at, [4]), [0]);
    }

    /// A touch brings the rest of its block of zeros, up to the next page of data, and leaves the pages
    /// that the VM has already. Nobody answers here.
    #[tokio::test]
    async fn a_touch_brings_the_rest_of_its_block_of_zeros() {
        let dir = tempfile::tempdir().unwrap();
        let base = held(dir.path()).await;
        let before = base.metadata().unwrap().blocks();
        let (at, vm) = vm_on(&base);
        // Pages 4 and 5 are zeros, and page 6 is data.
        vm.answer((at + 4 * P) as u64).unwrap();
        assert_eq!(first_bytes(at, [4, 5, 6]), [0, 0, 7]);
        vm.answer((at + 14 * P) as u64).unwrap();
        // SAFETY: a page of the mapping that is there now.
        unsafe { std::ptr::write_bytes((at + 14 * P) as *mut u8, 0xee, P) };
        vm.answer((at + 12 * P) as u64).unwrap();
        assert_eq!(first_bytes(at, [12, 13, 14, 15]), [0, 0, 0xee, 0]);
        assert_eq!(base.metadata().unwrap().blocks(), before);
    }

    /// A balloon can give a page of data back before `fill`, which then registers the ordinary memory
    /// that the VMM put there, and its touch waits as well. It reads zeros: the held page is not what
    /// is mapped there any more.
    #[tokio::test]
    async fn a_page_given_back_before_the_server_has_the_memory_is_zeros() {
        let dir = tempfile::tempdir().unwrap();
        let base = held(dir.path()).await;
        let (at, uffd, regions) = mapped(&base);
        give_back(at + 2 * P, 1);
        fill(None, &base, &uffd, &regions).unwrap();
        let vm = Vm {
            base: base.try_clone().unwrap(),
            uffd,
            regions: Vec::from(regions),
            answered: AtomicU64::new(0),
        };
        let _answers = Answers::start(Arc::new(vm)).unwrap();
        assert_eq!(first_bytes(at, [1, 2, 3]), [2, 0, 4]);
    }

    /// The listed pages of zeros are there before the VM asks: nobody answers here. A page that the VM
    /// has written already stays, and so does memory that a balloon gave back.
    #[tokio::test]
    async fn listed_pages_of_zeros_are_there_before_the_vm_asks() {
        let dir = tempfile::tempdir().unwrap();
        let base = held(dir.path()).await;
        let before = base.metadata().unwrap().blocks();
        let list = dir.path().join("list");
        // Pages 3 to 5 and 11 to 13. The data is pages 1 to 3 and 6 to 11.
        std::fs::write(&list, prefault_list::list_of(&runs(&[(3, 3), (11, 3)]))).unwrap();
        let (at, vm) = vm_on(&base);
        vm.answer((at + 5 * P) as u64).unwrap();
        // SAFETY: a page of the mapping that is there now.
        unsafe { std::ptr::write_bytes((at + 5 * P) as *mut u8, 0xee, P) };
        give_back(at + 13 * P, 2);
        // Pages 4 and 12.
        let data = data_of(&path_of(&base), OF).unwrap();
        assert_eq!(data.runs(), runs(&[(1, 3), (6, 6)]));
        let zeros = listed_zeros(&list, &data).unwrap();
        assert_eq!(vm.zeros_ahead(&zeros).unwrap(), 2 * PAGE);
        let seen = first_bytes(at, [1, 4, 5, 11, 12, 13, 14]);
        assert_eq!(seen, [2, 0, 0xee, 12, 0, 0, 0]);
        // A list of all pages would have the VM hold memory for seven pages of zeros, of 16.
        std::fs::write(&list, prefault_list::list_of(&runs(&[(0, 16)]))).unwrap();
        let refused = format!("{:#}", listed_zeros(&list, &data).unwrap_err());
        assert!(refused.contains("more than 1/4"), "{refused}");
        assert_eq!(base.metadata().unwrap().blocks(), before);
    }

    #[test]
    fn what_two_lists_have_in_common_comes_in_pieces() {
        let pages = [(0, 10), (12, 4), (30, 10), (50, 1)];
        let holes = [(0, 2), (4, 17), (20, 40), (45, 50)];
        let both = [(0, 2), (4, 4), (8, 2), (12, 4), (30, 4), (34, 4), (38, 2)];
        assert_eq!(common(&pages, &holes, 4), both);
        assert!(common(&pages, &[], 4).is_empty() && common(&[], &holes, 4).is_empty());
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
    /// after the first has written all of its own. A third VM gets a list of pages that the overlay
    /// brings.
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
        let blocks = || base.metadata().unwrap().blocks();
        let before = blocks();
        let list = prefault_list::list_of(&runs(&[(2, 3)]));
        let start = async |overlay: Option<Overlay>, list: Option<&[u8]>| {
            let dir = tempfile::tempdir().unwrap();
            let name = path_of(&base);
            let mut server = MemoryBase::bind(dir.path(), &name, OF, LEN, overlay).unwrap();
            if let Some(list) = list {
                let path = dir.path().join(prefault_list::FILE);
                std::fs::write(&path, list).unwrap();
                server = server.with_list(path).unwrap();
            }
            let serving = tokio::spawn(server.run(CancellationToken::new()));
            // A thread of its own: the runtime would wait for one of its own that hangs.
            let (say, vmm) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || say.send(stand_in_vmm(dir.path())));
            let vmm = tokio::time::timeout(Duration::from_secs(20), vmm).await;
            let (at, seen, got) = vmm.expect("the VMM waits for its list").unwrap();
            assert_eq!(got, list.map_or_else(prefault_list::empty, Vec::from));
            (at, seen, serving)
        };
        let whole = [0, 2, 3, 4, 0, 0, 7, 8, 9, 10, 11, 12, 0, 0, 0, 0];
        let changed = [0, 2, 103, 0, 105, 0, 7, 108, 109, 10, 0, 12, 0, 0, 0, 0];
        let (first, seen, _serving) = start(Some(overlay), None).await;
        assert_eq!(seen, changed);
        // SAFETY: the first VM's own mapping.
        unsafe { std::ptr::write_bytes(first as *mut u8, 0xee, PAGES * P) };
        let (_, seen, _serving) = start(None, None).await;
        assert_eq!(seen, whole);
        let overlay = Overlay::open(dir.path(), MEMORY_NAME).unwrap();
        let (_, seen, _serving) = start(Some(overlay), Some(&list)).await;
        assert_eq!(seen, changed);
        assert_eq!(first_bytes(first, [0, 2, 15]), [0xee; 3]);
        // Page 4 is the overlay's, and the image has zeros there.
        assert_eq!(
            blocks(),
            before,
            "an overlay or a VM added pages to the held memory"
        );
    }

    /// A VM that has a page of the held memory where its overlay has another one is not started: it
    /// would run with bytes of two snapshots.
    #[tokio::test]
    async fn an_overlay_does_not_go_into_memory_that_was_touched() {
        let dir = tempfile::tempdir().unwrap();
        let base = held(dir.path()).await;
        let overlay = overlay(dir.path(), &base, &[(2, 1)], &[]);
        let (at, uffd, regions) = mapped(&base);
        fill(None, &base, &uffd, &regions).unwrap();
        assert_eq!(first_bytes(at, [2]), [3]);
        let refused = fill(Some(&overlay), &base, &uffd, &regions).unwrap_err();
        let refused = format!("{refused:#}");
        assert!(
            refused.contains("putting the overlay's pages in"),
            "{refused}"
        );
        assert_eq!(first_bytes(at, [2]), [3]);
    }

    /// The thread that gives the list ends with the VM, also when the VMM never opens the pipe, and
    /// when it goes away before it has read a list that is longer than the pipe has room for.
    #[tokio::test]
    async fn the_thread_that_gives_the_list_ends_with_the_vm() {
        let dir = tempfile::tempdir().unwrap();
        let base = held(dir.path()).await;
        let name = path_of(&base);
        let path = dir.path().join(prefault_list::FILE);
        std::fs::write(&path, vec![0; 1 << 20]).unwrap();
        let mut server = MemoryBase::bind(dir.path(), &name, OF, LEN, None).unwrap();
        server.list = Some(path);
        for opens in [false, true] {
            let giving = server.give_list().unwrap();
            if opens {
                // It waits for the thread to open the other end.
                let mut pipe = File::open(server.list_pipe()).unwrap();
                pipe.read_exact(&mut [0; 8]).unwrap();
            }
            let ended = tokio::time::timeout(Duration::from_secs(10), server.end_giving(giving));
            ended.await.expect("the thread still waits");
        }
    }

    /// A VMM that still has the pipe open and reads no more of it (its faults went unanswered, and
    /// it is killed only after `end_giving`) does not keep the thread, or the server, waiting: no
    /// reader that comes and goes can make the thread's write fail while the VMM is a reader (#2848).
    #[tokio::test]
    async fn the_thread_that_gives_the_list_ends_while_the_vmm_holds_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let base = held(dir.path()).await;
        let name = path_of(&base);
        let path = dir.path().join(prefault_list::FILE);
        std::fs::write(&path, vec![0; 1 << 20]).unwrap();
        let mut server = MemoryBase::bind(dir.path(), &name, OF, LEN, None).unwrap();
        server.list = Some(path);
        let giving = server.give_list().unwrap();
        // It waits for the thread to open the other end, which then fills the pipe and waits for room.
        let mut vmm = File::open(server.list_pipe()).unwrap();
        vmm.read_exact(&mut [0; 8]).unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(60), server.end_giving(giving));
        ended.await.expect("the thread still waits");
        drop(vmm);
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
        let name = path_of(&base);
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
