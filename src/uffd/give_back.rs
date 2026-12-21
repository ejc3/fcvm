//! Giving the memory file's pages back while the host is short of memory
//! (`--uffd-give-back on`, off by default).
//!
//! A copy-mode server copies every page it serves out of a mapping of the snapshot's memory
//! file. The clone has its own copy after that and the server does not read the page again,
//! but the file's page stays in the page cache, mapped by the server. For a large guest that
//! is as much memory again as the clone holds: 53 GB beside 59 GB for a 96 GiB guest.
//!
//! On a host with memory to spare the cached file is worth keeping, because the next restore
//! of the snapshot reads it from there. On a host without, every copy into the clone needs a
//! free page and has to find one first, and the kernel finds these pages slowly: each is
//! mapped, so taking it means unmapping it from the server and interrupting the server's
//! other threads. It swaps the clone's own memory out as well. Measured with 120 GB of a
//! 235 GB host locked by another process: 44 percent of the handler's CPU and 78 percent of
//! the replay threads' was reclaim, and a guest that touched 5.2 million pages for the first
//! time took 535 and 568 s. With the server's mapped pages given back every second it took
//! 147 and 172 s.
//!
//! So a thread looks once a second at how long this server's cgroup stalled for memory
//! ([`PressureFile`]). When that was more than [`SHORT`] of the time at two looks in a row, it
//! gives back every page the server has mapped. One stall alone is no shortage: a restore with
//! memory to spare stalled once for 15 ms, and giving back for it kept the thread busy for
//! 15 s. A host with memory to spare never gets there, so its restores and the cached file are
//! as they are without the option.
//!
//! **What is given back is what the server has mapped, and no more.** `MADV_PAGEOUT` drops a
//! clean file page that only this server maps, and leaves one another server maps too. Pages
//! read ahead for a replay that has not reached them are not mapped, so they stay.
//! `MADV_DONTNEED` then unmaps what is left, so the last of several servers on one memory
//! file is the one that drops a page they all used. A page a server reads again is read from
//! the file again: the mapping is read-only and shared, so giving a page back can never
//! change what a clone is served.

use memmap2::Mmap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Env var behind `--uffd-give-back`.
pub const GIVE_BACK_ENV: &str = "FCVM_UFFD_GIVE_BACK";

/// How often the thread looks at the pressure file.
const EVERY: Duration = Duration::from_secs(1);

/// The share of the time since the last look a task of the cgroup stalled for memory, above
/// which the host is short. The measured runs with memory to spare stalled for 0.01 percent
/// of their time, the ones without for 6 percent and more.
const SHORT: f64 = 0.01;

/// How much of the mapping one pair of `madvise` calls covers. A stop is seen between them.
const STEP: usize = 1 << 30;

/// Where the kernel reports how long tasks stalled for memory: `memory.pressure` of a cgroup,
/// or `/proc/pressure/memory` for the whole host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PressureFile(PathBuf);

impl PressureFile {
    /// The one of this process's cgroup, which counts the stalls its own limits cause and the
    /// ones a full host causes. The whole host's where the cgroup has none.
    pub fn of_this_process() -> Option<Self> {
        let own = crate::cgroup::own_cgroup().map(|path| {
            let below = path.strip_prefix("/").map(PathBuf::from).unwrap_or(path);
            PathBuf::from("/sys/fs/cgroup")
                .join(below)
                .join("memory.pressure")
        });
        own.into_iter()
            .chain([PathBuf::from("/proc/pressure/memory")])
            .map(Self)
            .find(|file| file.stalled().is_some())
    }

    #[cfg(test)]
    pub(crate) fn at(path: PathBuf) -> Self {
        Self(path)
    }

    /// How long at least one task has stalled for memory, in all.
    fn stalled(&self) -> Option<Duration> {
        let text = std::fs::read_to_string(&self.0).ok()?;
        crate::fleet::cpuset::pressure_some_total(&text).map(Duration::from_micros)
    }
}

