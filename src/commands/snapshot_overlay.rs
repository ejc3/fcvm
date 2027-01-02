//! Snapshots that are overlays (`crate::storage::overlay`): what a VM changed in the snapshot it
//! was restored from, its base, and nothing else.
//!
//! `snapshot create --overlay` writes one: the VM's state, the volumes' inode tables, and the
//! lists and packs of the memory and of each disk. `snapshot import --overlay` installs one on a
//! host that has the base. In both cases the snapshot's `config.json` names the base's generation
//! (`overlay_of`) and the base's disks, since the snapshot has none of its own: a VM of it gets
//! its disks as a VM of the base does, and then the overlay is written on them. So it runs only
//! while the base is there, and only on the base's held memory
//! (`snapshot run --memory-base`).
//!
//! An overlay of a VM that was itself made from an overlay is on the same base, and has what both
//! changed. The VM has the first one's pages as its own, and its disks are copies of the base's with
//! the first one written into them, so the VM's whole difference from the base is found as for any
//! other VM (`VmConfig::whole_snapshot`).
//!
//! The VM stands still while its memory is packed. `snapshot overlay-ahead` packs it while the VM runs,
//! and `snapshot create --overlay --ahead` then only what is different by then: the overlay's memory
//! is in two parts, `memory-ahead` and `memory-since` (`crate::storage::overlay`), and both are files of
//! the snapshot like the others.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, ensure, Context, Result};
use tracing::info;

use super::{common, snapshot_prefault};
use crate::state::{OverlayBase, VmState};
use crate::storage::guest_memory::{GuestMemory, VmmMemory};
use crate::storage::overlay::{self, Ahead, BaseId, Overlay};
use crate::storage::snapshot::{
    parse_snapshot_config, snapshot_disk_dir, validate_new_snapshot_name, OverlayOf,
    SnapshotConfig, SnapshotKind, SnapshotManager, SNAPSHOT_MEMORY_FILE, SNAPSHOT_VMSTATE_FILE,
};
use crate::storage::validate_snapshot_name;

/// A snapshot's disks, each with its name in an overlay.
pub(crate) fn disks_of(config: &SnapshotConfig) -> Result<Vec<(String, PathBuf)>> {
    let extra = config.metadata.extra_disks.iter();
    let extra = extra.map(|disk| config.disk_path.with_file_name(&disk.filename));
    common::overlay_disks(config.disk_path.clone(), extra)
}

/// The context of an error from before a create touched the VM. `--stop` leaves that VM running.
#[derive(Debug)]
pub(crate) struct Untouched;

impl std::fmt::Display for Untouched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("nothing was saved, and the VM runs as before")
    }
}

/// Make `config` that of an overlay on `base` with `files`.
fn put_on(config: &mut SnapshotConfig, base: &SnapshotConfig, files: BTreeMap<String, String>) {
    config.overlay_of = Some(OverlayOf {
        generation: base.generation_id,
        files,
        on_disks: false,
    });
    config.parent_snapshot = None;
    config.disk_path = base.disk_path.clone();
    config.disk_extents = base.disk_extents;
    config.free_ranges = None;
}

/// Load the snapshot in `dir`, whose lock the caller holds, as the base of an overlay.
async fn load_base(dir: &Path) -> Result<SnapshotConfig> {
    let (snapshots, name) = dir
        .parent()
        .zip(dir.file_name().and_then(|name| name.to_str()))
        .context("a snapshot's directory has a name")?;
    let (base, _) = SnapshotManager::new(snapshots.to_path_buf())
        .load_snapshot_for_restore(name)
        .await
        .context("loading the snapshot that the overlay is on")?;
    ensure!(
        base.kind == SnapshotKind::Full && base.overlay_of.is_none(),
        "{name} has no whole memory of its own, so nothing can be an overlay on it"
    );
    Ok(base)
}

/// The files of an overlay with the packs `names`, without `config.json` and the inode tables.
fn files_of(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let parts = names
        .into_iter()
        .flat_map(|name| overlay::PARTS.map(|part| format!("{name}.{part}")));
    std::iter::once(SNAPSHOT_VMSTATE_FILE.to_string())
        .chain(parts)
        .collect()
}

/// The names that the memory has in an overlay with these `files`.
fn memory_names(files: &BTreeMap<String, String>) -> Vec<String> {
    let in_two = files.contains_key(&format!("{}.runs", overlay::AHEAD_NAME));
    let names: &[&str] = match in_two {
        true => &[overlay::AHEAD_NAME, overlay::SINCE_NAME],
        false => &[overlay::MEMORY_NAME],
    };
    names.iter().map(|name| name.to_string()).collect()
}

/// Make `new` a link to the overlay's `file` at `is`, or a copy where no link leads.
fn link_or_copy(file: &str, is: &Path, new: &Path) -> Result<()> {
    match std::fs::hard_link(is, new) {
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            info!(file, from = %is.display(), "copying a file of the overlay: it is on another \
                filesystem or btrfs subvolume, and no link leads there");
            std::fs::copy(is, new).with_context(|| format!("copying the overlay's {file}"))?;
        }
        linked => linked.with_context(|| format!("linking the overlay's {file}"))?,
    }
    Ok(())
}

fn digests(dir: &Path, files: Vec<String>) -> Result<BTreeMap<String, String>> {
    let digest = |file: String| {
        let digest = overlay::digest_of(&dir.join(&file))?;
        Ok((file, digest))
    };
    files.into_iter().map(digest).collect()
}

/// The directory of the snapshot whose disk is at `disk`.
pub(crate) fn snapshot_of(disk: &Path) -> Result<&Path> {
    disk.parent()
        .and_then(Path::parent)
        .context("a snapshot's disk has a directory")
}

/// What the state of a VM of the snapshot with this `config` says of the one that it is an overlay on.
pub(crate) fn base_of(config: &SnapshotConfig) -> Result<Option<OverlayBase>> {
    let Some(of) = &config.overlay_of else {
        return Ok(None);
    };
    let dir = snapshot_of(&config.disk_path)?;
    let name = dir.file_name().and_then(|name| name.to_str());
    Ok(Some(OverlayBase {
        of_overlay: config.generation_id,
        name: name.context("a snapshot's directory has a name")?.into(),
        generation: of.generation,
    }))
}

