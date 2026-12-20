//! A copy of a held snapshot's disk that is there before a VM asks for one.
//!
//! Where the store makes no subvolume snapshots, a VM's disk is a reflink, and that takes as long
//! as the disk has extents: about a second for a large one. `snapshot hold` therefore keeps one
//! copy ready ([`ReadyDisk`]), and a VM on that memory takes it with one rename ([`take`]). The
//! hold then makes the next. A start that finds none makes its own copy.
//!
//! The copy is made as `<generation>-<hold>.part` and renamed to `<generation>-<hold>.raw`, the
//! only name that is taken. Both names are in the hold's owner record before there is a file, so
//! the next sweep removes what a killed hold left. The `.part` file is locked (`flock`) while it is
//! made: the copy that a start would make has to wait for that one anyway, because the kernel
//! locks the source, so the start waits for the hold's copy and takes it.

use crate::reclaim::{Owner, Resource};
use anyhow::{Context, Result};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

/// How long a start waits for a copy that is being made.
const MAKING_WAIT: Duration = Duration::from_secs(10);
const LOOK_EVERY: Duration = Duration::from_millis(5);

/// This user's ready disks under `vm_disks`: nobody else can put a file there.
fn dir_in(vm_disks: &Path) -> Result<PathBuf> {
    crate::reclaim::owner_dir_under(vm_disks, super::POOL_DIR)
}