/// Whether a copy-mode server gives the memory file's pages back while the host is short of
/// memory (`--uffd-give-back`), and where it learns that.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GiveBack {
    #[default]
    Off,
    WhenShort(PressureFile),
}

impl GiveBack {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        match value {
            "off" => Ok(Self::Off),
            "on" => PressureFile::of_this_process()
                .map(Self::WhenShort)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "--uffd-give-back on: this kernel reports no memory pressure, neither \
                         for this process's cgroup nor in /proc/pressure/memory"
                    )
                }),
            other => anyhow::bail!(
                "invalid --uffd-give-back setting {other:?} (expected \"on\" or \"off\")"
            ),
        }
    }

    pub fn from_env() -> anyhow::Result<Self> {
        match std::env::var(GIVE_BACK_ENV) {
            Ok(value) => Self::parse(&value),
            Err(_) => Ok(Self::Off),
        }
    }
}

/// Whether `stalled` of the `elapsed` since the last look means the host is short of memory.
fn is_short(stalled: Duration, elapsed: Duration) -> bool {
    stalled.as_secs_f64() > elapsed.as_secs_f64() * SHORT
}

/// Drop from the page cache what this process alone maps of `snapshot`, and unmap the rest of
/// what it maps. `stopped` is asked before each [`STEP`].
fn give_back(snapshot: &Mmap, stopped: impl Fn() -> bool) -> std::io::Result<()> {
    for start in (0..snapshot.len()).step_by(STEP) {
        if stopped() {
            return Ok(());
        }
        let len = STEP.min(snapshot.len() - start);
        for advice in [libc::MADV_PAGEOUT, libc::MADV_DONTNEED] {
            // SAFETY: the range lies inside the mapping, which `snapshot` keeps. It maps a
            // file read-only and shared, so a page that is given back is read from the file
            // again, with the same content, when it is next touched.
            let rc = unsafe {
                libc::madvise(
                    snapshot.as_ptr().add(start) as *mut libc::c_void,
                    len,
                    advice,
                )
            };
            if rc != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// The thread that gives the pages back. Dropping this stops it.
#[derive(Debug)]
pub(crate) struct GiveBackThread(Arc<Stop>);

#[derive(Debug, Default)]
struct Stop {
    stopped: Mutex<bool>,
    wake: Condvar,
}

impl Stop {
    fn is_set(&self) -> bool {
        *self.stopped.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait for [`EVERY`] or for the stop, and say whether it was the stop.
    fn wait(&self) -> bool {
        let stopped = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        *self
            .wake
            .wait_timeout_while(stopped, EVERY, |stopped| !*stopped)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }
}

impl GiveBackThread {
    /// Start the thread for one server's mapping, if the option is on. The thread is an aid:
    /// a host that has no thread left to start keeps the pages.
    pub(crate) fn start(option: &GiveBack, snapshot: &Arc<Mmap>, id: &str) -> Option<Self> {
        let GiveBack::WhenShort(pressure) = option else {
            return None;
        };
        let stop = Arc::new(Stop::default());
        let thread = std::thread::Builder::new()
            .name("fcvm-give-back".to_string())
            .spawn({
                let (pressure, snapshot, stop) =
                    (pressure.clone(), Arc::clone(snapshot), Arc::clone(&stop));
                let id = id.to_string();
                move || run(&pressure, &snapshot, &stop, &id)
            });
        match thread {
            Ok(_) => Some(Self(stop)),
            Err(error) => {
                warn!(target: "uffd", snapshot = %id, %error, "could not start the give-back thread; the memory file stays cached");
                None
            }
        }
    }
}

impl Drop for GiveBackThread {
    fn drop(&mut self) {
        *self.0.stopped.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.0.wake.notify_all();
    }
}

fn run(pressure: &PressureFile, snapshot: &Mmap, stop: &Stop, id: &str) {
    let mut last = (Instant::now(), pressure.stalled());
    let (mut passes, mut busy) = (0u64, Duration::ZERO);
    let mut was_short = false;
    while !stop.wait() {
        let now = (Instant::now(), pressure.stalled());
        let stalled = match (last.1, now.1) {
            (Some(before), Some(after)) => after.saturating_sub(before),
            // The file could not be read this time or last: nothing is known of this second.
            _ => Duration::ZERO,
        };
        let short = is_short(stalled, now.0 - last.0);
        last = now;
        // Two looks in a row: one stall alone is no shortage.
        let before = std::mem::replace(&mut was_short, short);
        if !(short && before) {
            continue;
        }
        if passes == 0 {
            info!(target: "uffd", snapshot = %id, stalled_ms = stalled.as_millis() as u64, "the host is short of memory; giving the memory file's pages back");
        }
        let start = Instant::now();
        if let Err(error) = give_back(snapshot, || stop.is_set()) {
            warn!(target: "uffd", snapshot = %id, %error, "could not give the memory file's pages back; it stays cached");
            return;
        }
        passes += 1;
        busy += start.elapsed();
    }
    if passes > 0 {
        info!(target: "uffd", snapshot = %id, passes, busy_ms = busy.as_millis() as u64, "gave the memory file's pages back while the host was short of memory");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uffd::warmup::testing::{
        cold_mapping, disk_dir, resident_pages, write_incompressible, MIB,
    };
    use std::fs::File;
    use std::os::unix::fs::FileExt;
    use std::path::Path;

    /// Long enough for the thread to look several times.
    const WITHIN: Duration = Duration::from_secs(30);

    struct Image {
        _dir: tempfile::TempDir,
        file: File,
        pressure: PathBuf,
        /// The mapping a server would copy from.
        served: Arc<Mmap>,
        /// Never touched: `mincore` on it says what the page cache holds.
        look: Mmap,
    }

    const LEN: u64 = 8 * MIB;

    impl Image {
        /// An image of which nothing is in the page cache, and a host that never stalled.
        fn cold() -> Self {
            let dir = tempfile::tempdir_in(disk_dir()).unwrap();
            let path = dir.path().join("memory.bin");
            write_incompressible(&mut File::create(&path).unwrap(), LEN).unwrap();
            let file = File::open(&path).unwrap();
            let pressure = dir.path().join("memory.pressure");
            stall(&pressure, 0);
            Self {
                served: Arc::new(cold_mapping(&file, LEN, &[(0, LEN)])),
                look: cold_mapping(&file, LEN, &[(0, LEN)]),
                file,
                pressure,
                _dir: dir,
            }
        }

        fn cached(&self, (offset, len): (u64, u64)) -> u64 {
            resident_pages(&self.look, offset, len)
        }
    }

    /// Set the pressure file's total, in one rename: a look never reads half a file.
    fn stall(pressure: &Path, total_us: u64) {
        let next = pressure.with_extension("next");
        let line =
            |kind: &str| format!("{kind} avg10=0.00 avg60=0.00 avg300=0.00 total={total_us}\n");
        std::fs::write(&next, line("some") + &line("full")).unwrap();
        std::fs::rename(&next, pressure).unwrap();
    }

    /// Read every page of `range` through `mapping`, as a copy into a clone does.
    fn touch(mapping: &Mmap, (offset, len): (u64, u64)) {
        let bytes = &mapping[offset as usize..(offset + len) as usize];
        std::hint::black_box(bytes.iter().step_by(4096).fold(0u8, |sum, b| sum ^ b));
    }

    /// Give back until `range` has left the page cache: one call skips a page that another
    /// CPU has not put on the kernel's list yet.
    fn give_back_until_gone(image: &Image, mapping: &Mmap, range: (u64, u64)) {
        let deadline = Instant::now() + WITHIN;
        while image.cached(range) > 0 {
            assert!(
                Instant::now() < deadline,
                "{} pages of {range:?} are still cached",
                image.cached(range)
            );
            give_back(mapping, || false).unwrap();
        }
    }

    /// The pages only this mapping uses go. The ones read ahead that it has not touched stay,
    /// and so do the ones another server's mapping uses, until that one gives them back.
    #[test]
    fn only_pages_no_other_mapping_uses_leave_the_page_cache() {
        let image = Image::cold();
        let (own, ahead, both) = ((0, 2 * MIB), (3 * MIB, MIB), (6 * MIB, 2 * MIB));
        // SAFETY: nothing writes the file again.
        let other = unsafe { memmap2::MmapOptions::new().map(&image.file) }.unwrap();
        touch(&image.served, own);
        touch(&image.served, both);
        touch(&other, both);
        image
            .file
            .read_exact_at(&mut vec![0; ahead.1 as usize], ahead.0)
            .unwrap();
        let all = |range: (u64, u64)| range.1 / crate::uffd::warmup::host_page_size();
        for range in [own, ahead, both] {
            assert_eq!(
                image.cached(range),
                all(range),
                "control: {range:?} is cached"
            );
        }

        give_back_until_gone(&image, &image.served, own);
        assert_eq!(image.cached(ahead), all(ahead), "read ahead, not used yet");
        assert_eq!(image.cached(both), all(both), "the other server uses these");

        give_back_until_gone(&image, &other, both);
        assert_eq!(image.cached(ahead), all(ahead));
    }

    /// The thread leaves the page cache alone while the pressure file's total stands still,
    /// and empties it once that grows by more than its share of a second.
    #[test]
    fn the_thread_gives_back_only_while_the_host_is_short_of_memory() {
        let image = Image::cold();
        let range = (0, 2 * MIB);
        touch(&image.served, range);
        let cached = image.cached(range);
        assert!(cached > 0, "control: the pages are cached");

        let option = GiveBack::WhenShort(PressureFile::at(image.pressure.clone()));
        let _thread =
            GiveBackThread::start(&option, &image.served, "test").expect("the option is on");
        std::thread::sleep(3 * EVERY);
        assert_eq!(
            image.cached(range),
            cached,
            "given back with memory to spare"
        );

        let deadline = Instant::now() + WITHIN;
        let mut total_us = 0;
        while image.cached(range) > 0 {
            assert!(Instant::now() < deadline, "nothing was given back");
            total_us += 500_000;
            stall(&image.pressure, total_us);
            std::thread::sleep(EVERY / 4);
        }
    }

    /// One stall, however long, that the next look does not see again gives nothing back.
    #[test]
    fn one_stall_alone_gives_nothing_back() {
        let image = Image::cold();
        let range = (0, 2 * MIB);
        touch(&image.served, range);
        let cached = image.cached(range);
        assert!(cached > 0, "control: the pages are cached");

        let option = GiveBack::WhenShort(PressureFile::at(image.pressure.clone()));
        let _thread =
            GiveBackThread::start(&option, &image.served, "test").expect("the option is on");
        std::thread::sleep(EVERY / 2);
        stall(&image.pressure, 500_000);
        std::thread::sleep(3 * EVERY);
        assert_eq!(image.cached(range), cached, "given back after one stall");
    }

    #[test]
    fn the_host_is_short_above_one_percent_of_the_time() {
        let second = Duration::from_secs(1);
        assert!(!is_short(Duration::ZERO, second));
        assert!(!is_short(Duration::from_millis(10), second));
        assert!(is_short(Duration::from_millis(11), second));
        assert!(!is_short(Duration::from_millis(11), 2 * second));
    }

    #[test]
    fn the_option_is_on_or_off_and_nothing_else() {
        assert_eq!(GiveBack::parse("off").unwrap(), GiveBack::Off);
        assert!(matches!(GiveBack::parse("on"), Ok(GiveBack::WhenShort(_))));
        assert!(GiveBack::parse("1").is_err());
        assert!(GiveBackThread::start(&GiveBack::Off, &Image::cold().served, "test").is_none());
    }
}