/// The directory of the snapshot that the one in `dir` is an overlay on, if it is one.
pub(crate) fn base_dir(dir: &Path) -> Option<PathBuf> {
    #[derive(serde::Deserialize)]
    struct Config {
        overlay_of: Option<OverlayOf>,
        disk_path: PathBuf,
    }
    let config = std::fs::read(dir.join("config.json")).ok()?;
    let config: Config = serde_json::from_slice(&config).ok()?;
    config.overlay_of?;
    snapshot_of(&config.disk_path).ok().map(Path::to_path_buf)
}

async fn shared(dir: &Path) -> Result<File> {
    common::acquire_snapshot_dir_lock(dir, false).await
}

/// The shared locks that a run holds: of the snapshot in `dir`, and of the one that it is an
/// overlay on. That keeps both as they are for as long as the VM's disks are made from them.
///
/// A create takes several of these locks too, in the order of their paths, and so does this: else
/// each could wait for the other. Only the locked `config.json` says which one the base is, so it
/// is read once more when the locks are there.
pub(crate) async fn lock_for_run(dir: &Path) -> Result<(File, Option<File>)> {
    loop {
        let base = base_dir(dir);
        let locks = match base.as_deref() {
            None => (shared(dir).await?, None),
            Some(base) if base < dir => {
                let of_base = shared(base).await?;
                (shared(dir).await?, Some(of_base))
            }
            Some(base) => (shared(dir).await?, Some(shared(base).await?)),
        };
        if base_dir(dir) == base {
            return Ok(locks);
        }
    }
}

/// Refuse the snapshot `name` with this `config` if it is an overlay and its base, which the caller
/// has locked, is not the generation that it was put on.
pub(crate) fn ensure_base(config: &SnapshotConfig, name: &str) -> Result<()> {
    let Some(of) = &config.overlay_of else {
        return Ok(());
    };
    let base = snapshot_of(&config.disk_path)?;
    ensure!(
        common::parent_generation_matches(base, Some(of.generation)),
        "{name} is only what changed in the snapshot {}, and that one was deleted or made again \
         since",
        base.display()
    );
    Ok(())
}

/// The root disk that a VM of the snapshot with this `config` gets, with the extra disks beside it.
/// After `snapshot import --throwaway` it is in the snapshot's own directory. `config.disk_path`
/// names the disk of the base then too, and only that says which snapshot the base is.
pub(crate) fn root_disk(config: &SnapshotConfig) -> Result<PathBuf> {
    if !config.overlay_of.as_ref().is_some_and(|of| of.on_disks) {
        return Ok(config.disk_path.clone());
    }
    let name = config.disk_path.file_name().context("a disk has a name")?;
    let dir = config.vmstate_path.parent();
    let dir = dir.context("a snapshot's state has a directory")?;
    Ok(snapshot_disk_dir(dir).join(name))
}

/// Take the disks of the snapshot `base` into `staging`, and put the overlay there on them.
fn take_disks(base: &SnapshotConfig, staging: &Path) -> Result<()> {
    let own = snapshot_disk_dir(staging);
    let (names, disks): (Vec<_>, Vec<_>) = disks_of(base)?.into_iter().unzip();
    crate::storage::disk::take_all(&disks, &own)?;
    for (name, was) in names.into_iter().zip(disks) {
        let started = Instant::now();
        let is = own.join(was.file_name().context("a disk has a name")?);
        let changed = overlay::put_disk(&is, staging, &name).with_context(|| {
            format!(
                "putting the overlay on the disk {name}, which {} does not have any more",
                base.name
            )
        })?;
        info!(disk = %name, ?changed, elapsed_ms = started.elapsed().as_millis() as u64,
            "the overlay is on the disk");
    }
    Ok(())
}

/// Refuse to save an overlay of `vm` as the snapshot in `dir` unless it can be one on the snapshot in
/// `parent`, which is the VM's `VmConfig::whole_snapshot` where that still is the same one.
pub(crate) async fn ensure_parent(vm: &VmState, parent: Option<&Path>, dir: &Path) -> Result<()> {
    ensure!(
        vm.config.hypervisor == crate::hypervisor::Backend::Firecracker,
        "--overlay needs a Firecracker VM"
    );
    let (name, _) = vm
        .config
        .whole_snapshot()
        .context("--overlay: the VM was made from no snapshot")?;
    let parent = parent.with_context(|| {
        format!(
            "--overlay: the snapshot {name}, which it would be on, was deleted or made again since \
             the VM was made from it"
        )
    })?;
    ensure!(
        parent != dir,
        "--overlay: {} is the snapshot that the overlay would be on, and it would replace it",
        dir.display()
    );
    if vm.config.base_of_its_overlay().is_some() {
        // Elsewhere a page that the VM does not have is not the base's.
        snapshot_prefault::held_memory(vm)
            .await
            .context("--overlay")?;
    }
    Ok(())
}

/// What `snapshot create --overlay` needs of the base, and the VM's memory. All that can refuse
/// the create refuses it here, while the VM still runs.
pub(crate) struct OverlaySave {
    base: SnapshotConfig,
    id: BaseId,
    memory: File,
    vmm: VmmMemory,
    /// The part that was written while the VM ran, and its files.
    ahead: Option<(Ahead, AheadFiles)>,
    /// Where Firecracker says where the VM's memory is.
    map: PathBuf,
}

impl OverlaySave {
    /// `base` is the directory of the snapshot that the VM of `config` was made from, whose lock
    /// the caller holds, and `staging` that of the new one.
    pub async fn prepare(
        client: &crate::firecracker::FirecrackerClient,
        base: &Path,
        ahead: Option<&Path>,
        config: &SnapshotConfig,
        staging: &Path,
    ) -> Result<Self> {
        let base = load_base(base).await?;
        let version = client.version().await?;
        ensure!(
            common::parse_firecracker_version(&version)?.mem_map,
            "--overlay: the VM's Firecracker ({version}) cannot say where the VM's memory is. It \
             is the one that its first snapshot was made on"
        );
        let (mib, hugepages) = (config.metadata.memory_mib, config.metadata.hugepages);
        let memory = bases_memory(client, &base, mib, hugepages).await?;
        let names = |config| -> Result<Vec<String>> {
            Ok(disks_of(config)?
                .into_iter()
                .map(|(name, _)| name)
                .collect())
        };
        for (name, disk) in disks_of(&base)? {
            // One that lacks pieces is there, and can be whole when it is compared.
            std::fs::metadata(&disk).with_context(|| {
                format!(
                    "--overlay: the snapshot {} does not have its disk {name} any more, so nobody \
                     can say what the VM changed on it ({})",
                    base.name,
                    disk.display()
                )
            })?;
        }
        let (had, has) = (names(&base)?, names(config)?);
        ensure!(
            had == has,
            "the snapshot {} has the disks {had:?} and the VM has {has:?}",
            base.name
        );
        let id = overlay::base_id(&base.vmstate_path)?;
        let pid = common::api_socket_peer_pid(client.socket_path())
            .await
            .context("finding the VM's Firecracker")?;
        let vmm = VmmMemory::open(pid).context("--overlay reads the VM's memory")?;
        let ahead = match ahead {
            None => None,
            Some(ahead) => {
                let (from, staging) = (ahead.to_owned(), staging.to_owned());
                let was = memory.try_clone().context("the base's memory")?;
                let taken =
                    tokio::task::spawn_blocking(move || take_ahead(&from, &staging, &was, &id));
                let taken = taken.await.context("the thread that reads --ahead ended")?;
                Some(taken.with_context(|| format!("--ahead {}", ahead.display()))?)
            }
        };
        Ok(Self {
            base,
            id,
            memory,
            vmm,
            ahead,
            map: staging.join("memory.map"),
        })
    }