/// Locks `file`, or says with `WouldBlock` that another process has it locked.
fn flock(file: &File, how: libc::c_int) -> std::io::Result<()> {
    loop {
        // SAFETY: a call on an open descriptor, with no memory passed.
        if unsafe { libc::flock(file.as_raw_fd(), how) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// The disks in `dir` of the generation `of` whose names end in `end`.
fn named(dir: &Path, of: Uuid, end: &str) -> Result<Vec<PathBuf>> {
    let start = format!("{}-", of.simple());
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with(&start) && name.ends_with(end))
        {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// Whether a hold is making a copy in `dir` now. A killed one has no lock on what it left.
fn is_being_made(dir: &Path, of: Uuid) -> Result<bool> {
    for part in named(dir, of, ".part")? {
        let locked = match File::open(&part) {
            Ok(file) => flock(&file, libc::LOCK_SH | libc::LOCK_NB),
            Err(error) => Err(error),
        };
        match locked {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(true),
            // It is finished, or its hold ended.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            other => other.with_context(|| format!("locking {}", part.display()))?,
        }
    }
    Ok(false)
}

/// Gives a VM, as `disk`, a ready copy of the disk of the generation `of` in the store
/// `vm_disks`. Whether there was one.
pub(super) async fn take(vm_disks: &Path, of: Uuid, disk: &Path) -> Result<bool> {
    if !vm_disks.join(super::POOL_DIR).is_dir() {
        return Ok(false);
    }
    let dir = dir_in(vm_disks)?;
    let started = std::time::Instant::now();
    loop {
        // Looked at first: one that is finished in between is found below.
        let being_made = is_being_made(&dir, of)?;
        for ready in named(&dir, of, ".raw")? {
            let into = disk.parent().context("a disk is in a directory")?;
            crate::paths::ensure_dir(into)
                .with_context(|| format!("creating {}", into.display()))?;
            // One of two starts that found the same copy gets it.
            match std::fs::rename(&ready, disk) {
                Ok(()) => return Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("taking {}", ready.display()))
                }
            }
        }
        if !being_made || started.elapsed() > MAKING_WAIT {
            return Ok(false);
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
}

fn make(source: &Path, part: &Path, ready: &Path) -> Result<()> {
    // What a copy that failed left.
    match std::fs::remove_file(part) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let source = File::open(source).with_context(|| format!("opening {}", source.display()))?;
    let copy = crate::storage::disk::create_like(&source, part)
        .with_context(|| format!("creating {}", part.display()))?;
    flock(&copy, libc::LOCK_EX).with_context(|| format!("locking {}", part.display()))?;
    crate::storage::disk::reflink_into(&source, &copy)
        .with_context(|| format!("reflinking the disk to {}", part.display()))?;
    std::fs::rename(part, ready).with_context(|| format!("naming {}", ready.display()))
}

/// The one ready copy that a hold keeps.
pub(crate) struct ReadyDisk {
    part: PathBuf,
    ready: PathBuf,
    taken: crate::utils::DirWatch,
    owner: Owner,
}

impl ReadyDisk {
    /// Makes nothing yet: records in `owners` what [`Self::copy_of`] will make in the store of VM
    /// disks under `data_dir` for the generation `of`.
    pub(crate) fn begin(data_dir: &Path, owners: &Path, of: Uuid) -> Result<Self> {
        let vm_disks = data_dir.join("vm-disks");
        crate::paths::ensure_dir(&vm_disks)
            .with_context(|| format!("creating {}", vm_disks.display()))?;
        let dir = dir_in(&vm_disks)?;
        let hold = Uuid::new_v4().simple();
        let name = |end: &str| dir.join(format!("{}-{hold}.{end}", of.simple()));
        let (part, ready) = (name("part"), name("raw"));
        let owner = Owner::begin_in(owners, &format!("ready-disk-{hold}"))?;
        for path in [&part, &ready] {
            owner.record(Resource::Temp { path: path.clone() })?;
        }
        Ok(Self {
            taken: crate::utils::DirWatch::of_removals(&dir)?,
            part,
            ready,
            owner,
        })
    }

    /// What makes the copy of `source`, a whole disk that nobody replaces meanwhile.
    pub(crate) fn copy_of(&self, source: PathBuf) -> impl FnOnce() -> Result<()> + Send + 'static {
        let (part, ready) = (self.part.clone(), self.ready.clone());
        move || make(&source, &part, &ready)
    }

    /// Returns when a VM has taken the copy.
    pub(crate) async fn taken(&mut self) -> Result<()> {
        while self.ready.try_exists()? {
            self.taken.next_event().await?;
        }
        Ok(())
    }

    /// Removes the copy, if no VM has taken it.
    pub(crate) async fn end(self) -> Result<()> {
        self.owner.complete().await
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Origin, VmDiskStore};
    use super::*;

    struct Store {
        root: tempfile::TempDir,
        owners: PathBuf,
        source: PathBuf,
        of: Uuid,
    }

    fn store() -> Store {
        let root = tempfile::tempdir_in("/mnt/fcvm-btrfs").expect("temp dir on the btrfs store");
        let source = root.path().join("disk.raw");
        std::fs::write(&source, [0x5a; 8192]).unwrap();
        let owners = crate::reclaim::owner_dir_in(root.path()).unwrap();
        let of = Uuid::new_v4();
        Store {
            root,
            owners,
            source,
            of,
        }
    }

    impl Store {
        fn begin(&self) -> ReadyDisk {
            ReadyDisk::begin(self.root.path(), &self.owners, self.of).unwrap()
        }

        /// How a new VM on the generation `of` gets its disk.
        async fn start(&self, of: Uuid) -> Origin {
            let vm = format!("vm-{}", Uuid::new_v4().simple());
            let store = VmDiskStore::open(self.root.path(), crate::utils::effective_uid());
            let made = store
                .take_with_extents(&vm, &self.source, None, Some(of))
                .await
                .unwrap();
            assert_eq!(std::fs::read(&made.rootfs).unwrap(), [0x5a; 8192]);
            made.origin
        }
    }

    #[tokio::test]
    async fn one_of_two_starts_gets_the_copy_and_the_hold_makes_the_next() {
        let store = store();
        let mut disk = store.begin();
        assert_eq!(store.start(store.of).await, Origin::Reflink, "none is made");
        disk.copy_of(store.source.clone())().unwrap();
        assert_eq!(store.start(Uuid::new_v4()).await, Origin::Reflink);
        let (one, other) = tokio::join!(store.start(store.of), store.start(store.of));
        assert_ne!(one, other, "both starts have the same disk, or none has it");
        disk.taken().await.unwrap();
        disk.copy_of(store.source.clone())().unwrap();
        assert_eq!(store.start(store.of).await, Origin::Ready);
    }

    /// Starts in processes of their own can look at the same moment, which tasks of one thread
    /// cannot.
    #[test]
    fn starts_on_many_threads_never_get_the_same_copy() {
        let store = store();
        let disk = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(async { store.begin() });
        for round in 0..200 {
            disk.copy_of(store.source.clone())().unwrap();
            let at_once = std::sync::Barrier::new(4);
            let start = |thread| {
                let to = store.root.path().join(format!("{round}-{thread}"));
                at_once.wait();
                tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap()
                    .block_on(take(&store.root.path().join("vm-disks"), store.of, &to))
                    .unwrap()
            };
            let took = std::thread::scope(|scope| {
                let starts: Vec<_> = (0..4).map(|n| scope.spawn(move || start(n))).collect();
                starts
                    .into_iter()
                    .map(|start| start.join().unwrap())
                    .filter(|took| *took)
                    .count()
            });
            assert_eq!(took, 1, "round {round}");
        }
    }

    #[tokio::test]
    async fn a_start_waits_for_a_copy_that_is_being_made_and_takes_no_unfinished_one() {
        let store = store();
        let disk = store.begin();
        let part = File::create(&disk.part).unwrap();
        assert_eq!(
            store.start(store.of).await,
            Origin::Reflink,
            "a killed hold's unfinished copy"
        );
        flock(&part, libc::LOCK_EX).unwrap();
        let finish = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(&disk.part, [0x5a; 8192]).unwrap();
            std::fs::rename(&disk.part, &disk.ready).unwrap();
            drop(part);
        };
        let (got, ()) = tokio::join!(store.start(store.of), finish);
        assert_eq!(got, Origin::Ready);
    }

    #[tokio::test]
    async fn what_a_hold_left_is_removed_and_a_disk_that_a_vm_took_is_not() {
        for killed in [false, true] {
            let store = store();
            let disk = store.begin();
            disk.copy_of(store.source.clone())().unwrap();
            assert_eq!(store.start(store.of).await, Origin::Ready);
            disk.copy_of(store.source.clone())().unwrap();
            std::fs::write(&disk.part, "unfinished").unwrap();
            let (part, ready) = (disk.part.clone(), disk.ready.clone());
            if killed {
                // As a process that dies: the record stays and its lock goes.
                drop(disk);
                assert!(ready.exists());
                crate::reclaim::reclaim_abandoned_in(&store.owners).await;
            } else {
                disk.end().await.unwrap();
            }
            assert!(!part.exists() && !ready.exists(), "killed: {killed}");
            let taken = walk(&store.root.path().join("vm-disks"));
            assert_eq!(taken, 1, "killed: {killed}");
        }
    }

    /// How many root disks there are under `dir`.
    fn walk(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| match entry.file_type().unwrap().is_dir() {
                true => walk(&entry.path()),
                false => usize::from(entry.file_name() == "rootfs.raw"),
            })
            .sum()
    }
}