    /// What Firecracker is asked to write the map of the memory to.
    pub fn map(&self) -> &Path {
        &self.map
    }

    /// Write the memory's part of the overlay to `staging`. The VM is paused, and its state is
    /// saved: saving a device can write to guest memory.
    ///
    /// `own` are the VM's own disks when it never runs again. Nothing writes to them any more, so
    /// what changed on them is read there, beside the memory, and no copy of them is needed.
    pub async fn memory(
        self,
        staging: &Path,
        own: Option<Vec<(String, PathBuf)>>,
    ) -> Result<OverlayDisks> {
        let staging = staging.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let Self {
                base,
                id,
                memory: was,
                vmm,
                ahead,
                map,
            } = self;
            let (ahead, files) = ahead.unzip();
            std::thread::scope(|scope| {
                let disks = own.map(|own| {
                    let (base, staging) = (&base, &staging);
                    scope.spawn(move || write_disks(base, &own, &id, staging))
                });
                let started = Instant::now();
                let memory = GuestMemory::open(vmm, &map)?;
                std::fs::remove_file(&map).context("removing the map of the VM's memory")?;
                let name = match ahead {
                    Some(_) => overlay::SINCE_NAME,
                    None => overlay::MEMORY_NAME,
                };
                let ahead = ahead.as_ref();
                let changed = overlay::write_memory(&was, &memory, &id, &staging, name, ahead)
                    .context("writing what changed in the VM's memory")?;
                info!(
                    base = %base.name,
                    ?changed,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "wrote what changed in the VM's memory"
                );
                let written = disks.is_some();
                if let Some(disks) = disks {
                    disks.join().map_err(|_| {
                        anyhow::anyhow!("the thread that compares the disks ended")
                    })??;
                }
                anyhow::Ok(written)
            })
            .map(|written| OverlayDisks {
                base,
                id,
                ahead: files,
                written,
            })
        })
        .await
        .context("the thread that saves the VM's memory ended")?
    }
}

/// The memory file of `base`, for a VM with `memory_mib` of memory whose Firecracker answers `client`. An
/// error where an overlay of that VM cannot be one on `base`.
async fn bases_memory(
    client: &crate::firecracker::FirecrackerClient,
    base: &SnapshotConfig,
    memory_mib: u32,
    hugepages: bool,
) -> Result<File> {
    ensure!(
        !client.memory_facts().await?.balloon,
        "--overlay: the VM has a balloon, and a page that it gave back would become the old one"
    );
    ensure!(!hugepages, "--overlay does not save a VM on huge pages");
    let bytes = u64::from(memory_mib) << 20;
    let memory = File::open(&base.memory_path)
        .with_context(|| format!("opening {}", base.memory_path.display()))?;
    let has = memory.metadata()?.len();
    ensure!(
        has == bytes,
        "the snapshot {} has {has} bytes of memory and the VM {bytes}",
        base.name
    );
    Ok(memory)
}

/// The files that `snapshot overlay-ahead` writes.
fn ahead_files() -> [String; 3] {
    overlay::PARTS.map(|part| format!("{}.{part}", overlay::AHEAD_NAME))
}

/// The files that `snapshot overlay-ahead` wrote, as [`take_ahead`] read them.
#[derive(Debug)]
struct AheadFiles {
    /// Where they are, and which files they are there. None when the staging directory has them already.
    from: Option<(PathBuf, [u64; 3])>,
    digests: BTreeMap<String, String>,
}

impl AheadFiles {
    /// Give `staging` the files, if it does not have them, and say their digests.
    fn put(self, staging: &Path) -> Result<BTreeMap<String, String>> {
        if let Some((from, inodes)) = self.from {
            for (file, inode) in ahead_files().iter().zip(inodes) {
                let new = staging.join(file);
                link_or_copy(file, &from.join(file), &new)?;
                ensure!(
                    std::fs::metadata(&new)?.ino() == inode,
                    "{} is another file than the one that was read",
                    from.join(file).display()
                );
            }
        }
        Ok(self.digests)
    }
}

/// Read the files of `snapshot overlay-ahead` in `from`, for an overlay in `staging`. They are copied
/// there now if they are on another filesystem. A link comes later ([`AheadFiles::put`]): on btrfs a
/// flush of any file in a directory with a new link waits until the linked file is on the disk, and
/// Firecracker flushes the VM's state there while the VM is paused.
fn take_ahead(
    from: &Path,
    staging: &Path,
    base: &File,
    id: &BaseId,
) -> Result<(Ahead, AheadFiles)> {
    let started = Instant::now();
    let here = from.metadata()?.dev() == staging.metadata()?.dev();
    let read = if here { from } else { staging };
    let mut inodes = [0; 3];
    for (file, inode) in ahead_files().iter().zip(&mut inodes) {
        if !here {
            link_or_copy(file, &from.join(file), &staging.join(file))?;
        }
        let path = read.join(file);
        let found = path
            .metadata()
            .with_context(|| format!("finding {}", path.display()))?;
        *inode = found.ino();
    }
    let digests = digests(read, ahead_files().into())?;
    let ahead = Ahead::open(read, base, id)?;
    info!(
        changed = ?ahead.changed(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "read what was written of the VM's memory while it ran"
    );
    let from = here.then(|| (from.to_owned(), inodes));
    Ok((ahead, AheadFiles { from, digests }))
}

/// Write to a directory what a VM has changed by now in its base's memory, while it runs
/// (`snapshot overlay-ahead`).
pub(crate) async fn ahead(args: crate::cli::SnapshotOverlayAheadArgs) -> Result<()> {
    let states = crate::state::StateManager::new(crate::paths::state_dir());
    let vm = match (&args.name, args.pid) {
        (Some(name), _) => states.load_state_by_name(name).await?,
        (None, Some(pid)) => states.load_state_by_pid(pid).await?,
        (None, None) => bail!("either a name or --pid is needed"),
    };
    let (name, generation) = vm
        .config
        .whole_snapshot()
        .context("the VM was made from no snapshot, so there is none that it changed")?;
    validate_snapshot_name(name)?;
    let parent = crate::paths::snapshot_dir().join(name);
    let _lock = shared(&parent).await?;
    let same = common::parent_generation_matches(&parent, generation);
    ensure_parent(&vm, same.then_some(&*parent), &args.dir).await?;
    let base = load_base(&parent).await?;
    let client =
        crate::firecracker::FirecrackerClient::new(vm.vm_runtime_dir().join("firecracker.sock"))?;
    let (mib, hugepages) = (vm.config.memory_mib, vm.config.hugepages);
    let was = bases_memory(&client, &base, mib, hugepages).await?;
    let pid = common::api_socket_peer_pid(client.socket_path())
        .await
        .context("finding the VM's Firecracker")?;
    let vmm = VmmMemory::open(pid).context("reading the VM's memory")?;
    let held = snapshot_prefault::held_memory(&vm).await.ok();
    let id = overlay::base_id(&base.vmstate_path)?;
    let dir = args.dir;
    tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let memory = match held {
            Some((_, map)) => GuestMemory::open(vmm, &map),
            None => GuestMemory::of_file(vmm, pid, &base.memory_path, was.metadata()?.len()),
        }
        .context("finding the VM's memory, which is neither held memory nor its snapshot's file")?;
        crate::paths::ensure_dir(&dir).with_context(|| format!("making {}", dir.display()))?;
        for file in ahead_files() {
            ensure!(!dir.join(&file).exists(), "{} has a {file}", dir.display());
        }
        let changed = overlay::write_memory(&was, &memory, &id, &dir, overlay::AHEAD_NAME, None);
        let changed = changed.inspect_err(|_| {
            for file in ahead_files() {
                let _ = std::fs::remove_file(dir.join(file));
            }
        })?;
        info!(
            base = %base.name,
            ?changed,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "wrote what the VM has changed by now in its memory"
        );
        Ok(())
    })
    .await
    .context("the thread that reads the VM's memory ended")?
}

/// Write to `staging` what changed on each of the disks `now`, which are those of `base`.
fn write_disks(
    base: &SnapshotConfig,
    now: &[(String, PathBuf)],
    id: &BaseId,
    staging: &Path,
) -> Result<()> {
    for (name, was) in disks_of(base)? {
        let is = now.iter().find(|(of, _)| *of == name);
        let (_, is) = is.with_context(|| format!("the VM has no disk {name}"))?;
        let started = Instant::now();
        let changed = overlay::write_disk(&was, is, id, staging, &name)
            .with_context(|| format!("writing what changed on the disk {name}"))?;
        info!(disk = %name, ?changed, elapsed_ms = started.elapsed().as_millis() as u64,
            "wrote what changed on the VM's disk");
    }
    Ok(())
}

/// What is left of the save once the VM may run again.
pub(crate) struct OverlayDisks {
    base: SnapshotConfig,
    id: BaseId,
    /// The memory's files that were written while the VM ran.
    ahead: Option<AheadFiles>,
    /// Whether the disks' part is written. It is when they were read where the VM has them.
    written: bool,
}

impl OverlayDisks {
    /// Write the disks' part of the overlay to `staging`, unless it is there, from the copies of the
    /// VM's disks in it, and remove those. Then make `config` that of an overlay. `tables` are the
    /// files that the caller adds to those in `staging`. Without `sync` nothing is flushed.
    pub async fn finish(
        self,
        staging: &Path,
        config: &mut SnapshotConfig,
        tables: &[(String, Vec<u8>)],
        sync: bool,
    ) -> Result<()> {
        let of_vm = snapshot_disk_dir(staging);
        let Self {
            base,
            id,
            ahead,
            written,
        } = self;
        let (dir, copies) = (staging.to_path_buf(), of_vm.clone());
        let (base, mut files) = tokio::task::spawn_blocking(move || {
            let disks = disks_of(&base)?;
            if !written {
                let copies = disks.iter().map(|(name, was)| {
                    let file = was.file_name().context("a disk has a name")?;
                    Ok((name.clone(), copies.join(file)))
                });
                write_disks(&base, &copies.collect::<Result<Vec<_>>>()?, &id, &dir)?;
            }
            let started = Instant::now();
            let ahead = ahead.map(|files| files.put(&dir)).transpose()?;
            if sync {
                super::podman::sync_generation(&dir).context("syncing the overlay")?;
            }
            let synced = started.elapsed();
            let names = disks.into_iter().map(|(name, _)| name);
            let memory = match ahead {
                Some(_) => overlay::SINCE_NAME,
                None => overlay::MEMORY_NAME,
            };
            let files = files_of(std::iter::once(memory.to_string()).chain(names));
            let mut files = digests(&dir, files)?;
            files.extend(ahead.into_iter().flatten());
            info!(
                sync,
                sync_ms = synced.as_millis() as u64,
                digest_ms = (started.elapsed() - synced).as_millis() as u64,
                "flushed and digested the overlay"
            );
            anyhow::Ok((base, files))
        })
        .await
        .context("the thread that compares the disks ended")??;
        for (name, bytes) in tables {
            files.insert(name.clone(), overlay::digest(bytes)?);
        }
        if !written {
            crate::storage::disk::remove_snapshot_dir(&of_vm)
                .await
                .context("removing the copy of the VM's disks")?;
        }
        put_on(config, &base, files);
        Ok(())
    }
}

/// How `snapshot import --overlay` installs an overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Install {
    /// Copy its files and sync them.
    Durable,
    /// Link its files and sync nothing.
    Linked,
    /// Link its files, sync nothing, and put it on the base's disks, which the base then does
    /// not have any more.
    Throwaway,
}

/// Install the overlay in `from` as the snapshot `tag` on the snapshot `on`
/// (`snapshot import --overlay`). `from` has the files that `snapshot create --overlay` wrote and
/// may have others.
pub(crate) async fn import(from: &Path, on: &str, tag: &str, how: Install) -> Result<()> {
    crate::reclaim::reclaim_abandoned().await;
    install(
        &crate::paths::data_dir(),
        &crate::paths::snapshot_dir(),
        from,
        on,
        tag,
        how,
    )
    .await?;
    info!(snapshot = %tag, base = %on, "imported the overlay");
    Ok(())
}

async fn install(
    data: &Path,
    snapshots: &Path,
    from: &Path,
    on: &str,
    tag: &str,
    how: Install,
) -> Result<()> {
    let (linked, throwaway) = (how != Install::Durable, how == Install::Throwaway);
    validate_snapshot_name(on)?;
    validate_new_snapshot_name(tag)?;
    let (dir, base) = (snapshots.join(tag), snapshots.join(on));
    let lock = match throwaway {
        true => common::ParentLock::Exclusive,
        false => common::ParentLock::Shared,
    };
    let _locks = common::acquire_snapshot_create_generation_locks(&dir, Some(&base), lock).await?;
    ensure!(
        std::fs::symlink_metadata(&dir).is_err(),
        "snapshot '{tag}' exists on this host ({}); delete it to import the overlay",
        dir.display()
    );
    let base = load_base(&base).await?;
    let json = from.join("config.json");
    let json = std::fs::read(&json).with_context(|| format!("reading {}", json.display()))?;
    let mut config = parse_snapshot_config(tag, &json)?;
    crate::guest_protocols::check(tag, &config)?;
    ensure_goes_with(&config, &base)?;

    let staging = common::snapshot_sibling(&dir, "creating");
    let owners = crate::reclaim::owner_dir_in(data)?;
    let _staging = common::record_snapshot_staging_in(&owners, &dir)?;
    crate::storage::disk::clear_staging(&staging).await?;
    if linked {
        // No link leads from one btrfs subvolume to another.
        crate::paths::ensure_dir_async(&staging)
            .await
            .map_err(Into::into)
    } else {
        crate::storage::disk::create_dir_or_subvolume(&staging).await
    }
    .context("creating the staging directory")?;
    config.name = tag.to_string();
    config.generation_id = uuid::Uuid::new_v4();
    config.memory_path = dir.join(SNAPSHOT_MEMORY_FILE);
    config.vmstate_path = dir.join(SNAPSHOT_VMSTATE_FILE);
    // Its images are the base's, whose identities here are not those of the other host.
    config.metadata.pmem_devices = base.metadata.pmem_devices.clone();
    let saved = config.overlay_of.take().context("checked before")?.files;
    put_on(&mut config, &base, saved);
    let installed = {
        let (from, staging, root) = (from.to_owned(), staging.clone(), snapshots.to_owned());
        let tag = tag.to_string();
        tokio::task::spawn_blocking(move || {
            let (started, mut config) = (Instant::now(), config);
            put_files(&from, &staging, &config, &base, linked)?;
            let checked = started.elapsed();
            if throwaway {
                take_disks(&base, &staging)?;
                let of = config.overlay_of.as_mut().context("set before")?;
                of.on_disks = true;
            }
            let json = serde_json::to_vec_pretty(&config).context("serializing the config")?;
            std::fs::write(staging.join("config.json"), json).context("writing the config")?;
            if linked {
                super::snapshot_import::put_in_place(&root, &staging, &dir, &tag)?;
            } else {
                super::podman::sync_generation(&staging).context("syncing the staged overlay")?;
                super::snapshot_import::publish(&root, &staging, &dir, &tag)?;
            }
            info!(
                ?how,
                files_ms = checked.as_millis() as u64,
                installed_ms = (started.elapsed() - checked).as_millis() as u64,
                "the overlay's files are in place and checked, and then installed"
            );
            anyhow::Ok(())
        })
        .await
        .context("the thread that installs the overlay ended")
        .and_then(|installed| installed)
    };
    if installed.is_err() {
        // The next launch removes what is left if this fails.
        let _ = crate::storage::disk::remove_snapshot_dir(&staging).await;
    }
    installed
}

/// Copy the overlay's files from `from` to `staging`, or `link` those that can be, and check that they are
/// those that were saved with its `config`, on `base`.
fn put_files(
    from: &Path,
    staging: &Path,
    config: &SnapshotConfig,
    base: &SnapshotConfig,
    link: bool,
) -> Result<()> {
    let saved = config.overlay_of.as_ref().context("checked before")?;
    let of_memory = memory_names(&saved.files);
    let disks = disks_of(base)?.into_iter().map(|(name, _)| name);
    let names: Vec<_> = of_memory.iter().cloned().chain(disks).collect();
    let volumes = config.metadata.volumes.iter();
    let mut files = files_of(names.clone());
    files.extend(volumes.map(|volume| crate::volume::inode_table_file_name(volume.vsock_port)));
    for file in &files {
        let (is, new) = (from.join(file), staging.join(file));
        if link {
            // A copy on btrfs shares the blocks, and first waits until they are written.
            link_or_copy(file, &is, &new)?;
            continue;
        }
        std::fs::copy(is, new).with_context(|| format!("copying the overlay's {file}"))?;
    }
    for (file, digest) in digests(staging, files)? {
        ensure!(
            saved.files.get(&file) == Some(&digest),
            "the overlay's {file} is not the one that was saved with its config.json: it is \
             damaged, or it is of another save"
        );
    }
    let id = overlay::base_id(&base.vmstate_path)?;
    for name in names {
        let overlay = Overlay::open(staging, &name)?;
        ensure!(
            overlay.base == id,
            "the overlay's {name} was made on a snapshot whose {SNAPSHOT_VMSTATE_FILE} has the \
             SHA-256 {}, and that of {} has {}",
            hex::encode(overlay.base),
            base.name,
            hex::encode(id)
        );
        ensure!(
            !of_memory.contains(&name)
                || overlay.image_len() == u64::from(config.metadata.memory_mib) << 20,
            "the overlay's memory has {} bytes, and its VM has {} MiB",
            overlay.image_len(),
            config.metadata.memory_mib
        );
    }
    Ok(())
}

/// Refuse the overlay with this `config` where something that it was saved with is not what the
/// base has here.
fn ensure_goes_with(config: &SnapshotConfig, base: &SnapshotConfig) -> Result<()> {
    ensure!(
        config.overlay_of.is_some() && config.kind == SnapshotKind::Full,
        "the config.json is not of a snapshot that `snapshot create --overlay` made"
    );
    // The VM's state has paths under the data directory of the host it was saved on.
    ensure!(
        config.memory_path.parent().and_then(Path::parent)
            == base.memory_path.parent().and_then(Path::parent),
        "the overlay was saved under {}, and this host's snapshots are elsewhere ({})",
        config.memory_path.display(),
        base.memory_path.display()
    );
    let (is, was) = (&config.metadata, &base.metadata);
    let disks = |of: &crate::storage::snapshot::SnapshotMetadata| -> Vec<String> {
        let disks = of.extra_disks.iter().map(|disk| disk.filename.clone());
        let images = of.pmem_devices.iter();
        disks
            .chain(images.map(|image| image.path.clone()))
            .collect()
    };
    for (what, same) in [
        ("the memory's size", is.memory_mib == was.memory_mib),
        ("the hypervisor", is.hypervisor == was.hypervisor),
        ("the Firecracker", is.firecracker_bin == was.firecracker_bin),
        (
            "the kernel profile",
            is.kernel_profile == was.kernel_profile,
        ),
        (
            "the image disk",
            is.image_disk_path == was.image_disk_path
                && is.image_disk_identity == was.image_disk_identity
                && is.image_disk_pmem == was.image_disk_pmem,
        ),
        ("the disks", disks(is) == disks(was)),
    ] {
        if !same {
            bail!(
                "{what} of the overlay's VM and of the snapshot {} differ",
                base.name
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::disk::btrfs_tempdir;
    use std::os::unix::fs::FileExt;

    const PAGE: usize = 4096;

    /// The config of a snapshot in `dir`, whose files are there or are not.
    fn config(dir: &Path) -> SnapshotConfig {
        use crate::storage::snapshot::{
            SNAPSHOT_CONTAINER_START_VERSION, SNAPSHOT_NETWORK_BOUNDARY_VERSION,
        };
        serde_json::from_value(serde_json::json!({
            "name": dir.file_name().unwrap().to_str(),
            "vm_id": "vm",
            "generation_id": uuid::Uuid::new_v4(),
            "network_boundary_version": SNAPSHOT_NETWORK_BOUNDARY_VERSION,
            "container_start_version": SNAPSHOT_CONTAINER_START_VERSION,
            "guest_protocols": crate::guest_protocols::ours(),
            "source_vsock_socket_path": "/source/vsock.sock",
            "memory_path": dir.join("memory.bin"),
            "vmstate_path": dir.join("vmstate.bin"),
            "disk_path": dir.join("disk/disk.raw"),
            "created_at": "2026-12-19T00:00:00Z",
            "snapshot_type": "User",
            "kind": "Full",
            "metadata": {
                "image": "alpine",
                "vcpu": 1,
                "memory_mib": 1,
                "firecracker_bin": "/fc/one",
                "network_config": {"tap_device": "tap", "guest_mac": "00:00:00:00:00:00"}
            }
        }))
        .unwrap()
    }

    fn put(dir: &Path, config: &SnapshotConfig) {
        std::fs::write(dir.join("config.json"), serde_json::to_vec(config).unwrap()).unwrap();
    }

    fn base(snapshots: &Path, name: &str) -> SnapshotConfig {
        let dir = snapshots.join(name);
        std::fs::create_dir_all(dir.join("disk")).unwrap();
        let config = config(&dir);
        put(&dir, &config);
        std::fs::write(&config.vmstate_path, name).unwrap();
        std::fs::write(&config.memory_path, vec![1; 1 << 20]).unwrap();
        std::fs::write(&config.disk_path, vec![1; 1 << 20]).unwrap();
        config
    }

    /// What `snapshot create --overlay` leaves of a clone of `base`, in `to`.
    fn saved(base: &SnapshotConfig, to: &Path) -> SnapshotConfig {
        std::fs::create_dir_all(to).unwrap();
        let id = overlay::base_id(&base.vmstate_path).unwrap();
        let changed = |of: &Path, name: &str| {
            let copy = to.join("copy");
            crate::storage::disk::reflink_file(of, &copy).unwrap();
            let file = File::options().read(true).write(true).open(&copy).unwrap();
            file.write_all_at(&[2; PAGE], PAGE as u64).unwrap();
            file.write_all_at(&[0; PAGE], 9 * PAGE as u64).unwrap();
            let all = [(0, 1 << 20)];
            let was = File::open(of).unwrap();
            overlay::write(&was, &file, 1 << 20, &all, &id, to, name).unwrap();
            std::fs::remove_file(copy).unwrap();
        };
        changed(&base.memory_path, "memory");
        changed(&base.disk_path, "disk");
        std::fs::write(to.join("vmstate.bin"), "the clone's").unwrap();
        // Something else that whoever sends the overlay keeps beside it.
        std::fs::write(to.join("vm.json"), "{}").unwrap();
        let mut config = config(&base.memory_path.parent().unwrap().with_file_name("saved"));
        let names = ["memory", "disk"].map(String::from);
        put_on(&mut config, base, digests(to, files_of(names)).unwrap());
        put(to, &config);
        config
    }

    #[tokio::test]
    async fn an_overlay_is_installed_on_its_own_base_only() {
        let tmp = btrfs_tempdir();
        let snapshots = tmp.path().join("snapshots");
        let (one, _other) = (base(&snapshots, "one"), base(&snapshots, "other"));
        let from = tmp.path().join("from");
        let config = saved(&one, &from);
        // The base was imported again on this host.
        let here = SnapshotConfig {
            generation_id: uuid::Uuid::new_v4(),
            ..one.clone()
        };
        put(&snapshots.join("one"), &here);
        let install = async |on: &str, tag: &str| {
            let installed = install(tmp.path(), &snapshots, &from, on, tag, Install::Durable).await;
            installed.map_err(|error| format!("{error:#}"))
        };
        let refused = install("other", "new").await.unwrap_err();
        assert!(
            refused.contains("was made on a snapshot whose"),
            "{refused}"
        );
        for (edit, says) in [
            (
                (|it| it.metadata.firecracker_bin = Some("/fc/two".into()))
                    as fn(&mut SnapshotConfig),
                "the Firecracker of the overlay's VM",
            ),
            (|it| it.metadata.memory_mib = 2, "the memory's size"),
            (|it| it.overlay_of = None, "is not of a snapshot that"),
            (
                |it| it.memory_path = "/elsewhere/snapshots/saved/memory.bin".into(),
                "are elsewhere",
            ),
        ] {
            let mut edited = config.clone();
            edit(&mut edited);
            put(&from, &edited);
            let refused = install("one", "new").await.unwrap_err();
            assert!(refused.contains(says), "{says}: {refused}");
        }
        put(&from, &config);
        // A list that lost its last run still is a list, and one of another save is whole.
        let zeros = std::fs::read(from.join("memory.zero")).unwrap();
        for wrong in [&zeros[..zeros.len() - 16], &[&zeros[..], &[0; 16]].concat()] {
            std::fs::write(from.join("memory.zero"), wrong).unwrap();
            let refused = install("one", "new").await.unwrap_err();
            assert!(
                refused.contains("memory.zero is not the one that was saved"),
                "{refused}"
            );
        }
        std::fs::write(from.join("memory.zero"), &zeros).unwrap();
        let names = || {
            let entries = std::fs::read_dir(&snapshots).unwrap();
            // The locks of the snapshots are files, and stay.
            let dirs = entries.map(Result::unwrap).filter(|it| it.path().is_dir());
            let mut names: Vec<_> = dirs
                .map(|it| it.file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        assert_eq!(names(), ["one", "other"], "a refused import left something");

        install("one", "new").await.unwrap();
        let (new, _) = SnapshotManager::new(snapshots.clone())
            .load_snapshot_for_restore("new")
            .await
            .unwrap();
        let of = OverlayOf {
            generation: here.generation_id,
            ..config.overlay_of.clone().unwrap()
        };
        assert_eq!(new.overlay_of, Some(of));
        assert_ne!(new.generation_id, config.generation_id);
        assert_eq!(new.disk_path, one.disk_path);
        assert_eq!(new.memory_path, snapshots.join("new/memory.bin"));
        assert!(!snapshots.join("new/vm.json").exists());
        ensure_base(&new, "new").unwrap();
        let refused = install("one", "new").await.unwrap_err();
        assert!(refused.contains("exists on this host"), "{refused}");
        let refused = install("new", "newer").await.unwrap_err();
        assert!(refused.contains("no whole memory of its own"), "{refused}");
        // Imported once more, the base is another generation.
        put(&snapshots.join("one"), &one);
        let refused = ensure_base(&new, "new").unwrap_err().to_string();
        assert!(refused.contains("was deleted or made again"), "{refused}");
        // A file that did not arrive.
        std::fs::remove_file(from.join("disk.zero")).unwrap();
        let refused = install("one", "newest").await.unwrap_err();
        assert!(
            refused.contains("copying the overlay's disk.zero"),
            "{refused}"
        );
    }

    /// The first part of the memory arrives while the VM runs on the other host, and the import takes both
    /// or none: with one of them alone the VM would have old pages.
    #[tokio::test]
    async fn an_overlay_whose_memory_is_in_two_parts_is_installed_whole() {
        let tmp = btrfs_tempdir();
        let snapshots = tmp.path().join("snapshots");
        let one = base(&snapshots, "one");
        let from = tmp.path().join("from");
        let mut config = saved(&one, &from);
        for part in overlay::PARTS {
            let memory = |name: &str| from.join(format!("{name}.{part}"));
            std::fs::copy(memory("memory"), memory(overlay::SINCE_NAME)).unwrap();
            std::fs::rename(memory("memory"), memory(overlay::AHEAD_NAME)).unwrap();
        }
        let names = [overlay::AHEAD_NAME, overlay::SINCE_NAME, "disk"].map(String::from);
        put_on(&mut config, &one, digests(&from, files_of(names)).unwrap());
        put(&from, &config);
        let install = async || {
            let how = Install::Linked;
            let installed = install(tmp.path(), &snapshots, &from, "one", "new", how).await;
            installed.map_err(|error| format!("{error:#}"))
        };
        for file in [
            "memory-ahead.runs",
            "memory-ahead.pack",
            "memory-since.zero",
        ] {
            let aside = tmp.path().join("aside");
            std::fs::rename(from.join(file), &aside).unwrap();
            let refused = install().await.unwrap_err();
            assert!(refused.contains(file), "{refused}");
            std::fs::rename(&aside, from.join(file)).unwrap();
        }
        install().await.unwrap();
        overlay::MemoryOverlay::open(&snapshots.join("new")).unwrap();
    }

    /// A copy on btrfs waits until the blocks it shares are written, and that can be after all else
    /// that the disk still has to do. A machine that is thrown away gets the files themselves.
    #[tokio::test]
    async fn a_linked_import_links_the_files_and_still_checks_them() {
        let tmp = btrfs_tempdir();
        let snapshots = tmp.path().join("snapshots");
        let one = base(&snapshots, "one");
        let from = tmp.path().join("from");
        let config = saved(&one, &from);
        let zeros = std::fs::read(from.join("memory.zero")).unwrap();
        std::fs::write(from.join("memory.zero"), [&zeros[..], &[0; 16]].concat()).unwrap();
        let refused = install(
            tmp.path(),
            &snapshots,
            &from,
            "one",
            "new",
            Install::Throwaway,
        )
        .await;
        let refused = format!("{:#}", refused.unwrap_err());
        assert!(
            refused.contains("memory.zero is not the one that was saved"),
            "{refused}"
        );
        // What a refused import linked is gone, and the file is still there.
        assert!(!snapshots.join("new.creating").exists());
        std::fs::write(from.join("memory.zero"), &zeros).unwrap();

        // The overlay that takes the base's disks comes last.
        for (tag, how) in [
            ("copy", Install::Durable),
            ("linked", Install::Linked),
            ("beside", Install::Linked),
            ("new", Install::Throwaway),
        ] {
            let throwaway = how == Install::Throwaway;
            install(tmp.path(), &snapshots, &from, "one", tag, how)
                .await
                .unwrap();
            assert_eq!(one.disk_path.exists(), !throwaway, "{tag}");
            for file in config.overlay_of.as_ref().unwrap().files.keys() {
                let (was, is) = (from.join(file), snapshots.join(tag).join(file));
                let inode = |path: &Path| std::fs::metadata(path).unwrap().ino();
                assert_eq!(
                    inode(&was) == inode(&is),
                    how != Install::Durable,
                    "{tag}: {file}"
                );
                assert_eq!(std::fs::read(was).unwrap(), std::fs::read(is).unwrap());
            }
            let manager = SnapshotManager::new(snapshots.clone());
            let (new, _) = manager.load_snapshot_for_restore(tag).await.unwrap();
            ensure_base(&new, tag).unwrap();
            assert_eq!(new.overlay_of.as_ref().unwrap().on_disks, throwaway);
            assert_eq!(new.disk_path, one.disk_path, "it still names its base");
            let disk = root_disk(&new).unwrap();
            assert_eq!(disk != one.disk_path, throwaway);
        }
    }

    /// `snapshot create --overlay` leaves its files in a btrfs subvolume, and no link leads out of
    /// one.
    #[tokio::test]
    async fn a_throwaway_import_copies_the_files_that_it_cannot_link() {
        let tmp = btrfs_tempdir();
        let snapshots = tmp.path().join("snapshots");
        let one = base(&snapshots, "one");
        let from = tmp.path().join("from");
        crate::storage::disk::create_dir_or_subvolume(&from)
            .await
            .unwrap();
        assert!(crate::storage::disk::is_btrfs_subvolume(&from));
        let config = saved(&one, &from);
        install(
            tmp.path(),
            &snapshots,
            &from,
            "one",
            "new",
            Install::Throwaway,
        )
        .await
        .unwrap();
        for file in config.overlay_of.as_ref().unwrap().files.keys() {
            let (was, is) = (from.join(file), snapshots.join("new").join(file));
            assert_eq!(std::fs::read(was).unwrap(), std::fs::read(is).unwrap());
        }
    }

    /// The base has no disks after the import, and its list of pages is still where it was.
    #[tokio::test]
    async fn a_vm_of_a_throwaway_import_has_the_bases_list_of_pages() {
        use crate::storage::prefault_list;
        let tmp = btrfs_tempdir();
        let snapshots = tmp.path().join("snapshots");
        let one = base(&snapshots, "one");
        let list = snapshots.join("one").join(prefault_list::FILE);
        let mut bytes = prefault_list::list_of(&[(0, PAGE as u64)]);
        bytes[8..40].copy_from_slice(&overlay::base_id(&one.vmstate_path).unwrap());
        std::fs::write(&list, bytes).unwrap();
        let from = tmp.path().join("from");
        saved(&one, &from);
        install(
            tmp.path(),
            &snapshots,
            &from,
            "one",
            "new",
            Install::Throwaway,
        )
        .await
        .unwrap();
        let manager = SnapshotManager::new(snapshots.clone());
        let (new, _) = manager.load_snapshot_for_restore("new").await.unwrap();
        let disk = root_disk(&new).unwrap();
        assert_eq!(disk, snapshots.join("new/disk/disk.raw"));
        let found = crate::commands::snapshot_prefault::list_for(&new, false);
        assert_eq!(found, Some(list));
    }

    /// The base's disk with the overlay on it is the new snapshot's, so its VM waits for neither.
    /// The base has none after that, and a VM of it would find the pages of another one.
    #[tokio::test]
    async fn a_throwaway_import_takes_the_bases_disk_and_puts_the_overlay_on_it() {
        use crate::storage::arrival::{is_incomplete, table_of, PRESENT};
        // Which of the snapshot's directory and the directory of its disks are btrfs subvolumes: a
        // rename out of one fails unless it moves a subvolume.
        for (of_snapshot, of_disks, arriving) in [
            (false, false, true),
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, false),
        ] {
            let tmp = btrfs_tempdir();
            let snapshots = tmp.path().join("snapshots");
            let dir = snapshots.join("one");
            std::fs::create_dir(&snapshots).unwrap();
            for (path, subvolume) in [(&dir, of_snapshot), (&dir.join("disk"), of_disks)] {
                if subvolume {
                    let made = crate::storage::disk::create_dir_or_subvolume(path).await;
                    made.unwrap();
                    assert!(crate::storage::disk::is_btrfs_subvolume(path));
                } else {
                    std::fs::create_dir(path).unwrap();
                }
            }
            let one = base(&snapshots, "one");
            let from = tmp.path().join("from");
            saved(&one, &from);
            if arriving {
                // The first of two pieces is there. The overlay writes into no other.
                let words = [1 << 19, PRESENT, 0].map(u32::to_ne_bytes);
                std::fs::write(table_of(&one.disk_path), words.concat()).unwrap();
            }
            install(
                tmp.path(),
                &snapshots,
                &from,
                "one",
                "new",
                Install::Throwaway,
            )
            .await
            .unwrap();
            let manager = SnapshotManager::new(snapshots.clone());
            let (new, _) = manager.load_snapshot_for_restore("new").await.unwrap();
            let disk = root_disk(&new).unwrap();
            let mut expected = vec![1; 1 << 20];
            expected[PAGE..2 * PAGE].fill(2);
            expected[9 * PAGE..10 * PAGE].fill(0);
            assert!(std::fs::read(&disk).unwrap() == expected);
            assert_eq!(is_incomplete(&disk).unwrap(), arriving);
            assert!(!one.disk_path.exists() && !table_of(&one.disk_path).exists());
            let vm = tmp.path().join("vm.raw");
            let refused = crate::storage::disk::take_if_arriving(&one.disk_path, &vm);
            let refused = format!("{:#}", refused.unwrap_err());
            assert!(refused.contains("has no disk for another"), "{refused}");
        }
    }

    /// A create that consumes a parent has the parent's lock and waits for its tag's, in the order
    /// of their paths. A run of an overlay that waits for the base must not hold its own meanwhile.
    #[tokio::test]
    async fn a_run_waits_for_its_base_without_the_overlays_lock() {
        let tmp = btrfs_tempdir();
        let one = base(tmp.path(), "a-base");
        let mut config = config(&tmp.path().join("overlay"));
        put_on(&mut config, &one, BTreeMap::new());
        let dir = tmp.path().join("overlay");
        std::fs::create_dir(&dir).unwrap();
        put(&dir, &config);
        let of_base = tmp.path().join("a-base");
        let held = common::acquire_snapshot_dir_lock(&of_base, true).await;
        let run = tokio::spawn({
            let dir = dir.clone();
            async move { lock_for_run(&dir).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!run.is_finished(), "the base is locked");
        let create = common::acquire_snapshot_dir_lock(&dir, true);
        let create = tokio::time::timeout(std::time::Duration::from_secs(5), create);
        drop(create.await.expect("the run holds the lock").unwrap());
        drop(held.unwrap());
        assert!(run.await.unwrap().unwrap().1.is_some());
    }
}
