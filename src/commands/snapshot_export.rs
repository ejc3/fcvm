//! `fcvm snapshot export <tag>`: one snapshot written as an archive
//! (`storage::snapshot_archive`) to a file or to stdout.
//!
//! The archive carries the snapshot's directory: every regular file under it by its path
//! relative to the directory, `config.json` byte for byte. Lock files and temporaries stay
//! behind (names ending in `.lock` or `.tmp`, which covers the working-set sidecar's
//! `.lock` and `.<uuid>.tmp`), and so do the working sets serves recorded for one workload
//! (`memory.bin.working-set@NAME`, `snapshot serve --working-set-key`). The memory image is
//! read from `config.memory_path`, which `snapshot create --memory-dir` makes a link to a
//! file outside the directory, and is
//! always the entry `snapshot/memory.bin`; the export fails when that path and the
//! directory's `memory.bin` are not the same file.
//!
//! After the directory's files come the external files, `external/<n>`, which
//! `manifest.externals` describes in the same order: the image disk the snapshot attaches
//! and the pmem store entry of each of its pmem devices, each once. The manifest is written
//! before any of them is read, so what it says of a file's bytes is what the snapshot's
//! config already records: the image disk identity (the SHA-256 of its bytes, where the
//! snapshot recorded one) and a pmem entry's name. No external file is read to write the
//! manifest.
//!
//! - Where the snapshot recorded an identity for the image disk (an overlay storage image
//!   has one, a Docker archive disk has none), a thread computes the disk's SHA-256 from the
//!   start of the export on, and the export fails unless it is the recorded identity: the
//!   disk at that path is then another build than the one the snapshot's container was
//!   provisioned against. It fails too if that thread read other bytes than were streamed. By
//!   then the disk is in the archive, which gets no trailer, so no reader accepts it. An
//!   identity that is not `sha256:` and 64 lowercase hex digits is refused before anything is
//!   written.
//! - After that, the disk's digests are kept (`storage::sent_disk`), and an export that is asked to
//!   (`--without-image-disk`) leaves the disk's data out of the stream instead of reading it again.
//!   The stream is an archive once the reader has put the data back, and it then has every byte
//!   that a whole export writes. If anything about the disk is not as it was, the export fails
//!   before its first byte.
//! - A pmem entry is immutable and is recorded by inode, length and modification time, so
//!   the export runs the check a restore runs (`check_snapshot_pmem_images`) before the
//!   first entry is opened and again after the last one is streamed.
//!
//! What else a restore reads outside the directory is not carried. `manifest.not_shipped`
//! names what the snapshot's config records a path for (each mapped directory, each NFS
//! share, the firmware), so an importer can warn. It cannot name a read-only `--disk` file
//! outside the VM's directory or a kernel profile's NVIDIA driver image: a snapshot's config
//! does not record them (`commands::common::extra_disks_to_snapshot` keeps only the disks
//! inside the directory), and Firecracker reopens them from the paths in its own VM state.
//!
//! `manifest.firecracker` describes the binary that is at the recorded path when the export
//! runs: its `--version` output and its SHA-256 are those of the file as it is then. A
//! snapshot records the path only, so a binary replaced at that path after the snapshot was
//! taken is the one the manifest describes.
//!
//! The export holds the tag's lock shared from before it reads the config until the last
//! byte is written, as a memory server does, so a create or a delete of the tag waits for
//! the stream to end and the archive is one generation of the snapshot. At the end it reads
//! `config.json` again and fails if its digest is no longer the one in the manifest. A tag
//! that ends in `.creating` or `.old` is refused: a directory of that name is also where a
//! create of the tag without the suffix works, under that other tag's lock.
//!
//! An export that fails while it streams writes no trailer, and no reader accepts an
//! archive without one. An export to a file writes a temporary beside it and renames it
//! over the name only after the trailer is written and the file is synced; a failure in
//! that sync, in the second check of the output or in the rename removes the temporary,
//! which by then is a whole archive. The one failure that leaves a whole
//! archive under the name is the sync of the directory after the rename, and its error says
//! so. The temporary has a reclaim record (`crate::reclaim`), so one a killed export leaves
//! is removed by the next VM launch or the next export to a file by the same user.
//!
//! While the memory image is read the export holds the in-use mark on it (`uffd::release`), so a
//! memory server that starts for another snapshot does not drop the pages the export has read
//! ahead. When the image's entry has been written, or the export has failed after data was read,
//! the export gives the file back the way a release pass would: it asks the kernel to drop it
//! from the page cache unless another reader holds the mark. Every other file of the directory is
//! dropped from the page cache behind the export that reads it, and the rest of it once its entry
//! is written, with nothing to ask: no reader keeps a snapshot's
//! disk, VM state or sidecar in the page cache (a clone snapshots or reflinks the disk into a
//! file of its own), and the request drops clean pages only. An external file does have readers,
//! the running VMs of its image, so its page cache is left as the export found it: the file is
//! dropped once its entry is written only if none of it was cached before the export read it, and
//! it is left alone when the kernel cannot be asked, or has no answer for the file because the
//! exporting user neither owns it nor can write it. What is dropped when an entry is written is
//! dropped by one thread beside the archive, and the export ends when that thread has.

use std::fs::File;
use std::io::{BufWriter, IsTerminal, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, bail, ensure, Context, Result};
use nix::fcntl::{posix_fadvise, PosixFadviseAdvice};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::cli::SnapshotExportArgs;
use crate::hypervisor::Backend;
use crate::paths;
use crate::reclaim::{Owner, Resource};
use crate::storage::pmem_store::is_open_elsewhere;
use crate::storage::sent_disk::{Key, SentDisk};
use crate::storage::snapshot::{snapshot_disk_dir, SNAPSHOT_DISK_FILE, SNAPSHOT_MEMORY_FILE};
use crate::storage::snapshot_archive::{
    ArchiveManifest, ArchiveWriter, ContentSha256, EntryRecord, ExternalRole, FileRuns,
    ManifestExternal, ManifestFirecracker, ManifestMemory, ShowPiece, ARCHIVE_VERSION,
};
use crate::storage::{
    validate_snapshot_name, SnapshotConfig, SnapshotGeneration, SnapshotKind, SnapshotManager,
};

/// The buffer between the archive writer and its output. The writer hands over a file's
/// data in pieces of this size, which pass straight through; the headers, the maps and the
/// two JSON entries are what it gathers.
const OUTPUT_BUFFER: usize = 1 << 20;

pub(crate) const CONFIG_FILE: &str = "config.json";

/// Where the exporting host keeps its snapshots and its data.
#[derive(Clone)]
pub(crate) struct ExportHost {
    pub snapshots_dir: PathBuf,
    /// Goes into the manifest: the VM state embeds paths under it.
    pub data_dir: PathBuf,
    /// Where a launch on this host keeps image disks, the one place an import takes one in.
    pub image_cache_dir: PathBuf,
    /// How many processors the export may run on.
    pub processors: usize,
}

impl ExportHost {
    fn configured() -> Self {
        Self {
            snapshots_dir: paths::snapshot_dir(),
            data_dir: paths::data_dir(),
            image_cache_dir: paths::image_cache_dir(),
            processors: std::thread::available_parallelism().map_or(1, usize::from),
        }
    }
}

/// Export a snapshot (`fcvm snapshot export`).
pub async fn cmd_snapshot_export(args: SnapshotExportArgs) -> Result<()> {
    let host = ExportHost::configured();
    let started = Instant::now();
    let entries = match &args.output {
        Some(output) => export_to_file(&host, &args.tag, output).await?,
        None => {
            let stdout = archive_output(&std::io::stdout())?;
            let options = Options {
                without_image_disk: args.without_image_disk.clone(),
                replaces: None,
            };
            export_snapshot_with(&host, &args.tag, stdout, options)
                .await?
                .1
        }
    };
    info!(
        snapshot = %args.tag,
        files = entries.len(),
        bytes = entries.iter().map(|entry| entry.len).sum::<u64>(),
        stored_bytes = entries.iter().map(|entry| entry.data_len).sum::<u64>(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "exported snapshot"
    );
    Ok(())
}

/// The file an archive is written to when it goes to `stdout`: the same open file, without
/// the line buffering of `std::io::Stdout`. A terminal is refused.
fn archive_output(stdout: &(impl IsTerminal + AsFd)) -> Result<File> {
    ensure!(
        !stdout.is_terminal(),
        "refusing to write a snapshot archive to a terminal: redirect stdout or pass --output \
         <FILE>"
    );
    let fd = stdout
        .as_fd()
        .try_clone_to_owned()
        .context("duplicating stdout")?;
    Ok(File::from(fd))
}

/// Export snapshot `tag` to the file `output`. The archive is written under a temporary
/// name beside `output` and renamed over it once it is whole and synced, so `output` never
/// names part of an archive. The temporary is recorded with a reclaim owner before it is
/// created: an export that fails removes it, and one that is killed leaves it to the next
/// VM launch or the next export to a file by the same user, both of which reclaim first.
pub(crate) async fn export_to_file(
    host: &ExportHost,
    tag: &str,
    output: &Path,
) -> Result<Vec<EntryRecord>> {
    let name = output
        .file_name()
        .with_context(|| format!("--output {} does not name a file", output.display()))?;
    let parent = match output.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent = std::fs::canonicalize(parent)
        .with_context(|| format!("resolving the directory of --output {}", output.display()))?;
    let output = parent.join(name);
    // Before anything is written, and again right before the rename.
    ensure_replaceable(&output)?;
    // The archive must not become one of the snapshot's files, or be renamed over a file the
    // export reads. That second check is made once the export has opened them.
    if let Ok(dir) = std::fs::canonicalize(host.snapshots_dir.join(tag)) {
        ensure!(
            !parent.starts_with(&dir),
            "--output {} is inside the directory of snapshot '{tag}', which the export reads",
            output.display()
        );
    }
    let replaces = match std::fs::metadata(&output) {
        Ok(existing) => Some(FileId::of(&existing)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("reading --output {}", output.display()))
        }
    };

    let owner_dir = crate::reclaim::owner_dir_in(&host.data_dir)?;
    // A killed export's temporary can be as large as the archive, and the export that is
    // run again in its place needs the room.
    crate::reclaim::reclaim_abandoned_in(&owner_dir).await;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let temp = parent.join(format!(".{}.{id}.tmp", name.to_string_lossy()));
    let owner = Owner::begin_in(&owner_dir, &format!("export-{id}"))?;
    owner.record(Resource::Temp { path: temp.clone() })?;

    match write_output_file(host, tag, &temp, &output, replaces).await {
        Ok(entries) => {
            // The temporary has its final name. A record that stays names a path that no
            // longer exists, which the next sweep finds gone.
            if let Err(error) = owner.discard() {
                warn!(error = %format!("{error:#}"), "could not delete the export's reclaim record");
            }
            Ok(entries)
        }
        Err(error) => {
            if let Err(cleanup) = owner.complete().await {
                warn!(
                    temporary = %temp.display(),
                    error = %format!("{cleanup:#}"),
                    "could not remove the failed export's temporary file"
                );
            }
            Err(error)
        }
    }
}

/// The rename that publishes an archive replaces whatever has the name `output`. Anything
/// but a regular file there (a device, a pipe, a link) is what the caller meant to write
/// into, not to replace.
fn ensure_replaceable(output: &Path) -> Result<()> {
    match std::fs::symlink_metadata(output) {
        Ok(existing) => ensure!(
            existing.is_file(),
            "--output {} exists and is not a regular file; to write into it, export to stdout \
             and redirect",
            output.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("reading --output {}", output.display()))
        }
    }
    Ok(())
}

/// Give the whole, synced archive at `temp` the name `output`, then sync the directory with
/// `sync_dir`.
///
/// `output` is checked again first: the check before the stream is as old as the snapshot
/// is large, and something else can have taken the name since. A check and a rename are two
/// calls, so this narrows that window and does not close it.
///
/// When `sync_dir` fails the archive is already under its name, whole and synced, and only
/// the directory entry may be lost in a crash. The error says that, because the caller
/// reports a failure and `output` no longer holds what it held before.
fn publish_archive(
    temp: &Path,
    output: &Path,
    sync_dir: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<()> {
    ensure_replaceable(output)?;
    std::fs::rename(temp, output)
        .with_context(|| format!("renaming the archive to {}", output.display()))?;
    if let Some(parent) = output.parent() {
        sync_dir(parent).with_context(|| {
            format!(
                "the archive is in place at {}, whole and synced, but syncing its directory \
                 {} failed, so the name may not survive a crash",
                output.display(),
                parent.display()
            )
        })?;
    }
    Ok(())
}

/// Write the archive of `tag` into the new file `temp`, sync it, and rename it to `output`.
async fn write_output_file(
    host: &ExportHost,
    tag: &str,
    temp: &Path,
    output: &Path,
    replaces: Option<FileId>,
) -> Result<Vec<EntryRecord>> {
    // A named temporary and a rename, not `O_TMPFILE` and `linkat`: `linkat` refuses a name
    // that exists, and `--output` replaces a file, so the unnamed file would still need a
    // second name to be renamed from. The reclaim record covers what a named temporary
    // costs, which is the file a killed export leaves.
    //
    // Owner only: the archive holds the guest's memory.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temp)
        .with_context(|| format!("creating {}", temp.display()))?;
    let options = Options {
        replaces,
        without_image_disk: None,
    };
    let (file, entries) = export_snapshot_with(host, tag, file, options).await?;
    let (temp, output) = (temp.to_path_buf(), output.to_path_buf());
    tokio::task::spawn_blocking(move || -> Result<()> {
        file.sync_all()
            .with_context(|| format!("syncing {}", temp.display()))?;
        drop(file);
        failpoint::hit("snapshot.export.pre_rename");
        publish_archive(&temp, &output, |dir| {
            File::open(dir).and_then(|dir| dir.sync_all())
        })
    })
    .await
    .context("the task that publishes the archive panicked")??;
    Ok(entries)
}

/// [`export_snapshot_with`] of the whole snapshot.
#[cfg(test)]
pub(crate) async fn export_snapshot<W>(
    host: &ExportHost,
    tag: &str,
    out: W,
) -> Result<(W, Vec<EntryRecord>)>
where
    W: Write + Send + 'static,
{
    export_snapshot_with(host, tag, out, Options::default()).await
}

/// The identity of a file: its device and inode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FileId(u64, u64);

impl FileId {
    fn of(metadata: &std::fs::Metadata) -> Self {
        Self(metadata.dev(), metadata.ino())
    }
}
/// What an export does beyond writing the archive of a snapshot.
#[derive(Default)]
struct Options {
    /// The file that the archive takes the name of, which the export must not read.
    replaces: Option<FileId>,
    /// The digest of the image disk's entry in an earlier archive. Its data is left out then
    /// (`SnapshotExportArgs::without_image_disk`).
    without_image_disk: Option<String>,
}

/// Write snapshot `tag` to `out` as one archive, and give `out` back with one record per
/// file written. `out` is written through a buffer of [`OUTPUT_BUFFER`] bytes, flushed
/// before this returns.
///
/// On an error `out` holds an archive without a trailer, or nothing. It holds nothing when the
/// export would read the file that the archive will replace, or does not know the image disk that
/// it is asked to leave out.
async fn export_snapshot_with<W>(
    host: &ExportHost,
    tag: &str,
    out: W,
    options: Options,
) -> Result<(W, Vec<EntryRecord>)>
where
    W: Write + Send + 'static,
{
    validate_snapshot_name(tag)?;
    // `<x>.creating` and `<x>.old` are the directories a create of `<x>` works in, and it
    // holds the lock of `<x>` for them. The lock taken below is this tag's own, so it would
    // not keep that create out, and the export could archive a generation that is still
    // being written or is about to be removed. The name cannot tell such a directory from a
    // snapshot that was given the tag, so both are refused.
    if let Some(other) = crate::uffd::staging_tag(tag) {
        bail!(
            "snapshot export refuses the tag '{tag}': a directory of that name is where a \
             create of snapshot '{other}' works, under the lock of '{other}', which an export \
             of '{tag}' does not hold"
        );
    }
    crate::paths::ensure_dir_async(&host.snapshots_dir)
        .await
        .context("creating snapshot directory")?;
    let dir = host.snapshots_dir.join(tag);

    // Shared, for the whole stream: a create or a delete of this tag takes the lock
    // exclusively, so it waits until the archive is written, and the files read below are
    // one generation's.
    let generation_lock = super::common::acquire_snapshot_dir_lock(&dir, false).await?;
    let (config, generation) = SnapshotManager::new(host.snapshots_dir.clone())
        .load_snapshot_with_generation(tag)
        .await
        .context("loading snapshot configuration")?;
    crate::storage::consume::ensure_not_consumed(tag, &dir)?;
    // The walk of the directory leaves out a disk's taken marker, so an extra disk at such a
    // name would be missing from an archive whose config names it (#2725).
    crate::storage::snapshot::check_extra_disk_names(&config, &format!("snapshot '{tag}'"))?;
    ensure!(
        config.metadata.hypervisor == Backend::Firecracker,
        "snapshot '{tag}' was taken with Cloud Hypervisor; snapshot export carries Firecracker \
         snapshots only"
    );

    let memory = match config.kind {
        SnapshotKind::Full => {
            crate::storage::disk::ensure_memory_file_present(&config.memory_path, tag)?;
            let file = File::open(&config.memory_path).with_context(|| {
                format!("opening the memory image {}", config.memory_path.display())
            })?;
            ensure_memory_is_the_directorys(tag, &config.memory_path, &file, &dir)?;
            crate::uffd::mark_in_use(&file)
                .await
                .context("marking the memory image in use")?;
            let len = file.metadata().context("stat-ing the memory image")?.len();
            Some(MarkedMemory {
                cold: any_page_cached(&file, len) == Some(false),
                file,
                read: AtomicU64::new(0),
                in_archive: AtomicBool::new(false),
            })
        }
        SnapshotKind::DiskOnly => None,
    };

    let host = host.clone();
    let tag = tag.to_string();
    tokio::task::spawn_blocking(move || {
        // Held until the archive is written, or the write has failed.
        let _generation_lock = generation_lock;
        write_archive(
            &host,
            &tag,
            &dir,
            &config,
            &generation,
            memory,
            out,
            options,
        )
    })
    .await
    .context("the task that writes the archive panicked")?
}

/// The memory image is read from the path the config records, and every other file from
/// the walk of `dir`, which stands `memory.bin` in for it. Both have to be one file, or the
/// archive would pair this directory's disk and VM state with another memory image: `file`
/// (the config's path, opened) and `<dir>/memory.bin` (the image, or `--memory-dir`'s link
/// to it) must be the same inode on the same device.
fn ensure_memory_is_the_directorys(
    tag: &str,
    recorded: &Path,
    file: &File,
    dir: &Path,
) -> Result<()> {
    let in_dir = dir.join(SNAPSHOT_MEMORY_FILE);
    let listed = std::fs::metadata(&in_dir).with_context(|| {
        format!(
            "reading {}, the memory image of snapshot '{tag}'",
            in_dir.display()
        )
    })?;
    let opened = file
        .metadata()
        .with_context(|| format!("stat-ing the memory image {}", recorded.display()))?;
    ensure!(
        (opened.dev(), opened.ino()) == (listed.dev(), listed.ino()),
        "snapshot '{tag}' records its memory image at {}, which is not the file at {}; the \
         archive would pair the directory's files with another memory image",
        recorded.display(),
        in_dir.display()
    );
    Ok(())
}

/// The memory image, marked in use (`uffd::release`) from before its first byte is read.
/// Dropping it ends the mark. If the export has begun the image's entry by then, the drop also
/// gives the file back as a release pass would: the kernel is asked to drop it from the page
/// cache unless another reader holds the mark. An export that fails before leaves the image's
/// pages as it found them: it gives back what it read of an image that had none.
struct MarkedMemory {
    file: File,
    /// Whether no page of it was in the page cache before the export read it.
    cold: bool,
    /// The bytes of the image's data that were read before its entry.
    read: AtomicU64,
    in_archive: AtomicBool,
}

impl Drop for MarkedMemory {
    fn drop(&mut self) {
        let read = *self.read.get_mut() > 0;
        if !(*self.in_archive.get_mut() || self.cold && read) {
            return;
        }
        match crate::uffd::release_unless_in_use(&self.file) {
            Ok(true) => info!("released the exported memory image from the page cache"),
            Ok(false) => info!(
                "left the exported memory image in the page cache: another reader holds it in use"
            ),
            Err(error) => warn!(
                error = %error,
                "the kernel refused to drop the exported memory image from the page cache"
            ),
        }
    }
}

/// Ends the threads that read ahead of the archive, when the export is over or has failed.
struct StopReaders<'a>(&'a AtomicBool);

impl Drop for StopReaders<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A file that the export has read. Dropping it drops the file from the page cache.
struct ReadFile {
    file: File,
    path: PathBuf,
    /// Whether VMs may read the file too. It stays cached then if anybody else has it open.
    has_readers: bool,
}

impl Drop for ReadFile {
    fn drop(&mut self) {
        if !(self.has_readers && is_open_elsewhere(&self.file)) {
            drop_from_page_cache(&self.file, &self.path);
        }
    }
}

/// Write the archive of the snapshot in `dir`, under the tag's shared lock.
///
/// Three things would each keep the archive waiting for seconds or minutes, and run beside it: the
/// look through the memory image for zero pages, the SHA-256 of the image disk, which one processor
/// computes, and the dropping of what was read from the page cache.
///
/// The first two begin with the export only where the host has the memory to keep both files until
/// they are sent, else the archive would read them from the disk a second time, and more than two
/// processors, since the image disk then gets a second digest of its entry. Elsewhere the image is
/// looked through when its entry begins, and the SHA-256 is computed of the bytes as they are sent.
#[allow(clippy::too_many_arguments)]
fn write_archive<W: Write>(
    host: &ExportHost,
    tag: &str,
    dir: &Path,
    config: &SnapshotConfig,
    generation: &SnapshotGeneration,
    memory: Option<MarkedMemory>,
    out: W,
    options: Options,
) -> Result<(W, Vec<EntryRecord>)> {
    // The check a restore makes of the pmem entries, before any of them is opened and
    // again once the last one is streamed: an entry is recorded by inode, length and
    // modification time, and Firecracker would reopen whatever has its path.
    let data_dir = host.data_dir.as_path();
    let pmem_devices = &config.metadata.pmem_devices;
    crate::storage::pmem::check_snapshot_pmem_images(data_dir, pmem_devices)
        .with_context(|| format!("checking the pmem images of snapshot '{tag}'"))?;
    // By name, because a disk that a clone took while it was arriving left nothing in the
    // directory.
    let disks = snapshot_disk_dir(dir);
    let small = &config.metadata.extra_disks;
    let named = std::iter::once(disks.join(SNAPSHOT_DISK_FILE))
        .chain(small.iter().map(|disk| disks.join(&disk.filename)))
        .chain(config.metadata.image_disk_path.clone());
    for disk in named {
        crate::storage::arrival::ensure_whole(&disk, "export the snapshot")?;
    }
    let externals = open_externals(tag, &host.image_cache_dir, config)?;
    let manifest = build_manifest(
        data_dir,
        tag,
        config,
        generation,
        memory.as_ref().map(|memory| &memory.file),
        &externals,
    )?;
    let files = snapshot_files(dir, memory.is_some())?;
    if let Some(replaces) = options.replaces {
        ensure_not_read(
            replaces,
            dir,
            &files,
            memory.as_ref(),
            &externals,
            &manifest,
        )?;
    }

    // Before anything reads the image disk, and the samples of it are read next.
    let image_disk = externals.first().filter(|disk| disk.identity().is_some());
    let mut cold_image_disk = image_disk.map(cold).transpose()?.flatten();
    let mut left_out = match &options.without_image_disk {
        Some(digest) => Some(known_image_disk(tag, externals.first(), digest)?),
        None => None,
    };

    // Those of these that the archive does not get are dropped behind the threads that read them.
    let mut memory = memory.map(Arc::new);
    let image_disk = image_disk.filter(|_| left_out.is_none());
    // Without it, the next export reads the disk again.
    let image_disk_key =
        image_disk.and_then(|disk| Key::of(&disk.file, &FileRuns::of(&disk.file).ok()?).ok());
    let ahead = memory.iter().map(|memory| &memory.file);
    let ahead =
        host.processors > 2 && has_room_for(ahead.chain(image_disk.map(|disk| &disk.file)))?;
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stop = StopReaders(&stop);
        let stop = &stop;
        let (done_with, read) = channel::<Box<dyn Send>>();
        thread("export-uncache")
            .spawn_scoped(scope, || read.into_iter().for_each(drop))
            .context("starting the thread that drops files from the page cache")?;
        let give_back = |file: Box<dyn Send>| {
            // Without its thread, the file is dropped here.
            let _ = done_with.send(file);
        };
        let look_through = |memory: Arc<MarkedMemory>| {
            thread("export-zeros")
                .spawn_scoped(scope, move || {
                    let MarkedMemory { file, read, .. } = &*memory;
                    FileRuns::of(file)?.without_zero_pages(file, read, stop)
                })
                .context("starting the thread that looks through the memory image")
        };
        let hash = |disk: &'_ External| {
            let runs = FileRuns::of(&disk.file).context("finding the data of the image disk")?;
            let (file, manifest, same) = (disk.file.try_clone()?, &manifest, runs.clone());
            let bytes = thread("export-image")
                .spawn_scoped(scope, move || read_image_disk(&file, same, manifest, stop))
                .context("starting the thread that hashes the image disk")?;
            anyhow::Ok((runs, bytes))
        };
        let mut image = memory
            .clone()
            .filter(|_| ahead)
            .map(look_through)
            .transpose()?;
        let mut hashed = image_disk.filter(|_| ahead).map(hash).transpose()?;

        let out = BufWriter::with_capacity(OUTPUT_BUFFER, out);
        let mut writer = ArchiveWriter::new(out, &manifest)?;
        let mut entries = Vec::with_capacity(files.len() + externals.len());
        for relative in &files {
            let is_memory = relative == Path::new(SNAPSHOT_MEMORY_FILE);
            let record = if let Some(memory) = memory.take_if(|_| is_memory) {
                memory.in_archive.store(true, Ordering::Relaxed);
                let image = match image.take() {
                    Some(image) => image,
                    None => look_through(memory.clone())?,
                };
                let runs = joined(image).context("looking through the memory image")?;
                let appended = writer.append_snapshot_runs(relative, &memory.file, runs);
                // This ends the mark and gives the file back now, not when the files that sort
                // after it are written.
                give_back(Box::new(memory));
                appended?
            } else {
                let path = dir.join(relative);
                let file =
                    File::open(&path).with_context(|| format!("opening {}", path.display()))?;
                // What the writer has read of this file once the append returns, failed or not. An
                // append that fails in the file's headers has read none of it.
                let read_before = writer.data_bytes_read();
                let mut behind = DropBehind::new(&file, &path);
                let appended =
                    writer.append_snapshot_file_with(relative, &file, |offset, bytes| {
                        behind.read_to(offset + bytes.len() as u64);
                        Ok(())
                    });
                if writer.data_bytes_read() > read_before {
                    give_back(Box::new(ReadFile {
                        file,
                        path,
                        has_readers: false,
                    }));
                }
                appended?
            };
            entries.push(record);
        }

        for external in &externals {
            if let Some((runs, record)) = left_out.take() {
                writer.append_external_left_out(&external.file, runs, &record)?;
                entries.push(record);
                if let Some(file) = cold_image_disk.take() {
                    give_back(Box::new(file));
                }
                continue;
            }
            let (cold, record) = match (external.identity(), hashed.take()) {
                (None, _) => {
                    let cold = cold(external)?;
                    (cold, append_external(&mut writer, external, None, None)?)
                }
                (Some(recorded), Some((runs, bytes))) => {
                    let sent = append_external(&mut writer, external, Some(runs), None)?;
                    let bytes = joined(bytes)?;
                    ensure_same_bytes(tag, external, &sent, &bytes.record)?;
                    ensure_is_the_recorded_build(tag, external, recorded, &bytes.sha256)?;
                    remember_image_disk(external, image_disk_key.as_ref(), &sent);
                    (cold_image_disk.take(), sent)
                }
                (Some(recorded), None) => {
                    let mut content = ContentSha256::new();
                    let mut show = |offset, bytes: &[u8]| content.piece(offset, bytes);
                    let sent = append_external(&mut writer, external, None, Some(&mut show))?;
                    let sha256 = content.finish(sent.len)?;
                    ensure_is_the_recorded_build(tag, external, recorded, &sha256)?;
                    remember_image_disk(external, image_disk_key.as_ref(), &sent);
                    (cold_image_disk.take(), sent)
                }
            };
            if let Some(file) = cold {
                give_back(Box::new(file));
            }
            entries.push(record);
        }
        crate::storage::pmem::check_snapshot_pmem_images(data_dir, pmem_devices).with_context(
            || format!("checking the pmem images of snapshot '{tag}' after they were exported"),
        )?;

        // The files were read under the shared lock, which keeps creates and deletes out. This
        // catches a config rewritten in place by something that does not take the lock.
        let config_path = dir.join(CONFIG_FILE);
        let now = sha256_hex(&config_path)?;
        ensure!(
            now == manifest.config_sha256,
            "{} changed while snapshot '{tag}' was exported, so the archive would not be one \
             generation of the snapshot",
            config_path.display()
        );

        let out = writer.finish()?;
        let out = out
            .into_inner()
            .map_err(|error| error.into_error())
            .context("flushing the archive")?;
        Ok((out, entries))
    })
}

/// Whether the host has the memory to keep all of `files` in the page cache.
fn has_room_for<'a>(files: impl Iterator<Item = &'a File>) -> Result<bool> {
    let mut bytes = 0;
    for file in files {
        bytes += 512
            * file
                .metadata()
                .context("stat-ing an exported file")?
                .blocks();
    }
    let available = crate::storage::hugepage_spares::meminfo_kib("MemAvailable")? << 10;
    Ok(bytes < available)
}

fn thread(name: &str) -> std::thread::Builder {
    std::thread::Builder::new().name(name.into())
}

/// What a thread of the export found.
fn joined<T>(thread: std::thread::ScopedJoinHandle<'_, Result<T>>) -> Result<T> {
    thread
        .join()
        .map_err(|_| anyhow!("a thread of the export panicked"))?
}

/// Refuse to export into the file `replaces` when it is one the export reads: a file of the
/// snapshot's directory, the memory image (which `--memory-dir` keeps outside it), an
/// external file or the Firecracker binary. The archive would be renamed over it.
fn ensure_not_read(
    replaces: FileId,
    dir: &Path,
    files: &[PathBuf],
    memory: Option<&MarkedMemory>,
    externals: &[External],
    manifest: &ArchiveManifest,
) -> Result<()> {
    let mut read: Vec<(PathBuf, std::fs::Metadata)> = Vec::new();
    for relative in files {
        let path = dir.join(relative);
        let metadata =
            std::fs::metadata(&path).with_context(|| format!("stat-ing {}", path.display()))?;
        read.push((path, metadata));
    }
    if let Some(memory) = memory {
        let metadata = memory
            .file
            .metadata()
            .context("stat-ing the memory image")?;
        read.push((dir.join(SNAPSHOT_MEMORY_FILE), metadata));
    }
    for external in externals {
        let metadata = external
            .file
            .metadata()
            .with_context(|| format!("stat-ing {}", external.manifest.path.display()))?;
        read.push((external.manifest.path.clone(), metadata));
    }
    let firecracker = &manifest.firecracker.path;
    let metadata = std::fs::metadata(firecracker)
        .with_context(|| format!("stat-ing {}", firecracker.display()))?;
    read.push((firecracker.clone(), metadata));

    if let Some((path, _)) = read
        .iter()
        .find(|(_, metadata)| FileId::of(metadata) == replaces)
    {
        bail!(
            "--output is {}, a file the export of this snapshot reads; the archive would be \
             renamed over it",
            path.display()
        );
    }
    Ok(())
}

/// A file outside the snapshot's directory that the archive carries, opened once: the
/// descriptor that was stat-ed for the manifest is the one that is streamed.
struct External {
    manifest: ManifestExternal,
    file: File,
}

impl External {
    /// The SHA-256 that the bytes of an image disk must have. The name of a pmem store entry does
    /// not give that of its bytes, and an entry is never rewritten: the two checks of the pmem
    /// images stand for it.
    fn identity(&self) -> Option<&str> {
        match self.manifest.role {
            ExternalRole::ImageDisk => self.manifest.sha256.as_deref(),
            ExternalRole::Pmem => None,
        }
    }
}

/// What the image disk has, read beside the archive.
struct ImageDiskBytes {
    /// The disk's entry in an archive of these bytes.
    record: EntryRecord,
    /// Their SHA-256, which is what a snapshot records.
    sha256: String,
}

/// Read the image disk `file`, which is the first external file of `manifest`. The archive sends the
/// same bytes at several times the speed of the one processor that computes this SHA-256, so this
/// has a thread. An archive that goes nowhere gives the record.
fn read_image_disk(
    file: &File,
    runs: FileRuns,
    manifest: &ArchiveManifest,
    stop: &AtomicBool,
) -> Result<ImageDiskBytes> {
    let mut content = ContentSha256::new();
    let record = ArchiveWriter::new(std::io::sink(), manifest)?
        .append_external_with(file, Some(runs), |offset, bytes| {
            ensure!(!stop.load(Ordering::Relaxed), "the export has ended");
            content.piece(offset, bytes)
        })
        .context("hashing the image disk")?;
    let sha256 = content.finish(record.len)?;
    Ok(ImageDiskBytes { record, sha256 })
}

/// Refuse the archive unless the bytes of the image disk that were `sent` are those that were `read`
/// for its SHA-256. Both records are of the same runs and have a digest of all bytes, so equal records
/// are of equal bytes.
fn ensure_same_bytes(
    tag: &str,
    disk: &External,
    sent: &EntryRecord,
    read: &EntryRecord,
) -> Result<()> {
    ensure!(
        sent == read,
        "the image disk {} changed while snapshot '{tag}' was exported",
        disk.manifest.path.display()
    );
    Ok(())
}

/// Refuse the archive unless the image disk in it, with the SHA-256 `sent`, is the build that the
/// snapshot `recorded`.
fn ensure_is_the_recorded_build(
    tag: &str,
    disk: &External,
    recorded: &str,
    sent: &str,
) -> Result<()> {
    ensure!(
        sent == recorded,
        "the image disk {} is not the build snapshot '{tag}' was taken against: the bytes the \
         export read have the SHA-256 {sent} and the snapshot records {recorded}, so a restore of \
         the snapshot is refused here too (image disk build changed)",
        disk.manifest.path.display()
    );
    Ok(())
}

/// Keep what the export found out about the image disk `disk`, whose bytes are the build that the
/// snapshot recorded. A failure costs the next export a read of the disk and nothing else.
fn remember_image_disk(disk: &External, before: Option<&Key>, sent: &EntryRecord) {
    let (Some(before), Some(sha256)) = (before, disk.identity()) else {
        return;
    };
    let sent = SentDisk {
        sha256: sha256.to_string(),
        record: sent.clone(),
    };
    let path = &disk.manifest.path;
    if let Err(error) = crate::storage::sent_disk::remember(path, &disk.file, before, &sent) {
        warn!(
            image_disk = %path.display(),
            error = %format!("{error:#}"),
            "could not keep the image disk's digests, so the next export reads the disk again"
        );
    }
}

/// Where the image disk `disk` has its data and what the trailer says of it, without a read of the
/// disk. Fails unless an earlier export on this host found all of this out, the disk is unchanged
/// since, it is the build that the snapshot recorded, and its entry has the `wanted` digest.
fn known_image_disk(
    tag: &str,
    disk: Option<&External>,
    wanted: &str,
) -> Result<(FileRuns, EntryRecord)> {
    let (disk, recorded) = disk
        .and_then(|disk| Some((disk, disk.identity()?)))
        .with_context(|| format!("snapshot '{tag}' has no image disk with a recorded identity"))?;
    let path = &disk.manifest.path;
    let refused = || format!("the image disk {} cannot be left out", path.display());
    let runs = FileRuns::of(&disk.file).with_context(refused)?;
    let sent = crate::storage::sent_disk::recall(path, &disk.file, &runs).with_context(refused)?;
    ensure!(
        sent.record.sha256 == wanted,
        "the image disk {} cannot be left out: its entry has the digest {} and not {wanted}",
        path.display(),
        sent.record.sha256
    );
    ensure!(
        sent.sha256 == recorded,
        "the image disk {} cannot be left out: it is not the build snapshot '{tag}' was taken \
         against",
        path.display()
    );
    Ok((runs, sent.record))
}

/// The files outside its directory that the snapshot's config names and an archive carries,
/// in the order of `manifest.externals`, each as its role, its path and the digest the
/// config binds its bytes to (`ManifestExternal::sha256`): the image disk, then the store
/// entry of each pmem device, each path once (two devices can map one entry).
///
/// Everything here comes from the config. An export describes the files with it before it
/// reads them, and an import holds the manifest of an archive against it.
pub(crate) fn recorded_externals(
    tag: &str,
    config: &SnapshotConfig,
) -> Result<Vec<(ExternalRole, PathBuf, Option<String>)>> {
    let metadata = &config.metadata;
    let mut externals: Vec<(ExternalRole, PathBuf, Option<String>)> = Vec::new();
    if let Some(disk) = metadata.image_disk_path.as_deref() {
        // `sha256:` and 64 lowercase hex digits, as `image_disk_digest` writes it. Anything
        // else is refused here, before an export writes or an import stages anything.
        let sha256 = metadata
            .image_disk_identity
            .as_deref()
            .map(|identity| {
                identity
                    .strip_prefix("sha256:")
                    .filter(|hex| {
                        hex.len() == 64
                            && hex
                                .bytes()
                                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                    })
                    .map(str::to_string)
                    .with_context(|| {
                        format!(
                            "snapshot '{tag}' records the image disk {} as {identity}, which \
                             is not the SHA-256 of its bytes, so the disk cannot be checked \
                             against it; recreate the snapshot",
                            disk.display()
                        )
                    })
            })
            .transpose()?;
        externals.push((ExternalRole::ImageDisk, disk.to_path_buf(), sha256));
    }
    for device in &metadata.pmem_devices {
        let path = Path::new(&device.path);
        if externals.iter().any(|(_, listed, _)| listed == path) {
            continue;
        }
        // A store entry is `<64 hex>.img`, and the hex is the digest.
        let digest = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .with_context(|| {
                format!(
                    "snapshot '{tag}' maps the pmem image {}, which has no name",
                    device.path
                )
            })?;
        externals.push((
            ExternalRole::Pmem,
            path.to_path_buf(),
            Some(digest.to_string()),
        ));
    }
    Ok(externals)
}

/// The key of the image in the recorded path `disk` of an image disk, which names the
/// image's lock in the image cache. A launch of an image reuses a file of the image cache
/// by its name alone, and an import installs an image disk at its recorded path, so the
/// path has to be one the image cache `image_cache_dir` gives the disk of an image, whether
/// the file is there or not: directly under the cache, with the name a launch gives such a
/// disk. A storage image is bound to one build of itself (`is_overlay_storage_image`), so
/// it has to come with the identity the snapshot recorded (`has_identity`).
///
/// An import makes these checks against its host's image cache before it writes, and again
/// when it publishes the disk. An export makes them against its own before it writes, so
/// it does not write an archive whose import fails on them.
pub(crate) fn image_of_disk<'a>(
    image_cache_dir: &Path,
    disk: &'a Path,
    has_identity: bool,
) -> Result<&'a str> {
    ensure!(
        disk.parent() == Some(image_cache_dir),
        "the snapshot reads the image disk {}, which is not a file of this host's image \
         cache {}, the one directory an import takes an image disk in",
        disk.display(),
        image_cache_dir.display()
    );
    let key = disk
        .file_name()
        .and_then(crate::commands::podman::image_disk_name_digest)
        .with_context(|| {
            format!(
                "the snapshot reads the image disk {}, which is not a name this host's image \
                 cache gives an image disk, so no launch here would have made it",
                disk.display()
            )
        })?;
    ensure!(
        has_identity || !crate::utils::is_overlay_storage_image(disk),
        "the snapshot reads the storage image {} and records no identity for it, so the \
         disk cannot be held against the build the snapshot was taken against; recreate \
         the snapshot",
        disk.display()
    );
    Ok(key)
}

/// Open the snapshot's external files ([`recorded_externals`]), in that order. Nothing is
/// read: a file's length is from the descriptor that is streamed later. An image disk that
/// an import refuses by its place, its name or its missing identity ([`image_of_disk`]) is
/// refused here, before the export writes.
fn open_externals(
    tag: &str,
    image_cache_dir: &Path,
    config: &SnapshotConfig,
) -> Result<Vec<External>> {
    recorded_externals(tag, config)?
        .into_iter()
        .map(|(role, path, sha256)| {
            if role == ExternalRole::ImageDisk {
                image_of_disk(image_cache_dir, &path, sha256.is_some()).with_context(|| {
                    format!("snapshot '{tag}' is not exported: an import refuses its image disk")
                })?;
            }
            let file = File::open(&path).with_context(|| {
                format!("opening the {role} {} of snapshot '{tag}'", path.display())
            })?;
            let stat = file
                .metadata()
                .with_context(|| format!("stat-ing the {role} {}", path.display()))?;
            ensure!(
                stat.is_file(),
                "the {role} {} of snapshot '{tag}' is not a regular file",
                path.display()
            );
            Ok(External {
                manifest: ManifestExternal {
                    role,
                    path,
                    len: stat.len(),
                    sha256,
                },
                file,
            })
        })
        .collect()
}

/// An external file that has no page in the page cache ([`any_page_cached`]), asked before its first
/// read. Only such a file is dropped from the page cache when the export is done with it: every
/// running VM of the image reads the image disk and a pmem store entry, and what those have cached is
/// theirs. Unknown counts as cached, which it is for a file that the exporting user neither owns nor
/// can write.
fn cold(external: &External) -> Result<Option<ReadFile>> {
    if any_page_cached(&external.file, external.manifest.len) != Some(false) {
        return Ok(None);
    }
    let file = external.file.try_clone();
    Ok(Some(ReadFile {
        file: file.context("keeping an external file open")?,
        path: external.manifest.path.clone(),
        has_readers: true,
    }))
}

/// Stream one external file as the next `external/<n>`.
fn append_external<W: Write>(
    writer: &mut ArchiveWriter<W>,
    external: &External,
    runs: Option<FileRuns>,
    piece: Option<ShowPiece<'_>>,
) -> Result<EntryRecord> {
    let described = &external.manifest;
    let path = &described.path;
    let record = writer
        .append_external_showing(&external.file, runs, piece)
        .with_context(|| format!("exporting the {} {}", described.role, path.display()))?;
    ensure!(
        record.len == described.len,
        "the {} {} was {} bytes when the manifest was written and {} when it was exported",
        described.role,
        path.display(),
        described.len,
        record.len
    );
    Ok(record)
}

/// How much of a file the export reads before it drops that much from the page cache.
const DROP_EVERY: u64 = 32 << 20;

/// Drops a file from the page cache behind the export that reads it from start to end, so a disk of
/// many GiB does not take the memory of the VMs that run beside the export until its entry is
/// written. A page that the kernel holds in one piece with a later one stays, and leaves with the
/// whole file ([`ReadFile`]).
struct DropBehind<'a> {
    file: &'a File,
    path: &'a Path,
    dropped: u64,
}

impl<'a> DropBehind<'a> {
    fn new(file: &'a File, path: &'a Path) -> Self {
        Self {
            file,
            path,
            dropped: 0,
        }
    }

    /// The export needs nothing before `offset` any more.
    fn read_to(&mut self, offset: u64) {
        if offset - self.dropped >= DROP_EVERY {
            drop_range_from_page_cache(self.file, self.path, self.dropped, offset - self.dropped);
            self.dropped = offset;
        }
    }
}

/// Ask the kernel to drop a file the export has read, other than the memory image, from the
/// page cache. The files of a snapshot's directory have no in-use mark to ask: no reader
/// keeps a snapshot's disk, VM state or sidecar cached (a clone works on its own snapshot
/// or reflink of the disk). An external file does have readers, the running VMs of its
/// image, so this is called only for one that was not cached before the export read it
/// ([`cold`]). `POSIX_FADV_DONTNEED` drops clean pages that no process has mapped, so
/// a page with a write still to reach the disk stays. Left cached, a disk
/// takes the page cache from the files that follow it.
fn drop_from_page_cache(file: &File, path: &Path) {
    drop_range_from_page_cache(file, path, 0, 0);
}

/// [`drop_from_page_cache`] of `len` bytes from `offset` on, or of all from there with a `len` of 0.
fn drop_range_from_page_cache(file: &File, path: &Path, offset: u64, len: u64) {
    // A file's offsets fit an i64.
    let (offset, len) = (offset as i64, len as i64);
    if let Err(error) = posix_fadvise(file, offset, len, PosixFadviseAdvice::POSIX_FADV_DONTNEED) {
        warn!(
            file = %path.display(),
            error = %error,
            "the kernel refused to drop an exported file from the page cache"
        );
    }
}

/// Whether any page of the first `len` bytes of `file` is in the page cache: `mincore` on
/// a mapping of the file that no page is read through, a GiB at a time. `None` when the
/// file cannot be mapped, the kernel does not answer, or its answer is not about the file
/// ([`mincore_answers_for`]).
fn any_page_cached(file: &File, len: u64) -> Option<bool> {
    const WINDOW: usize = 1 << 30;
    if len == 0 {
        return Some(false);
    }
    if !mincore_answers_for(file) {
        return None;
    }
    let len = usize::try_from(len).ok()?;
    // SAFETY: the mapping is passed to mincore only. No byte is read or written through it,
    // so a file that is truncated meanwhile cannot fault here.
    let map = unsafe { memmap2::MmapOptions::new().len(len).map(file) }.ok()?;
    // SAFETY: sysconf reads a constant of the running kernel.
    let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    if page == 0 {
        return None;
    }
    let mut resident = vec![0u8; WINDOW.min(len).div_ceil(page)];
    let mut at = 0;
    while at < len {
        let count = WINDOW.min(len - at);
        let pages = count.div_ceil(page);
        // SAFETY: `at..at + count` lies inside `map`, which stays mapped for the call, and
        // `resident` has a byte for each page of it.
        let rc = unsafe {
            libc::mincore(
                map.as_ptr().add(at).cast_mut().cast(),
                count,
                resident.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return None;
        }
        if resident[..pages].iter().any(|byte| byte & 1 == 1) {
            return Some(true);
        }
        at += count;
    }
    Some(false)
}

/// Whether `mincore` answers for `file`. The kernel reports every page of a file mapping
/// as in the page cache to a caller that neither owns the file nor could open it for
/// writing, so only a file that is this user's, or that opens for writing, is asked about.
/// The open writes nothing and truncates nothing.
fn mincore_answers_for(file: &File) -> bool {
    use std::os::fd::AsRawFd;
    let owned = file
        .metadata()
        .is_ok_and(|stat| stat.uid() == nix::unistd::geteuid().as_raw());
    owned
        || std::fs::OpenOptions::new()
            .write(true)
            .open(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .is_ok()
}

/// The regular files of the snapshot in `dir` as paths relative to it: `config.json`, then
/// the rest in path order. Lock files and temporaries are left out. With `memory_by_config`
/// the entry `memory.bin` at the top stands for the memory image the config names, whatever
/// is at that name in the directory (the image, or `--memory-dir`'s link to it).
///
/// Anything else that is neither a regular file nor a directory is refused: an archive holds
/// regular files, and leaving such an entry out would export a snapshot that is not the one
/// on this host.
fn snapshot_files(dir: &Path, memory_by_config: bool) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let disks = snapshot_disk_dir(Path::new(""));
    let mut pending = vec![PathBuf::new()];
    while let Some(relative_dir) = pending.pop() {
        let absolute = dir.join(&relative_dir);
        let listing = std::fs::read_dir(&absolute)
            .with_context(|| format!("listing {}", absolute.display()))?;
        for entry in listing {
            let entry = entry.with_context(|| format!("listing {}", absolute.display()))?;
            let relative = relative_dir.join(entry.file_name());
            if memory_by_config && relative == Path::new(SNAPSHOT_MEMORY_FILE) {
                continue;
            }
            if is_lock_or_temporary(&entry.file_name())
                || is_write_set(&entry.file_name())
                || is_keyed_working_set(&entry.file_name())
                // The disks are whole ([`write_archive`]), and then a table says nothing.
                || (relative_dir == disks && crate::storage::arrival::is_table(&relative))
                // Host-local: it names the disk path of the clone that took a disk.
                || (relative_dir == disks && crate::storage::disk::is_taken_marker(&relative))
                || relative == Path::new(crate::storage::snapshot::SNAPSHOT_DISK_SHARDS_SUBDIR)
            {
                continue;
            }
            let kind = entry
                .file_type()
                .with_context(|| format!("reading the type of {}", entry.path().display()))?;
            if kind.is_dir() {
                pending.push(relative);
            } else if kind.is_file() {
                files.push(relative);
            } else {
                bail!(
                    "{} is neither a regular file nor a directory, and an archive carries only \
                     regular files",
                    entry.path().display()
                );
            }
        }
    }
    if memory_by_config {
        files.push(PathBuf::from(SNAPSHOT_MEMORY_FILE));
    }
    files.sort();
    let config = files
        .iter()
        .position(|file| file == Path::new(CONFIG_FILE))
        .with_context(|| format!("{} has no {CONFIG_FILE}", dir.display()))?;
    files[..=config].rotate_right(1);
    Ok(files)
}

/// Whether a file of this name is a lock file or a writer's temporary, which belong to the
/// host and not to the snapshot.
/// A write-set sidecar or its claim (`storage::write_set`). It is named for this host's
/// generation key, which an import does not reproduce, so it is left out and the imported
/// snapshot's first File-backend clone records its own.
fn is_write_set(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy()
        .contains(crate::storage::write_set::SIDECAR_MARK)
}

/// A working set recorded for one workload (`snapshot serve --working-set-key`,
/// `memory.bin.working-set@NAME`). It belongs to this host's serves, like a lock file:
/// `--inherit-working-set` and an import carry only the unkeyed set.
fn is_keyed_working_set(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes()
        .windows(KEYED_WORKING_SET_MARK.len())
        .any(|window| window == KEYED_WORKING_SET_MARK)
}

/// What every keyed working-set file's name holds ([`crate::uffd::WorkingSetStore::path_for`]).
const KEYED_WORKING_SET_MARK: &[u8] = b".working-set@";

fn is_lock_or_temporary(name: &std::ffi::OsStr) -> bool {
    let name = name.as_encoded_bytes();
    name.ends_with(b".lock") || name.ends_with(b".tmp")
}

fn build_manifest(
    data_dir: &Path,
    tag: &str,
    config: &SnapshotConfig,
    generation: &SnapshotGeneration,
    memory: Option<&File>,
    externals: &[External],
) -> Result<ArchiveManifest> {
    let memory = memory
        .map(|file| {
            let meta = file.metadata().context("stat-ing the memory image")?;
            Ok::<_, anyhow::Error>(ManifestMemory {
                len: meta.len(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
            })
        })
        .transpose()?;
    Ok(ArchiveManifest {
        archive_version: ARCHIVE_VERSION,
        arch: std::env::consts::ARCH.to_string(),
        network_boundary_version: config.network_boundary_version,
        container_start_version: config.container_start_version,
        working_set_version: crate::uffd::WORKING_SET_VERSION,
        tag: tag.to_string(),
        kind: config.kind,
        hypervisor: config.metadata.hypervisor,
        data_dir: data_dir.to_path_buf(),
        config_sha256: generation.config_digest_hex(),
        memory,
        firecracker: firecracker_identity(tag, config)?,
        externals: externals
            .iter()
            .map(|external| external.manifest.clone())
            .collect(),
        pmem_owner_uid: pmem_owner_uid(config)?,
        not_shipped: not_shipped(config),
    })
}

/// The Firecracker binary at the path the snapshot recorded, as it is now, at export time:
/// its path, what `--version` prints (memoised by `version_cache` per path, modification
/// time and size) and the SHA-256 of the file. A snapshot records the path only, so a binary
/// replaced at that path after the snapshot was taken is the one this describes.
fn firecracker_identity(tag: &str, config: &SnapshotConfig) -> Result<ManifestFirecracker> {
    let path = config.metadata.firecracker_bin.clone().with_context(|| {
        format!(
            "snapshot '{tag}' records no Firecracker binary, so an importing host could not \
             be checked against the one that wrote it; recreate the snapshot to export it"
        )
    })?;
    let sha256 = sha256_hex(&path)?;
    let version_output = crate::version_cache::version_output(&path)?;
    Ok(ManifestFirecracker {
        path,
        version_output,
        sha256,
    })
}

/// The uid that owns the snapshot's pmem store entries, which is part of each entry's name
/// (`storage::pmem_store`). `None` for a snapshot without pmem devices.
fn pmem_owner_uid(config: &SnapshotConfig) -> Result<Option<u32>> {
    let mut owner = None;
    for device in &config.metadata.pmem_devices {
        let uid = std::fs::metadata(&device.path)
            .with_context(|| format!("reading the owner of the pmem image {}", device.path))?
            .uid();
        match owner {
            None => owner = Some(uid),
            Some(first) => ensure!(
                first == uid,
                "the snapshot's pmem images belong to uid {first} and uid {uid}, and a \
                 manifest names one owner"
            ),
        }
    }
    Ok(owner)
}

/// What a restore of the snapshot reads that the archive does not carry, one sentence each,
/// for everything else the config records a path for: the mapped directories, the NFS
/// shares and the firmware. The image disk and the pmem images are carried
/// (`manifest.externals`).
///
/// Not listed, because no field of the config names them: a read-only `--disk` file outside
/// the VM's directory (`commands::common::extra_disks_to_snapshot` records only the disks a
/// snapshot keeps in its own directory) and a kernel profile's NVIDIA driver image. A
/// restore reopens both from the paths in Firecracker's VM state.
pub(crate) fn not_shipped(config: &SnapshotConfig) -> Vec<String> {
    let metadata = &config.metadata;
    let mut list = Vec::new();
    for volume in &metadata.volumes {
        list.push(format!(
            "The directory {} is mapped into the guest at {}.",
            volume.host_path.display(),
            volume.guest_path
        ));
    }
    for share in &metadata.nfs_shares {
        list.push(format!(
            "The directory {} is exported over NFS and mounted in the guest at {}.",
            share.host_path, share.mount_path
        ));
    }
    if let Some(path) = &metadata.firmware {
        list.push(format!(
            "The UEFI firmware {} is booted again when the guest restarts.",
            path.display()
        ));
    }
    list
}

/// SHA-256 of the file at `path`, in hex.
pub(crate) fn sha256_hex(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(
        &mut file,
        &mut crate::storage::disk_dir::HashWriter(&mut hasher),
    )
    .with_context(|| format!("reading {}", path.display()))?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::storage::snapshot::{
        SNAPSHOT_CONTAINER_START_VERSION, SNAPSHOT_NETWORK_BOUNDARY_VERSION,
    };
    use crate::storage::snapshot_archive::{ArchiveReader, EntryName, CHUNK};
    use crate::storage::SnapshotType;
    use crate::uffd::page_cache_testing::resident_pages;
    use memmap2::MmapOptions;
    use std::os::unix::fs::{FileExt, PermissionsExt};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    pub(crate) const TAG: &str = "example-tag";
    pub(crate) const PAGE: u64 = 4096;
    pub(crate) const MIB: u64 = 1 << 20;
    pub(crate) const MEMORY_LEN: u64 = 8 * MIB;
    const VERSION_OUTPUT: &str = "Firecracker v0.0.0-example\n";

    /// A directory on the filesystem the snapshot store is on, which keeps a 4 KiB hole and
    /// lets a file be dropped from the page cache. `sparse` and the page cache tests check
    /// that it does both.
    pub(crate) fn test_dir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("snapshot-export-test-")
            .tempdir_in("/mnt/fcvm-btrfs")
            .expect("a test directory under /mnt/fcvm-btrfs")
    }

    /// `len` bytes that are never zero and differ from offset to offset.
    pub(crate) fn pattern(seed: u64, len: u64) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state as u8) | 1
            })
            .collect()
    }

    /// The file `path` of `len` bytes holding `runs` and nothing else, synced so its extents
    /// are settled.
    pub(crate) fn sparse(path: &Path, len: u64, runs: &[(u64, Vec<u8>)]) {
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        assert_eq!(
            file.metadata().unwrap().blksize(),
            PAGE,
            "control: {} is on a filesystem that cannot keep a 4 KiB hole",
            path.display()
        );
        file.set_len(len).unwrap();
        for (offset, bytes) in runs {
            file.write_all_at(bytes, *offset).unwrap();
        }
        file.sync_all().unwrap();
    }

    /// The data runs of the file at `path` as `(start, end)`, the way an archive stores
    /// them: whole 512-byte blocks, clipped to the file's length, runs that touch merged.
    pub(crate) fn data_runs(path: &Path) -> Vec<(u64, u64)> {
        let file = File::open(path).unwrap();
        let len = file.metadata().unwrap().len();
        let mut runs: Vec<(u64, u64)> = Vec::new();
        crate::uffd::for_each_data_run(&file, len, |start, end| {
            let (start, end) = (start / 512 * 512, (end.div_ceil(512) * 512).min(len));
            match runs.last_mut() {
                Some(last) if last.1 >= start => last.1 = end,
                _ => runs.push((start, end)),
            }
        })
        .unwrap();
        runs
    }

    /// A snapshot directory as `snapshot create` leaves one, under a snapshot store of its
    /// own, with the files a serve adds beside the memory image.
    pub(crate) struct Fake {
        pub(crate) root: tempfile::TempDir,
        pub(crate) host: ExportHost,
        tag: String,
    }

    impl Fake {
        pub(crate) fn dir(&self) -> PathBuf {
            self.host.snapshots_dir.join(&self.tag)
        }

        pub(crate) fn memory(&self) -> PathBuf {
            self.dir().join(SNAPSHOT_MEMORY_FILE)
        }

        pub(crate) fn firecracker(&self) -> PathBuf {
            self.root.path().join("firecracker")
        }

        fn host(&self) -> ExportHost {
            self.host.clone()
        }

        /// The names in the reclaim owner directory that belong to an export.
        fn export_records(&self) -> Vec<String> {
            let dir = crate::reclaim::owner_dir_in(&self.host.data_dir).unwrap();
            crate::reclaim::record_file_names(&dir)
                .into_iter()
                .filter(|name| name.contains("export-"))
                .collect()
        }
    }

    pub(crate) fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// The config a create writes for the snapshot `TAG` in `dir`, naming `firecracker` as
    /// its binary.
    fn fake_config(dir: &Path, firecracker: &Path) -> SnapshotConfig {
        let mut vm = crate::state::VmState::new(
            "vm-export".to_string(),
            "example-image".to_string(),
            1,
            (MEMORY_LEN / MIB) as u32,
        );
        vm.config.source_vsock_socket_path = Some(PathBuf::from("/run/example-vsock/vsock.sock"));
        let mut config = crate::commands::common::build_snapshot_config(
            &vm,
            TAG,
            SnapshotType::User,
            dir,
            Vec::new(),
            Vec::new(),
            None,
        )
        .unwrap();
        config.metadata.firecracker_bin = Some(firecracker.to_path_buf());
        config
    }

    pub(crate) fn fake_snapshot() -> Fake {
        fake_snapshot_with(|_| {})
    }

    /// [`fake_snapshot`] with `edit` applied to the config before it is written.
    pub(crate) fn fake_snapshot_with(edit: impl FnOnce(&mut SnapshotConfig)) -> Fake {
        fake_snapshot_tagged(TAG, edit)
    }

    /// [`fake_snapshot_with`] in the directory of `tag`.
    fn fake_snapshot_tagged(tag: &str, edit: impl FnOnce(&mut SnapshotConfig)) -> Fake {
        let root = test_dir();
        let host = ExportHost {
            snapshots_dir: root.path().join("snapshots"),
            data_dir: root.path().join("data"),
            image_cache_dir: root.path().join("assets/image-cache"),
            processors: 8,
        };
        let fake = Fake {
            root,
            host,
            tag: tag.to_string(),
        };
        let dir = fake.dir();
        crate::paths::ensure_dir(dir.join("disk")).unwrap();

        std::fs::write(
            fake.firecracker(),
            format!("#!/bin/sh\nprintf '%s' '{VERSION_OUTPUT}'\n"),
        )
        .unwrap();
        std::fs::set_permissions(fake.firecracker(), std::fs::Permissions::from_mode(0o755))
            .unwrap();

        let mut config = fake_config(&dir, &fake.firecracker());
        edit(&mut config);
        std::fs::write(
            dir.join(CONFIG_FILE),
            serde_json::to_vec_pretty(&config).unwrap(),
        )
        .unwrap();

        // Data at the start, a run longer than one copy buffer, and a hole at the end.
        sparse(
            &fake.memory(),
            MEMORY_LEN,
            &[(0, pattern(1, PAGE)), (MIB, pattern(2, 2 * MIB + PAGE))],
        );
        // A hole at the start and data up to the last byte.
        sparse(
            &dir.join("disk/disk.raw"),
            4 * MIB,
            &[
                (MIB, pattern(3, 2 * PAGE)),
                (4 * MIB - PAGE, pattern(4, PAGE)),
            ],
        );
        std::fs::write(dir.join("vmstate.bin"), pattern(5, 5000)).unwrap();
        std::fs::write(dir.join("volume-5000-inode-table.json"), b"{}").unwrap();
        // What a serve keeps beside the memory image: the working set, the lock that orders
        // its writers, and a writer's temporary.
        std::fs::write(dir.join("memory.bin.working-set"), pattern(6, 300)).unwrap();
        std::fs::write(dir.join("memory.bin.working-set.lock"), b"").unwrap();
        // The File backend's write set and the claim of its recording, which stay behind.
        std::fs::write(
            dir.join("memory.bin.write-set-0123456789abcdef"),
            b"0 4096\n",
        )
        .unwrap();
        std::fs::write(dir.join("memory.bin.write-set-0123456789abcdef.claim"), b"").unwrap();
        std::fs::write(
            dir.join(format!(
                "memory.bin.working-set.{}.tmp",
                uuid::Uuid::new_v4()
            )),
            pattern(7, 100),
        )
        .unwrap();
        fake
    }

    /// The external files of a fake snapshot ([`fake_snapshot_with_externals`]).
    pub(crate) struct Externals {
        /// The image disk, in the fake's image cache.
        pub(crate) image_disk: PathBuf,
        /// The pmem device the snapshot maps: an entry of the store under the fake's data
        /// directory, published by a `--pmem` run's own ingest.
        pub(crate) pmem: crate::state::types::PmemDevice,
    }

    pub(crate) const IMAGE_DISK_LEN: u64 = 3 * MIB;
    pub(crate) const PMEM_LEN: u64 = crate::storage::pmem::PMEM_ALIGNMENT;

    impl Fake {
        /// Where the fake host keeps image disks.
        pub(crate) fn image_cache(&self) -> PathBuf {
            self.host.image_cache_dir.clone()
        }

        /// Rewrite the snapshot's config with `edit` applied.
        pub(crate) fn edit_config(&self, edit: impl FnOnce(&mut SnapshotConfig)) {
            let path = self.dir().join(CONFIG_FILE);
            let mut config: SnapshotConfig =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            edit(&mut config);
            std::fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        }
    }

    /// [`fake_snapshot`] whose config names an image disk, with the identity a launch
    /// records for it, and one pmem device.
    ///
    /// The image disk has a hole at each end. The pmem entry is what a `--pmem` run of a
    /// 2 MiB image leaves in the store under the fake's data directory.
    pub(crate) fn fake_snapshot_with_externals() -> (Fake, Externals) {
        let fake = fake_snapshot();
        let image_disk = fake.image_cache().join("0123456789abcdef.storage-v2.img");
        crate::paths::ensure_dir(fake.image_cache()).unwrap();
        sparse(
            &image_disk,
            IMAGE_DISK_LEN,
            &[
                (PAGE, pattern(11, 2 * PAGE)),
                (MIB, pattern(12, MIB + PAGE)),
            ],
        );
        let identity = format!("sha256:{}", sha256_hex(&image_disk).unwrap());

        let models = fake.root.path().join("models");
        std::fs::create_dir(&models).unwrap();
        let source = models.join("model.img");
        sparse(
            &source,
            PMEM_LEN,
            &[(0, pattern(21, PAGE)), (MIB, pattern(22, 3 * PAGE))],
        );
        let store = crate::storage::pmem_store::PmemStore::open(&fake.host.data_dir).unwrap();
        let pmem = crate::storage::pmem::resolve_pmem_devices(
            &store,
            &[format!("{}:/models:ro", source.display())],
            &[],
        )
        .unwrap()
        .remove(0);

        fake.edit_config(|config| {
            config.metadata.image_disk_path = Some(image_disk.clone());
            config.metadata.image_disk_identity = Some(identity);
            config.metadata.pmem_devices = vec![pmem.clone()];
        });
        (fake, Externals { image_disk, pmem })
    }

    /// An output a test keeps a handle on, so it can read what an export that failed wrote.
    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// An output that runs `before` ahead of every write, with the bytes about to be
    /// written.
    struct Hooked<F> {
        out: SharedBuf,
        before: F,
    }

    impl<F: FnMut(&[u8])> Write for Hooked<F> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            (self.before)(buf);
            self.out.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// An output that refuses the first write `refuse` picks, and every write after it. It
    /// keeps the bytes of the write it refused.
    struct Refusing<F> {
        out: SharedBuf,
        refuse: F,
        refused: Arc<Mutex<Option<Vec<u8>>>>,
    }

    impl<F: FnMut(&[u8]) -> bool> Write for Refusing<F> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut refused = self.refused.lock().unwrap();
            if refused.is_none() && (self.refuse)(buf) {
                *refused = Some(buf.to_vec());
            }
            if refused.is_some() {
                return Err(std::io::Error::other("the reader of the archive is gone"));
            }
            self.out.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Where `needle` starts in `haystack`.
    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    /// The message of the failure of an export of `fake` into `out`.
    async fn export_failure<W: Write + Send + 'static>(fake: &Fake, out: W) -> String {
        match export_snapshot(&fake.host, &fake.tag, out).await {
            Ok(_) => panic!("the export succeeded"),
            Err(error) => format!("{error:#}"),
        }
    }

    /// One file read back from an archive.
    #[derive(Debug)]
    struct ReadBack {
        name: PathBuf,
        /// Its data runs as `(start, end)`, pieces that touch merged.
        runs: Vec<(u64, u64)>,
        /// The whole file: the runs' bytes at their offsets, zeros everywhere else.
        bytes: Vec<u8>,
    }

    /// Read `archive` to its verified end.
    fn read_archive(archive: &[u8]) -> Result<(ArchiveManifest, Vec<ReadBack>)> {
        let mut reader = ArchiveReader::new(archive)?;
        let manifest = reader.manifest().clone();
        let mut files = Vec::new();
        while let Some(entry) = reader.next_entry()? {
            // An external file reads back under its name in the archive, `external/<n>`.
            let name = match entry.name {
                EntryName::Snapshot(name) => name,
                EntryName::External(index) => PathBuf::from(format!("external/{index}")),
            };
            let mut bytes = vec![0u8; usize::try_from(entry.len)?];
            let mut runs: Vec<(u64, u64)> = Vec::new();
            while let Some((offset, piece)) = reader.next_run()? {
                let end = offset + piece.len() as u64;
                bytes[offset as usize..end as usize].copy_from_slice(piece);
                match runs.last_mut() {
                    Some(last) if last.1 == offset => last.1 = end,
                    _ => runs.push((offset, end)),
                }
            }
            files.push(ReadBack { name, runs, bytes });
        }
        Ok((manifest, files))
    }

    /// `read` holds the file at `source`: its length, its data runs and its bytes.
    fn assert_reads_back(read: &ReadBack, source: &Path) {
        let expected = std::fs::read(source).unwrap();
        assert_eq!(
            read.bytes.len(),
            expected.len(),
            "length of {}",
            read.name.display()
        );
        assert_eq!(
            read.runs,
            data_runs(source),
            "data runs of {}",
            read.name.display()
        );
        assert!(read.bytes == expected, "bytes of {}", read.name.display());
    }

    fn sha256_of(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    /// A working set a serve recorded for one workload (`--working-set-key`) stays behind,
    /// with its lock, as the host's: an import carries only the unkeyed set.
    #[tokio::test]
    async fn an_export_leaves_keyed_working_sets_behind() {
        let fake = fake_snapshot();
        let dir = fake.dir();
        std::fs::write(dir.join("memory.bin.working-set@start"), pattern(8, 300)).unwrap();
        std::fs::write(dir.join("memory.bin.working-set@start.lock"), b"").unwrap();

        let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        let (_, files) = read_archive(&archive).unwrap();

        let names: Vec<&str> = files
            .iter()
            .map(|file| file.name.to_str().unwrap())
            .collect();
        assert!(
            names.contains(&"memory.bin.working-set"),
            "control: the unkeyed set is carried: {names:?}"
        );
        assert!(
            !names.iter().any(|name| name.contains('@')),
            "a keyed working set was exported: {names:?}"
        );
    }

    /// Host-local reflink shards (`disk-shards/`) stay behind on export and are rebuilt on
    /// import if needed.
    #[tokio::test]
    async fn an_export_leaves_disk_shards_behind() {
        let fake = fake_snapshot();
        let shards_dir = fake
            .dir()
            .join(crate::storage::snapshot::SNAPSHOT_DISK_SHARDS_SUBDIR);
        std::fs::create_dir(&shards_dir).unwrap();
        std::fs::write(shards_dir.join("0.raw"), pattern(8, 400)).unwrap();

        let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        let (_, files) = read_archive(&archive).unwrap();

        let names: Vec<&str> = files
            .iter()
            .map(|file| file.name.to_str().unwrap())
            .collect();
        assert!(
            names.contains(&"disk/disk.raw"),
            "control: disk/disk.raw is carried: {names:?}"
        );
        assert!(
            !names
                .iter()
                .any(|name| name.starts_with(crate::storage::snapshot::SNAPSHOT_DISK_SHARDS_SUBDIR)),
            "disk-shards were exported: {names:?}"
        );
    }

    /// The export the command runs, read back with the archive reader: the snapshot's files
    /// by relative path with their lengths, hole maps and bytes, `config.json` first and
    /// byte for byte, no lock file and no temporary, and a manifest with every field filled
    /// from this host and this snapshot.
    #[tokio::test]
    async fn an_export_reads_back_as_the_snapshot_directory() {
        let fake = fake_snapshot();
        let dir = fake.dir();
        assert_eq!(
            data_runs(&fake.memory()),
            [(0, PAGE), (MIB, 3 * MIB + PAGE)],
            "control: the fake memory image keeps its holes"
        );
        assert_eq!(
            data_runs(&dir.join("disk/disk.raw")),
            [(MIB, MIB + 2 * PAGE), (4 * MIB - PAGE, 4 * MIB)],
            "control: the fake disk keeps its holes"
        );
        assert_eq!(
            names_in(&dir)
                .iter()
                .filter(|name| name.ends_with(".lock") || name.ends_with(".tmp"))
                .count(),
            2,
            "control: the directory holds a lock file and a temporary"
        );

        let (archive, records) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        let (manifest, files) = read_archive(&archive).unwrap();

        let names: Vec<&str> = files
            .iter()
            .map(|file| file.name.to_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "config.json",
                "disk/disk.raw",
                "memory.bin",
                "memory.bin.working-set",
                "vmstate.bin",
                "volume-5000-inode-table.json",
            ]
        );
        for file in &files {
            assert_reads_back(file, &dir.join(&file.name));
        }
        assert_eq!(
            records
                .iter()
                .map(|record| record.name.as_str())
                .collect::<Vec<_>>(),
            names
                .iter()
                .map(|name| format!("snapshot/{name}"))
                .collect::<Vec<_>>(),
            "the records the export returns name the files it wrote"
        );

        let memory = std::fs::metadata(fake.memory()).unwrap();
        assert_eq!(
            manifest,
            ArchiveManifest {
                archive_version: ARCHIVE_VERSION,
                arch: std::env::consts::ARCH.to_string(),
                network_boundary_version: SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                container_start_version: SNAPSHOT_CONTAINER_START_VERSION,
                working_set_version: crate::uffd::WORKING_SET_VERSION,
                tag: TAG.to_string(),
                kind: SnapshotKind::Full,
                hypervisor: Backend::Firecracker,
                data_dir: fake.host.data_dir.clone(),
                config_sha256: sha256_of(&std::fs::read(dir.join(CONFIG_FILE)).unwrap()),
                memory: Some(ManifestMemory {
                    len: MEMORY_LEN,
                    mtime_sec: memory.mtime(),
                    mtime_nsec: memory.mtime_nsec(),
                }),
                firecracker: ManifestFirecracker {
                    path: fake.firecracker(),
                    version_output: VERSION_OUTPUT.to_string(),
                    sha256: sha256_of(&std::fs::read(fake.firecracker()).unwrap()),
                },
                externals: Vec::new(),
                pmem_owner_uid: None,
                not_shipped: Vec::new(),
            }
        );
    }

    /// `snapshot create --memory-dir` leaves `memory.bin` as a link to a file outside the
    /// directory. The export reads the file the config names through the link and archives
    /// it as `memory.bin`.
    #[tokio::test]
    async fn a_memory_image_outside_the_directory_is_archived_as_memory_bin() {
        let fake = fake_snapshot();
        let outside = fake.root.path().join("memory-dir");
        std::fs::create_dir(&outside).unwrap();
        let target = outside.join("fcvm-memory-example.bin");
        std::fs::rename(fake.memory(), &target).unwrap();
        std::os::unix::fs::symlink(&target, fake.memory()).unwrap();

        let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        let (manifest, files) = read_archive(&archive).unwrap();

        let memory = files
            .iter()
            .find(|file| file.name == Path::new("memory.bin"))
            .expect("the archive has no memory.bin");
        assert_reads_back(memory, &target);
        assert_eq!(manifest.memory.map(|memory| memory.len), Some(MEMORY_LEN));
    }

    /// Firecracker writes a hole of less than 64 KiB in the guest's memory as zeros. The
    /// export leaves them out again, so a guest that gets its memory from the archive holds
    /// no page for them.
    #[tokio::test]
    async fn the_memory_images_zero_pages_are_not_exported() {
        let fake = fake_snapshot();
        std::fs::remove_file(fake.memory()).unwrap();
        let zeros = vec![0u8; 15 * PAGE as usize];
        let bytes = [pattern(1, PAGE), zeros, pattern(2, PAGE)].concat();
        sparse(&fake.memory(), MEMORY_LEN, &[(MIB, bytes)]);
        assert_eq!(
            data_runs(&fake.memory()),
            [(MIB, MIB + 17 * PAGE)],
            "control: the zeros are data in the file"
        );

        let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();

        let mut reader = ArchiveReader::new(archive.as_slice()).unwrap();
        let mut runs = Vec::new();
        while let Some(entry) = reader.next_entry().unwrap() {
            if entry.name == EntryName::Snapshot("memory.bin".into()) {
                while let Some((offset, bytes)) = reader.next_run().unwrap() {
                    runs.push((offset, offset + bytes.len() as u64));
                }
            }
        }
        assert_eq!(
            runs,
            [(MIB, MIB + PAGE), (MIB + 16 * PAGE, MIB + 17 * PAGE)]
        );
    }

    /// A disk-only snapshot has no memory image: the manifest says so and the archive has
    /// no `memory.bin`.
    #[tokio::test]
    async fn a_disk_only_snapshot_exports_without_a_memory_image() {
        let fake = fake_snapshot_with(|config| config.kind = SnapshotKind::DiskOnly);
        std::fs::remove_file(fake.memory()).unwrap();
        std::fs::remove_file(fake.dir().join("vmstate.bin")).unwrap();

        let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        let (manifest, files) = read_archive(&archive).unwrap();

        assert_eq!(manifest.kind, SnapshotKind::DiskOnly);
        assert_eq!(manifest.memory, None);
        let names: Vec<&str> = files
            .iter()
            .map(|file| file.name.to_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "config.json",
                "disk/disk.raw",
                "memory.bin.working-set",
                "volume-5000-inode-table.json",
            ]
        );
    }

    #[tokio::test]
    async fn a_cloud_hypervisor_snapshot_is_refused() {
        let fake = fake_snapshot_with(|config| {
            config.metadata.hypervisor = Backend::CloudHypervisor;
        });
        let out = SharedBuf::default();

        let message = export_failure(&fake, out.clone()).await;

        assert!(
            message.contains("Cloud Hypervisor") && message.contains("Firecracker snapshots only"),
            "the refusal does not say why: {message}"
        );
        assert!(
            out.bytes().is_empty(),
            "the export wrote {} bytes before it refused",
            out.bytes().len()
        );
    }

    /// A snapshot can record no Firecracker binary (the one its VM ran was replaced before
    /// the snapshot was taken), and its manifest could not name one. The refusal comes after
    /// the memory image is marked in use and before it is read, so the image keeps the pages
    /// it had in the page cache.
    #[tokio::test]
    async fn a_snapshot_that_records_no_firecracker_is_refused() {
        let fake = fake_snapshot_with(|config| config.metadata.firecracker_bin = None);
        let out = SharedBuf::default();
        let memory = File::open(fake.memory()).unwrap();
        // SAFETY: the file is private to this test and is not written again.
        let mapped = unsafe { MmapOptions::new().len(MEMORY_LEN as usize).map(&memory) }.unwrap();
        std::fs::read(fake.memory()).unwrap();
        let cached = resident_pages(&mapped, 0, MEMORY_LEN);
        assert!(cached > 0, "control: a file that was just read is cached");

        let message = export_failure(&fake, out.clone()).await;

        assert!(
            message.contains("records no Firecracker binary"),
            "{message}"
        );
        assert!(out.bytes().is_empty());
        assert_eq!(
            resident_pages(&mapped, 0, MEMORY_LEN),
            cached,
            "an export that read nothing of the memory image dropped it from the page cache"
        );
        assert!(!in_use(&fake.memory()), "the refused export kept its mark");
    }

    /// A link in the directory that is not the memory image is refused, not left out.
    #[tokio::test]
    async fn an_entry_an_archive_cannot_carry_is_refused() {
        let fake = fake_snapshot();
        let stray = fake.dir().join("disk/stray-link");
        std::os::unix::fs::symlink("/example/elsewhere", &stray).unwrap();
        let out = SharedBuf::default();

        let message = export_failure(&fake, out.clone()).await;

        assert!(
            message.contains("stray-link")
                && message.contains("neither a regular file nor a directory"),
            "{message}"
        );
        assert!(out.bytes().is_empty());
    }

    /// The function that decides whether stdout can take an archive, on a real terminal (the
    /// slave side of a pty) and on a file.
    #[test]
    fn a_terminal_is_refused_as_the_archive_output() {
        let pty = nix::pty::openpty(None, None).unwrap();
        let error = archive_output(&pty.slave).unwrap_err();
        assert!(
            format!("{error:#}").contains("terminal"),
            "the refusal does not say why: {error:#}"
        );

        // Control: a file is accepted, and the result writes into that same file.
        let file = tempfile::tempfile().unwrap();
        let mut out = archive_output(&file).unwrap();
        out.write_all(b"archive").unwrap();
        assert_eq!(file.metadata().unwrap().len(), 7);
    }

    /// `config.json` is rewritten in place while the export is writing: the export fails,
    /// before `finish()`, so what it wrote has no trailer and no reader takes it for an archive.
    #[tokio::test]
    async fn a_config_that_changes_during_the_export_fails_it_and_leaves_no_archive() {
        let fake = fake_snapshot();
        let config_path = fake.dir().join(CONFIG_FILE);
        let out = SharedBuf::default();
        let mut changed = false;
        let hooked = Hooked {
            out: out.clone(),
            before: move |_: &[u8]| {
                if !changed {
                    changed = true;
                    // Still a config the loader accepts: only its bytes differ.
                    let mut config = std::fs::read(&config_path).unwrap();
                    config.push(b'\n');
                    std::fs::write(&config_path, config).unwrap();
                }
            },
        };

        let message = export_failure(&fake, hooked).await;

        assert!(
            message.contains("config.json changed while snapshot 'example-tag' was exported"),
            "the failure is not the export's own check of the config: {message}"
        );
        assert!(
            !out.bytes().is_empty(),
            "control: the export had written part of the archive when it failed"
        );
        let read = read_archive(&out.bytes());
        assert!(
            read.is_err(),
            "a reader accepted what the failed export wrote"
        );

        // Control: the same snapshot, left alone, exports and reads back.
        let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        read_archive(&archive).unwrap();
    }

    /// A create of the tag takes the tag's lock exclusively. While an export is writing it
    /// waits, and it gets the lock once the export has ended.
    #[tokio::test]
    async fn a_create_of_the_tag_waits_until_the_export_ends() {
        let fake = fake_snapshot();
        let out = SharedBuf::default();
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let mut stopped = false;
        let hooked = Hooked {
            out: out.clone(),
            before: move |_: &[u8]| {
                if !stopped {
                    stopped = true;
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            },
        };
        let host = fake.host();
        let export = tokio::spawn(async move { export_snapshot(&host, TAG, hooked).await });
        tokio::time::timeout(Duration::from_secs(60), entered_rx.recv())
            .await
            .expect("the export never wrote")
            .unwrap();

        let dir = fake.dir();
        let mut create = tokio::spawn(async move {
            crate::commands::common::acquire_snapshot_create_generation_locks(
                &dir,
                None,
                crate::commands::common::ParentLock::Shared,
            )
            .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(500), &mut create)
                .await
                .is_err(),
            "a create took the tag's lock while its export was still writing"
        );

        release_tx.send(()).unwrap();
        export.await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(30), create)
            .await
            .expect("the create did not get the lock after the export ended")
            .unwrap()
            .unwrap();
        read_archive(&out.bytes()).unwrap();
    }

    /// Whether a release pass would find the file at `path` in use: a reader's mark refuses
    /// the exclusive lock a pass takes.
    fn in_use(path: &Path) -> bool {
        let file = File::open(path).unwrap();
        match file.try_lock().map_err(std::io::Error::from) {
            Ok(()) => false,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => true,
            Err(error) => panic!("locking {}: {error}", path.display()),
        }
    }

    /// The memory image carries the in-use mark while its data is written, and has lost it and is
    /// gone from the page cache when the export ends.
    #[tokio::test]
    async fn the_memory_image_is_in_use_while_it_is_written_and_leaves_the_page_cache_after() {
        let fake = fake_snapshot();
        let memory = fake.memory();
        // For mincore only: no page is touched through the mapping, so none is mapped.
        let file = File::open(&memory).unwrap();
        // SAFETY: the file is private to this test and is not written again.
        let mapped = unsafe { MmapOptions::new().len(MEMORY_LEN as usize).map(&file) }.unwrap();
        std::fs::read(&memory).unwrap();
        assert!(
            resident_pages(&mapped, 0, MEMORY_LEN) > 0,
            "control: a file that was just read is in the page cache"
        );
        assert!(!in_use(&memory), "control: nothing holds the memory image");

        // Each write of a full copy buffer is memory data: no other file here is that long.
        let probes = Arc::new(Mutex::new(Vec::new()));
        let hooked = Hooked {
            out: SharedBuf::default(),
            before: {
                let (probes, memory) = (probes.clone(), memory.clone());
                move |buf: &[u8]| probes.lock().unwrap().push((buf.len(), in_use(&memory)))
            },
        };
        export_snapshot(&fake.host, TAG, hooked).await.unwrap();

        let probes = probes.lock().unwrap().clone();
        let during: Vec<bool> = probes
            .iter()
            .filter(|(len, _)| *len == CHUNK)
            .map(|(_, held)| *held)
            .collect();
        assert_eq!(
            during,
            [true, true],
            "the memory image was not marked in use while its two full buffers were written"
        );
        assert!(!in_use(&memory), "the mark outlived the export");
        assert_eq!(
            resident_pages(&mapped, 0, MEMORY_LEN),
            0,
            "the exported memory image is still in the page cache"
        );
    }

    /// Another reader of the memory image (a memory server, a VM restored through the File
    /// backend) holds the mark: the export leaves the image in the page cache and the
    /// reader's mark where it was.
    #[tokio::test]
    async fn a_memory_image_another_reader_holds_stays_in_the_page_cache() {
        let fake = fake_snapshot();
        let memory = fake.memory();
        let reader = File::open(&memory).unwrap();
        crate::uffd::mark_in_use(&reader).await.unwrap();
        // SAFETY: the file is private to this test and is not written again.
        let mapped = unsafe { MmapOptions::new().len(MEMORY_LEN as usize).map(&reader) }.unwrap();

        export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();

        assert!(
            resident_pages(&mapped, 0, MEMORY_LEN) > 0,
            "the export dropped a memory image another reader holds in use"
        );
        assert!(in_use(&memory), "the other reader lost its mark");
    }

    /// The archive lands under the name it was asked for, whole, readable by its owner only,
    /// and replaces what had the name. Nothing else is left beside it or in the reclaim
    /// records.
    #[tokio::test]
    async fn an_export_to_a_file_installs_the_whole_archive_and_nothing_else() {
        let fake = fake_snapshot();
        let out_dir = fake.root.path().join("out");
        std::fs::create_dir(&out_dir).unwrap();
        let output = out_dir.join("snapshot.archive");
        std::fs::write(&output, b"an older archive").unwrap();

        export_to_file(&fake.host, TAG, &output).await.unwrap();

        let (_, files) = read_archive(&std::fs::read(&output).unwrap()).unwrap();
        assert_eq!(files.len(), 6);
        assert_eq!(
            std::fs::metadata(&output).unwrap().mode() & 0o777,
            0o600,
            "the archive holds the guest's memory"
        );
        assert_eq!(names_in(&out_dir), ["snapshot.archive"]);
        assert_eq!(fake.export_records(), Vec::<String>::new());
    }

    /// An export that fails after it created its temporary removes it, keeps the file that
    /// had the name, and leaves no reclaim record.
    #[tokio::test]
    async fn a_failed_export_to_a_file_keeps_the_old_file_and_no_temporary() {
        let fake = fake_snapshot_with(|config| {
            config.metadata.hypervisor = Backend::CloudHypervisor;
        });
        let out_dir = fake.root.path().join("out");
        std::fs::create_dir(&out_dir).unwrap();
        let output = out_dir.join("snapshot.archive");
        std::fs::write(&output, b"an older archive").unwrap();

        export_to_file(&fake.host, TAG, &output).await.unwrap_err();

        assert_eq!(std::fs::read(&output).unwrap(), b"an older archive");
        assert_eq!(names_in(&out_dir), ["snapshot.archive"]);
        assert_eq!(fake.export_records(), Vec::<String>::new());
    }

    /// An `--output` that names a file the export reads would have the archive renamed over
    /// it: the snapshot's config, its memory image where `--memory-dir` put it, the image
    /// disk or pmem entry it carries, or the Firecracker binary it records. A new name inside
    /// the snapshot's directory would make the archive one of the snapshot's files. Each is
    /// refused before anything is written, and every file keeps its bytes.
    #[tokio::test]
    async fn an_output_that_is_a_file_of_the_exported_snapshot_is_refused() {
        let (fake, externals) = fake_snapshot_with_externals();
        let memory_dir = fake.root.path().join("memory-dir");
        std::fs::create_dir(&memory_dir).unwrap();
        let memory = memory_dir.join("fcvm-memory-example.bin");
        std::fs::rename(fake.memory(), &memory).unwrap();
        std::os::unix::fs::symlink(&memory, fake.memory()).unwrap();

        for output in [
            fake.dir().join(CONFIG_FILE),
            fake.dir().join("disk").join("disk.raw"),
            fake.dir().join("snapshot.archive"),
            memory.clone(),
            externals.image_disk.clone(),
            PathBuf::from(&externals.pmem.path),
            fake.firecracker(),
        ] {
            let parent = output.parent().unwrap().to_path_buf();
            let names = names_in(&parent);
            let bytes = std::fs::read(&output).ok();

            let error = export_to_file(&fake.host, TAG, &output)
                .await
                .expect_err(&format!(
                    "an export to {} was not refused",
                    output.display()
                ));

            assert!(
                format!("{error:#}").contains("--output"),
                "{}: {error:#}",
                output.display()
            );
            assert_eq!(
                std::fs::read(&output).ok(),
                bytes,
                "{} was written",
                output.display()
            );
            assert_eq!(names_in(&parent), names, "{}", output.display());
            assert_eq!(fake.export_records(), Vec::<String>::new());
        }
        // Control: the snapshot exports to a file of its own.
        let out_dir = fake.root.path().join("out");
        std::fs::create_dir(&out_dir).unwrap();
        export_to_file(&fake.host, TAG, &out_dir.join("snapshot.archive"))
            .await
            .unwrap();
    }

    /// The rename would replace a directory entry that is not a file: a link stays a link
    /// and its target is not written.
    #[tokio::test]
    async fn an_output_that_is_not_a_regular_file_is_refused() {
        let fake = fake_snapshot();
        let out_dir = fake.root.path().join("out");
        std::fs::create_dir(&out_dir).unwrap();
        let target = out_dir.join("target");
        std::fs::write(&target, b"kept").unwrap();
        let link = out_dir.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let error = export_to_file(&fake.host, TAG, &link).await.unwrap_err();

        assert!(
            format!("{error:#}").contains("not a regular file"),
            "{error:#}"
        );
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"kept");
        assert_eq!(names_in(&out_dir), ["link", "target"]);
    }

    /// `<x>.creating` and `<x>.old` are the directories a create of `<x>` works in, and it
    /// holds the lock of `<x>` for them, not theirs. With that create in flight (its lock
    /// held here) an export of either name is refused before it writes anything.
    #[tokio::test]
    async fn a_tag_that_names_a_creates_working_directory_is_refused() {
        for suffix in ["creating", "old"] {
            let tag = format!("{TAG}.{suffix}");
            let fake = fake_snapshot_tagged(&tag, |_| {});
            let _create = crate::commands::common::acquire_snapshot_create_generation_locks(
                &fake.host.snapshots_dir.join(TAG),
                None,
                crate::commands::common::ParentLock::Shared,
            )
            .await
            .unwrap();
            let out = SharedBuf::default();

            let message = export_failure(&fake, out.clone()).await;

            assert!(
                message.contains(&format!("refuses the tag '{tag}'"))
                    && message.contains(&format!("create of snapshot '{TAG}'")),
                "{suffix}: the refusal does not say why: {message}"
            );
            assert!(
                out.bytes().is_empty(),
                "{suffix}: the export wrote {} bytes before it refused",
                out.bytes().len()
            );
        }
    }

    /// The memory image is read from the path the config records and every other file from
    /// the directory. A config whose path is another file than the directory's `memory.bin`
    /// fails the export before it writes anything.
    #[tokio::test]
    async fn a_recorded_memory_path_that_is_not_the_directorys_memory_bin_fails_the_export() {
        let fake = fake_snapshot();
        let elsewhere = fake.root.path().join("another-memory.bin");
        sparse(&elsewhere, MEMORY_LEN, &[(0, pattern(9, PAGE))]);
        let config_path = fake.dir().join(CONFIG_FILE);
        let mut config: SnapshotConfig =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        config.memory_path = elsewhere.clone();
        std::fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        let out = SharedBuf::default();

        let message = export_failure(&fake, out.clone()).await;

        assert!(
            message.contains("another-memory.bin")
                && message.contains("which is not the file at")
                && message.contains("example-tag/memory.bin"),
            "the failure does not name the two files: {message}"
        );
        assert!(out.bytes().is_empty());
        assert!(!in_use(&elsewhere), "the failed export kept its mark");
    }

    /// The output fails while the memory image's headers are written. The image has been read
    /// by then, for its zero pages, so it leaves the page cache like one that was written.
    #[tokio::test]
    async fn a_failure_in_the_memory_images_headers_gives_the_image_back() {
        const MEMORY_NAME: &[u8] = b"GNU.sparse.name=snapshot/memory.bin\n";
        let fake = fake_snapshot();
        // One run that leaves 1024 bytes of the export's buffer free. The memory image's two
        // pax blocks fill them, and its file header is the write that empties the buffer
        // into the output.
        let disk = fake.dir().join("disk/disk.raw");
        std::fs::remove_file(&disk).unwrap();
        let disk_len = OUTPUT_BUFFER as u64 - 1024;
        sparse(&disk, disk_len, &[(0, pattern(8, disk_len))]);
        let memory = File::open(fake.memory()).unwrap();
        // SAFETY: the file is private to this test and is not written again.
        let mapped = unsafe { MmapOptions::new().len(MEMORY_LEN as usize).map(&memory) }.unwrap();
        std::fs::read(fake.memory()).unwrap();
        let cached = resident_pages(&mapped, 0, MEMORY_LEN);
        assert!(cached > 0, "control: a file that was just read is cached");

        let refused = Arc::new(Mutex::new(None));
        let out = Refusing {
            out: SharedBuf::default(),
            refuse: |buf: &[u8]| find(buf, MEMORY_NAME).is_some(),
            refused: refused.clone(),
        };
        let message = export_failure(&fake, out).await;

        assert!(message.contains("writing the archive"), "{message}");
        let refused = refused.lock().unwrap().take().expect(
            "control: the output refused no write, so the memory image's entry was not reached",
        );
        let name_at = find(&refused, MEMORY_NAME).unwrap();
        assert!(
            refused.len() - name_at <= 512,
            "control: the refused write holds {} bytes after the memory image's pax records, \
             so it came after the entry's file header, not while the headers were written",
            refused.len() - name_at
        );
        assert_eq!(
            resident_pages(&mapped, 0, MEMORY_LEN),
            0,
            "an export that failed after it had read the memory image left it in the page cache"
        );
        assert!(!in_use(&fake.memory()), "the failed export kept its mark");
    }

    /// The image is looked through while the disk is written. An export that fails in the disk has
    /// no reason to make the next restore of the snapshot read the image from the disk.
    #[tokio::test]
    async fn a_failure_before_the_memory_images_entry_leaves_a_cached_image_alone() {
        const DISK_NAME: &[u8] = b"GNU.sparse.name=snapshot/disk/disk.raw\n";
        let fake = fake_snapshot();
        // More than the export's buffer holds, so the disk's entry reaches the output.
        let disk = fake.dir().join("disk/disk.raw");
        std::fs::remove_file(&disk).unwrap();
        let disk_len = 2 * OUTPUT_BUFFER as u64;
        sparse(&disk, disk_len, &[(0, pattern(8, disk_len))]);
        let memory = File::open(fake.memory()).unwrap();
        // SAFETY: the file is private to this test and is not written again.
        let mapped = unsafe { MmapOptions::new().len(MEMORY_LEN as usize).map(&memory) }.unwrap();
        std::fs::read(fake.memory()).unwrap();
        let cached = resident_pages(&mapped, 0, MEMORY_LEN);
        assert!(cached > 0, "control: a file that was just read is cached");
        let out = Refusing {
            out: SharedBuf::default(),
            refuse: |buf: &[u8]| find(buf, DISK_NAME).is_some(),
            refused: Default::default(),
        };

        let message = export_failure(&fake, out).await;

        assert!(message.contains("writing the archive"), "{message}");
        assert_eq!(resident_pages(&mapped, 0, MEMORY_LEN), cached);
        assert!(!in_use(&fake.memory()), "the failed export kept its mark");
    }

    /// Every file but the memory image leaves the page cache once its entry is written.
    #[tokio::test]
    async fn the_other_files_leave_the_page_cache_once_their_entries_are_written() {
        const DISK_LEN: u64 = 4 * MIB;
        const STATE_LEN: u64 = 5000;
        let fake = fake_snapshot();
        let disk_path = fake.dir().join("disk/disk.raw");
        let state_path = fake.dir().join("vmstate.bin");
        let (disk, state) = (
            File::open(&disk_path).unwrap(),
            File::open(&state_path).unwrap(),
        );
        // SAFETY: the files are private to this test and are not written again. The mappings
        // are for mincore only: no page is touched through them, so none is mapped.
        let disk = unsafe { MmapOptions::new().len(DISK_LEN as usize).map(&disk) }.unwrap();
        let state = unsafe { MmapOptions::new().len(STATE_LEN as usize).map(&state) }.unwrap();
        File::open(&state_path).unwrap().sync_all().unwrap();
        std::fs::read(&disk_path).unwrap();
        std::fs::read(&state_path).unwrap();
        assert!(
            resident_pages(&disk, 0, DISK_LEN) > 0 && resident_pages(&state, 0, STATE_LEN) > 0,
            "control: files that were just read are in the page cache"
        );

        export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();

        assert_eq!(
            resident_pages(&disk, 0, DISK_LEN),
            0,
            "the exported disk is still in the page cache"
        );
        assert_eq!(
            resident_pages(&state, 0, STATE_LEN),
            0,
            "the exported VM state is still in the page cache"
        );
    }

    /// While a disk is sent, the page cache holds what the readers are ahead of the archive and
    /// little more, not all that was read.
    #[tokio::test]
    async fn a_disk_leaves_the_page_cache_while_it_is_sent() {
        const DISK_LEN: u64 = 384 * MIB;
        // Eight readers with three pieces of 4 MiB each, the pieces on their way to the thread that
        // drops them, what it gathers before it does, and some readahead.
        const MOST: u64 = 192 * MIB;
        /// Notes the most of the disk that was cached when a part of the archive arrived.
        struct Watching {
            disk: memmap2::Mmap,
            since: usize,
            most: Arc<AtomicU64>,
        }
        impl Write for Watching {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.since += buf.len();
                if self.since >= 8 * MIB as usize {
                    self.since = 0;
                    let cached = resident_pages(&self.disk, 0, DISK_LEN) * PAGE;
                    self.most.fetch_max(cached, Ordering::Relaxed);
                }
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let fake = fake_snapshot();
        let path = fake.dir().join("disk/disk.raw");
        let data = pattern(8, MIB);
        let mut disk = File::create(&path).unwrap();
        for _ in 0..DISK_LEN / MIB {
            disk.write_all(&data).unwrap();
        }
        disk.sync_all().unwrap();
        drop_from_page_cache(&disk, &path);
        let disk = File::open(&path).unwrap();
        // SAFETY: the file is private to this test and is not written again. The mapping is for
        // mincore only: no page is touched through it, so none is mapped.
        let disk = unsafe { MmapOptions::new().len(DISK_LEN as usize).map(&disk) }.unwrap();
        assert_eq!(resident_pages(&disk, 0, DISK_LEN), 0, "control: not cached");
        let most = Arc::new(AtomicU64::new(0));
        let out = Watching {
            disk,
            since: 0,
            most: most.clone(),
        };

        export_snapshot(&fake.host, TAG, out).await.unwrap();

        let most = most.load(Ordering::Relaxed);
        assert!(
            most > 0,
            "control: the disk was read through the page cache"
        );
        assert!(
            most <= MOST,
            "{} MiB of the disk were in the page cache at once",
            most / MIB
        );
    }

    /// Where `archive` has the data of its image disk.
    fn image_disk_data(archive: &[u8]) -> std::ops::Range<usize> {
        let (_, files) = read_archive(archive).unwrap();
        let disk = files
            .iter()
            .find(|file| file.name == Path::new("external/0"))
            .unwrap();
        let runs = disk.runs.iter();
        let data: Vec<u8> = runs
            .flat_map(|(start, end)| &disk.bytes[*start as usize..*end as usize])
            .copied()
            .collect();
        let start = find(archive, &data[..4096]).unwrap();
        assert_eq!(&archive[start..start + data.len()], &data[..], "control");
        start..start + data.len()
    }

    /// `archive` without the second in which its export began, which each header has.
    fn without_times(mut archive: Vec<u8>) -> Vec<u8> {
        let mut reader = tar::Archive::new(&archive[..]);
        let entries = reader.entries().unwrap().raw(true);
        let headers: Vec<_> = entries
            .map(|entry| entry.unwrap().raw_header_position() as usize)
            .collect();
        assert!(headers.len() > 4, "control: {} headers", headers.len());
        for at in headers {
            // The time and, after it, the checksum of the header.
            archive[at + 136..at + 156].fill(0);
        }
        archive
    }

    fn without(digest: &str) -> Options {
        Options {
            without_image_disk: Some(digest.to_string()),
            replaces: None,
        }
    }

    /// Lets the change time of the image disk become older than what is kept needs.
    fn settle(disk: &Path) {
        let disk = File::open(disk).unwrap();
        while Key::of(&disk, &FileRuns::of(&disk).unwrap()).is_err() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The digest of the image disk's entry, from a whole export of `fake`.
    async fn export_whole(fake: &Fake) -> (Vec<u8>, String) {
        let (archive, entries) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        let disk = entries.iter().find(|entry| entry.name == "external/0");
        (archive, disk.unwrap().sha256.clone())
    }

    /// A whole export of `fake`, one without its image disk's data, and where the data is in
    /// the whole one.
    pub(crate) async fn export_with_and_without_image_disk(
        fake: &Fake,
        externals: &Externals,
    ) -> (Vec<u8>, Vec<u8>, std::ops::Range<usize>) {
        settle(&externals.image_disk);
        let (whole, digest) = export_whole(fake).await;
        let (short, _) = export_snapshot_with(&fake.host, TAG, Vec::new(), without(&digest))
            .await
            .unwrap();
        let data = image_disk_data(&whole);
        assert_eq!(short.len(), whole.len() - data.len());
        (whole, short, data)
    }

    /// The archive without the image disk's data is the whole one once the data is put back.
    #[tokio::test]
    async fn an_image_disk_that_is_known_is_left_out_and_every_other_byte_is_the_same() {
        let (fake, externals) = fake_snapshot_with_externals();
        settle(&externals.image_disk);
        let (_, digest) = export_whole(&fake).await;

        let (whole, _) = export_whole(&fake).await;
        let (short, entries) = export_snapshot_with(&fake.host, TAG, Vec::new(), without(&digest))
            .await
            .unwrap();
        let data = image_disk_data(&whole);
        assert_eq!(short.len(), whole.len() - data.len());
        let (before, after) = short.split_at(data.start);
        let put_back = [before, &whole[data], after].concat();
        assert!(without_times(put_back) == without_times(whole));
        assert!(entries.iter().any(|entry| entry.sha256 == digest));
        assert!(
            read_archive(&short).is_err(),
            "a reader accepted an archive without the data of its image disk"
        );
    }

    /// Whatever is not as it was makes the export fail before it writes a byte, so the caller can
    /// take a whole one instead.
    #[tokio::test]
    async fn an_image_disk_that_is_not_surely_known_is_never_left_out() {
        async fn refused(fake: &Fake, digest: &str, why: &str) {
            let out = SharedBuf::default();
            let error = export_snapshot_with(&fake.host, TAG, out.clone(), without(digest))
                .await
                .err()
                .unwrap_or_else(|| panic!("left out although: {why}"));
            let message = format!("{error:#}");
            assert!(message.contains(why), "{message}");
            assert!(out.bytes().is_empty(), "it wrote before it failed: {why}");
        }
        let (fake, externals) = fake_snapshot_with_externals();
        let path = &externals.image_disk;
        let nothing = "0".repeat(64);
        settle(path);
        refused(&fake, &nothing, "no export on this host has read it").await;

        let (_, digest) = export_whole(&fake).await;
        refused(&fake, &nothing, "and not 000").await;

        // One byte that no sample covers, with the old modification time set again.
        let disk = File::options().read(true).write(true).open(path).unwrap();
        let before = disk.metadata().unwrap();
        let at = MIB + PAGE + 1;
        let mut byte = [0];
        disk.read_exact_at(&mut byte, at).unwrap();
        disk.write_all_at(&[byte[0] ^ 1], at).unwrap();
        disk.set_modified(before.modified().unwrap()).unwrap();
        let after = disk.metadata().unwrap();
        assert_eq!(
            (after.mtime(), after.mtime_nsec()),
            (before.mtime(), before.mtime_nsec())
        );
        refused(&fake, &digest, "changed a moment ago").await;
        settle(path);
        refused(&fake, &digest, "no export on this host has read it").await;
        disk.write_all_at(&byte, at).unwrap();
        settle(path);
        refused(&fake, &digest, "no export on this host has read it").await;

        // Control: a whole export of the disk as it is now makes it known again.
        let (_, again) = export_whole(&fake).await;
        assert_eq!(again, digest);
        export_snapshot_with(&fake.host, TAG, Vec::new(), without(&digest))
            .await
            .unwrap();

        // The snapshot was taken against another build.
        fake.edit_config(|config| {
            config.metadata.image_disk_identity = Some(format!("sha256:{nothing}"));
        });
        refused(&fake, &digest, "is not the build snapshot").await;
    }

    /// The name was a regular file, or free, when the export began, and is a link by the
    /// time the archive is whole: the rename is refused, the link stays a link and the
    /// archive keeps its temporary name for the caller to remove.
    #[test]
    fn an_output_that_stops_being_a_regular_file_during_the_export_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join(".snapshot.archive.example.tmp");
        std::fs::write(&temp, b"a whole archive").unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"kept").unwrap();
        let output = dir.path().join("snapshot.archive");
        std::os::unix::fs::symlink(&target, &output).unwrap();

        let error = publish_archive(&temp, &output, |_| Ok(())).unwrap_err();

        assert!(
            format!("{error:#}").contains("not a regular file"),
            "{error:#}"
        );
        assert!(std::fs::symlink_metadata(&output)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"kept");
        assert_eq!(std::fs::read(&temp).unwrap(), b"a whole archive");

        // Control: with a regular file under the name, the same call replaces it.
        std::fs::remove_file(&output).unwrap();
        std::fs::write(&output, b"an older archive").unwrap();
        publish_archive(&temp, &output, |_| Ok(())).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"a whole archive");
        assert!(!temp.exists());
    }

    /// The directory's sync fails after the rename: the export fails, and its error says
    /// that the archive is under its name, because the file that had the name is gone.
    #[test]
    fn a_failed_directory_sync_says_the_archive_is_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join(".snapshot.archive.example.tmp");
        std::fs::write(&temp, b"a whole archive").unwrap();
        let output = dir.path().join("snapshot.archive");
        std::fs::write(&output, b"an older archive").unwrap();
        let mut synced = None;

        let error = publish_archive(&temp, &output, |parent| {
            synced = Some(parent.to_path_buf());
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        })
        .unwrap_err();

        assert_eq!(synced.as_deref(), Some(dir.path()));
        let message = format!("{error:#}");
        assert!(
            message.contains(&format!("the archive is in place at {}", output.display()))
                && message.contains("may not survive a crash"),
            "the failure does not say where the archive is: {message}"
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"a whole archive");
        assert!(!temp.exists());
    }

    /// The file `name` of an archive read back.
    fn read_back<'a>(files: &'a [ReadBack], name: &str) -> &'a ReadBack {
        files
            .iter()
            .find(|file| file.name == Path::new(name))
            .unwrap_or_else(|| panic!("the archive has no {name}"))
    }

    /// The image disk and each pmem store entry follow the snapshot's files as
    /// `external/<n>`, with their lengths, hole maps and bytes, and the manifest describes
    /// them with what the config records: the image disk identity, and the digest in the
    /// entry's name. Two devices that map one entry carry it once. Neither is listed as
    /// not shipped.
    #[tokio::test]
    async fn an_export_carries_the_image_disk_and_the_pmem_entries() {
        let (fake, externals) = fake_snapshot_with_externals();
        let entry = PathBuf::from(&externals.pmem.path);
        fake.edit_config(|config| {
            let mut again = externals.pmem.clone();
            again.mount_path = "/models-again".to_string();
            config.metadata.pmem_devices.push(again);
        });
        assert_eq!(
            data_runs(&externals.image_disk),
            [(PAGE, 3 * PAGE), (MIB, 2 * MIB + PAGE)],
            "control: the fake image disk keeps its holes"
        );
        assert_eq!(
            data_runs(&entry),
            [(0, PAGE), (MIB, MIB + 3 * PAGE)],
            "control: the fake pmem entry keeps its holes"
        );

        let (archive, records) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        let (manifest, files) = read_archive(&archive).unwrap();

        assert_eq!(
            manifest.externals,
            [
                ManifestExternal {
                    role: ExternalRole::ImageDisk,
                    path: externals.image_disk.clone(),
                    len: IMAGE_DISK_LEN,
                    sha256: Some(sha256_of(&std::fs::read(&externals.image_disk).unwrap())),
                },
                ManifestExternal {
                    role: ExternalRole::Pmem,
                    path: entry.clone(),
                    len: PMEM_LEN,
                    sha256: Some(entry.file_stem().unwrap().to_str().unwrap().to_string()),
                },
            ]
        );
        assert_eq!(
            manifest.pmem_owner_uid,
            Some(nix::unistd::geteuid().as_raw())
        );
        assert_eq!(manifest.not_shipped, Vec::<String>::new());

        let names: Vec<&str> = files
            .iter()
            .map(|file| file.name.to_str().unwrap())
            .collect();
        assert_eq!(
            names[names.len() - 2..],
            ["external/0", "external/1"],
            "the external files follow the snapshot's: {names:?}"
        );
        assert_reads_back(read_back(&files, "external/0"), &externals.image_disk);
        assert_reads_back(read_back(&files, "external/1"), &entry);
        assert_eq!(
            records[records.len() - 2..]
                .iter()
                .map(|record| (record.name.as_str(), record.len))
                .collect::<Vec<_>>(),
            [("external/0", IMAGE_DISK_LEN), ("external/1", PMEM_LEN)],
            "the records the export returns name the external files"
        );
    }

    /// A snapshot records an image disk's identity for an overlay storage image only. A
    /// Docker archive disk, which has none, is carried all the same, and the manifest
    /// gives no digest for it.
    #[tokio::test]
    async fn an_image_disk_with_no_recorded_identity_is_carried_without_a_digest() {
        let (fake, externals) = fake_snapshot_with_externals();
        // A Docker archive disk, the kind a launch records no identity for.
        let disk = fake.image_cache().join("0123456789abcdef.docker.tar");
        std::fs::rename(&externals.image_disk, &disk).unwrap();
        fake.edit_config(|config| {
            config.metadata.image_disk_path = Some(disk.clone());
            config.metadata.image_disk_identity = None;
        });

        let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        let (manifest, files) = read_archive(&archive).unwrap();

        assert_eq!(manifest.externals[0].role, ExternalRole::ImageDisk);
        assert_eq!(manifest.externals[0].path, disk);
        assert_eq!(manifest.externals[0].sha256, None);
        assert_reads_back(read_back(&files, "external/0"), &disk);
    }

    fn small_disk() -> crate::storage::snapshot::SnapshotExtraDisk {
        serde_json::from_value(serde_json::json!({
            "filename": "disk-dir-0.raw", "mount_path": "/small", "read_only": true, "drive_id": "disk0",
        }))
        .unwrap()
    }

    /// The archive of a disk that is still arriving would hold zeros for what is missing, and its
    /// digests would say that it is right. A table left beside a disk that is whole stays here.
    #[tokio::test]
    async fn a_disk_that_is_still_arriving_is_not_exported() {
        let (fake, externals) = fake_snapshot_with_externals();
        let root = fake.dir().join("disk/disk.raw");
        let small = fake.dir().join("disk/disk-dir-0.raw");
        std::fs::write(&small, "a small disk").unwrap();
        fake.edit_config(|config| config.metadata.extra_disks = vec![small_disk()]);
        for disk in [&root, &small, &externals.image_disk] {
            let table = crate::storage::arrival::table_of(disk);
            let states = |last: u32| [4096, 1, last].map(u32::to_ne_bytes).concat();
            std::fs::write(&table, states(0)).unwrap();
            let out = SharedBuf::default();
            let message = export_failure(&fake, out.clone()).await;
            assert!(message.contains("is still arriving"), "{message}");
            assert!(out.bytes().is_empty());

            std::fs::write(&table, states(1)).unwrap();
            let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
            let (_, files) = read_archive(&archive).unwrap();
            let mut names = files.iter().map(|file| file.name.to_string_lossy());
            assert!(!names.any(|name| name.contains("arriving")));
        }
    }

    /// A clone killed while it was taking an arriving disk (the root disk or an extra one)
    /// leaves the marker it wrote, naming its own disk on this host. Once the disk has
    /// arrived the snapshot exports without it.
    #[tokio::test]
    async fn a_taken_disk_marker_is_not_exported() {
        let (fake, _externals) = fake_snapshot_with_externals();
        std::fs::write(fake.dir().join("disk/disk-dir-0.raw"), "a small disk").unwrap();
        fake.edit_config(|config| config.metadata.extra_disks = vec![small_disk()]);
        for disk in [SNAPSHOT_DISK_FILE, "disk-dir-0.raw"] {
            let marker = crate::storage::disk::taken_marker_of(&fake.dir().join("disk").join(disk));
            std::fs::write(&marker, "/example/vm/disk.raw").unwrap();
        }

        let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        let (_, files) = read_archive(&archive).unwrap();

        let names: Vec<_> = files
            .iter()
            .map(|file| file.name.to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|name| name.ends_with(SNAPSHOT_DISK_FILE)),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|name| name.ends_with(".taken")),
            "{names:?}"
        );
    }

    /// A config whose extra disk has a disk's taken-marker name is refused: the walk of the
    /// directory leaves such a file out, so the archive would lack a disk its config names
    /// (#2725).
    #[tokio::test]
    async fn an_extra_disk_named_as_a_taken_marker_is_not_exported() {
        let (fake, _externals) = fake_snapshot_with_externals();
        std::fs::write(fake.dir().join("disk/disk.raw.taken"), "a small disk").unwrap();
        fake.edit_config(|config| {
            let mut disk = small_disk();
            disk.filename = "disk.raw.taken".to_string();
            config.metadata.extra_disks = vec![disk];
        });
        let out = SharedBuf::default();
        let message = export_failure(&fake, out.clone()).await;
        assert!(message.contains("taken"), "{message}");
        assert!(out.bytes().is_empty());
    }

    /// A clone takes a disk that is still arriving out of the snapshot, table and all.
    #[tokio::test]
    async fn a_snapshot_whose_disk_a_clone_took_is_not_exported() {
        for name in ["disk.raw", "disk-dir-0.raw"] {
            let (fake, _externals) = fake_snapshot_with_externals();
            std::fs::write(fake.dir().join("disk/disk-dir-0.raw"), "a small disk").unwrap();
            fake.edit_config(|config| config.metadata.extra_disks = vec![small_disk()]);
            std::fs::remove_file(fake.dir().join("disk").join(name)).unwrap();
            let out = SharedBuf::default();
            let message = export_failure(&fake, out.clone()).await;
            assert!(message.contains("looking for the disk"), "{message}");
            assert!(message.contains(name), "{message}");
            assert!(out.bytes().is_empty());
        }
    }

    /// A clone that took a disk while it was still arriving left its marker, naming the disk it
    /// took the disk as. The export says so, as a second clone is told, and not only that the
    /// file is missing (#2775).
    #[tokio::test]
    async fn an_export_says_a_clone_took_the_disk() {
        for name in ["disk.raw", "disk-dir-0.raw"] {
            let (fake, _externals) = fake_snapshot_with_externals();
            std::fs::write(fake.dir().join("disk/disk-dir-0.raw"), "a small disk").unwrap();
            fake.edit_config(|config| config.metadata.extra_disks = vec![small_disk()]);
            let disk = fake.dir().join("disk").join(name);
            std::fs::remove_file(&disk).unwrap();
            let marker = crate::storage::disk::taken_marker_of(&disk);
            std::fs::write(&marker, "/example/vm/rootfs.raw").unwrap();
            let out = SharedBuf::default();
            let message = export_failure(&fake, out.clone()).await;
            assert!(
                message.contains(&format!(
                    "the disk {} of this snapshot is gone: an earlier clone took it (as \
                     /example/vm/rootfs.raw) while it was still arriving, or `snapshot import \
                     --throwaway` did, so the snapshot has no disk, and cannot export the \
                     snapshot",
                    disk.display()
                )),
                "{message}"
            );
            assert!(out.bytes().is_empty());
        }
    }

    /// The disk at the recorded path is another build than the snapshot recorded: the
    /// export fails once the disk is streamed, and what it wrote is no archive.
    #[tokio::test]
    async fn an_image_disk_that_is_not_the_recorded_build_fails_the_export() {
        // Hashed ahead of the archive, and as it is sent.
        for processors in [8, 1] {
            refuses_another_build(processors).await;
        }
    }

    async fn refuses_another_build(processors: usize) {
        let (mut fake, externals) = fake_snapshot_with_externals();
        fake.host.processors = processors;
        let recorded = std::fs::read(&externals.image_disk).unwrap();
        // The same length and the same data runs, with other bytes in them.
        let mut rebuilt = recorded.clone();
        rebuilt[MIB as usize + 5] ^= 0x01;
        std::fs::write(&externals.image_disk, &rebuilt).unwrap();
        let out = SharedBuf::default();

        let message = export_failure(&fake, out.clone()).await;

        assert!(
            message.contains("is not the build snapshot 'example-tag' was taken against")
                && message.contains(&sha256_of(&rebuilt))
                && message.contains(&sha256_of(&recorded)),
            "the failure does not name the two digests: {message}"
        );
        assert!(
            !out.bytes().is_empty(),
            "control: the export had written part of the archive when it failed"
        );
        assert!(
            read_archive(&out.bytes()).is_err(),
            "a reader accepted what the failed export wrote"
        );

        // Control: with the recorded build back, the same snapshot exports.
        std::fs::write(&externals.image_disk, &recorded).unwrap();
        let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        read_archive(&archive).unwrap();
    }

    /// The bytes whose SHA-256 is checked are read apart from those that are sent, so a disk that
    /// changed between the two reads has to fail too, also with the recorded bytes in one of them.
    #[tokio::test]
    async fn an_image_disk_that_changed_between_its_two_reads_is_refused() {
        let (fake, externals) = fake_snapshot_with_externals();
        let (config, generation) = SnapshotManager::new(fake.host.snapshots_dir.clone())
            .load_snapshot_with_generation(TAG)
            .await
            .unwrap();
        let files = open_externals(TAG, &fake.host.image_cache_dir, &config).unwrap();
        let data_dir = &fake.host.data_dir;
        let manifest = build_manifest(data_dir, TAG, &config, &generation, None, &files).unwrap();
        let (disk, go_on) = (&files[0], AtomicBool::new(false));
        let runs = || FileRuns::of(&disk.file).unwrap();
        let read = || read_image_disk(&disk.file, runs(), &manifest, &go_on).unwrap();
        let recorded = read();
        ensure_same_bytes(TAG, disk, &recorded.record, &read().record).unwrap();

        let mut other = std::fs::read(&externals.image_disk).unwrap();
        other[MIB as usize + 5] ^= 0x01;
        std::fs::write(&externals.image_disk, &other).unwrap();
        let sent = read().record;

        let refused = ensure_same_bytes(TAG, disk, &sent, &recorded.record).unwrap_err();
        let refused = refused.to_string();
        assert!(
            refused.contains("changed while snapshot 'example-tag'"),
            "{refused}"
        );
    }

    /// An identity that is not a SHA-256 (inode, size and modification time, as snapshots
    /// once recorded) cannot be held against the disk's bytes: refused before anything is
    /// written.
    #[tokio::test]
    async fn an_image_disk_identity_that_is_not_a_digest_is_refused() {
        let (fake, _externals) = fake_snapshot_with_externals();
        let upper = format!("sha256:{}", "0123456789ABCDEF".repeat(4));
        for identity in [
            "1841:73678848:1765574672.000000000",
            "sha256:abc",
            upper.as_str(),
        ] {
            fake.edit_config(|config| {
                config.metadata.image_disk_identity = Some(identity.to_string());
            });
            let out = SharedBuf::default();

            let message = export_failure(&fake, out.clone()).await;

            assert!(
                message.contains("which is not the SHA-256 of its bytes"),
                "{identity}: {message}"
            );
            assert!(
                out.bytes().is_empty(),
                "{identity}: the export wrote {} bytes before it refused",
                out.bytes().len()
            );
        }
    }

    /// An import takes an image disk only at a path its host's image cache gives the disk
    /// of an image, and a storage image only with the identity its snapshot recorded. An
    /// export holds the snapshot against the same rules on its own host before it writes
    /// anything, so it does not write an archive whose import fails on them.
    #[tokio::test]
    async fn an_image_disk_an_import_refuses_is_refused_before_anything_is_written() {
        let (fake, externals) = fake_snapshot_with_externals();
        async fn refused(fake: &Fake, edit: impl FnOnce(&mut SnapshotConfig)) -> String {
            fake.edit_config(edit);
            let out = SharedBuf::default();
            let message = export_failure(fake, out.clone()).await;
            assert!(
                message.contains("is not exported: an import refuses its image disk"),
                "{message}"
            );
            assert!(
                out.bytes().is_empty(),
                "the export wrote {} bytes before it refused: {message}",
                out.bytes().len()
            );
            message
        }

        // A storage image the snapshot recorded no identity for.
        let message = refused(&fake, |config| {
            config.metadata.image_disk_identity = None;
        })
        .await;
        assert!(message.contains("records no identity for it"), "{message}");

        // The recorded build, outside the image cache.
        let outside = fake.root.path().join("0123456789abcdef.storage-v2.img");
        std::fs::copy(&externals.image_disk, &outside).unwrap();
        let identity = format!("sha256:{}", sha256_hex(&outside).unwrap());
        let message = refused(&fake, |config| {
            config.metadata.image_disk_path = Some(outside.clone());
            config.metadata.image_disk_identity = Some(identity);
        })
        .await;
        assert!(
            message.contains("is not a file of this host's image cache"),
            "{message}"
        );

        // The recorded build in the image cache, under a name no launch gives a disk.
        let misnamed = fake.image_cache().join("layers.img");
        std::fs::copy(&externals.image_disk, &misnamed).unwrap();
        let message = refused(&fake, |config| {
            config.metadata.image_disk_path = Some(misnamed.clone());
        })
        .await;
        assert!(
            message.contains("is not a name this host's image cache gives an image disk"),
            "{message}"
        );

        // Control: the snapshot as it was made exports.
        fake.edit_config(|config| config.metadata.image_disk_path = Some(externals.image_disk));
        let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();
        read_archive(&archive).unwrap();
    }

    /// `mincore` reports every page of a file as cached to a caller that neither owns the
    /// file nor could open it for writing. Such a file has no answer, so the export leaves
    /// its page cache alone. `/etc/passwd` is root's and nobody else's to write: a user
    /// gets no answer for it, and root, whom the kernel answers, gets the true one.
    #[test]
    fn the_page_cache_of_a_file_the_caller_neither_owns_nor_can_write_has_no_answer() {
        let path = Path::new("/etc/passwd");
        let file = File::open(path).unwrap();
        let stat = file.metadata().unwrap();
        // In the page cache from here on.
        std::fs::read(path).unwrap();
        let callers = stat.uid() == nix::unistd::geteuid().as_raw()
            || std::fs::OpenOptions::new().write(true).open(path).is_ok();

        let answer = any_page_cached(&file, stat.len());

        assert_eq!(
            answer,
            callers.then_some(true),
            "{} (uid {}, mode {:o}) as uid {}",
            path.display(),
            stat.uid(),
            stat.mode(),
            nix::unistd::geteuid()
        );
    }

    /// A pmem entry is recorded by inode, length and modification time, and the export
    /// checks the entries as a restore does before it opens one and after it has streamed
    /// the last. An entry that is gone is refused before anything is written. One replaced
    /// while the archive is written fails the export, and what it wrote is no archive.
    #[tokio::test]
    async fn a_pmem_entry_that_is_gone_or_replaced_fails_the_export() {
        let (fake, externals) = fake_snapshot_with_externals();
        let entry = PathBuf::from(&externals.pmem.path);
        let aside = fake.root.path().join("entry-aside");

        std::fs::rename(&entry, &aside).unwrap();
        let out = SharedBuf::default();
        let message = export_failure(&fake, out.clone()).await;
        assert!(
            message.contains("snapshot pmem image changed") && message.contains("is missing"),
            "an entry that is gone: {message}"
        );
        assert!(
            out.bytes().is_empty(),
            "the export wrote {} bytes before it refused",
            out.bytes().len()
        );
        std::fs::rename(&aside, &entry).unwrap();

        // The same bytes under the same name, in a new file: what a store that was copied
        // from another host holds.
        let out = SharedBuf::default();
        let mut replaced = false;
        let hooked = Hooked {
            out: out.clone(),
            before: {
                let (entry, aside) = (entry.clone(), aside.clone());
                move |_: &[u8]| {
                    if !replaced {
                        replaced = true;
                        std::fs::copy(&entry, &aside).unwrap();
                        std::fs::rename(&aside, &entry).unwrap();
                    }
                }
            },
        };
        let message = export_failure(&fake, hooked).await;
        assert!(
            message.contains("after they were exported")
                && message.contains("was replaced since the snapshot was taken"),
            "an entry replaced during the export: {message}"
        );
        assert!(
            read_archive(&out.bytes()).is_err(),
            "a reader accepted what the failed export wrote"
        );
    }

    /// An external file's page cache is left as the export found it. The running VMs of an
    /// image read its disk and its pmem entry, so a file with cached pages keeps them, and a
    /// file with none is dropped again once its entry is written.
    #[tokio::test]
    async fn an_external_files_page_cache_is_left_as_the_export_found_it() {
        let (fake, externals) = fake_snapshot_with_externals();
        let entry = PathBuf::from(&externals.pmem.path);
        let (disk, pmem) = (
            File::open(&externals.image_disk).unwrap(),
            File::open(&entry).unwrap(),
        );
        // The image disk is cached. The pmem entry is not: written out and dropped.
        std::fs::read(&externals.image_disk).unwrap();
        pmem.sync_all().unwrap();
        posix_fadvise(&pmem, 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED).unwrap();
        assert_eq!(
            (
                any_page_cached(&disk, IMAGE_DISK_LEN),
                any_page_cached(&pmem, PMEM_LEN)
            ),
            (Some(true), Some(false)),
            "control: the image disk is cached and the pmem entry is not"
        );
        // SAFETY: the files are private to this test and are not written again. The mappings
        // are for mincore only: no page is touched through them, so none is mapped.
        let disk = unsafe { MmapOptions::new().len(IMAGE_DISK_LEN as usize).map(&disk) }.unwrap();
        let cached_before = resident_pages(&disk, 0, IMAGE_DISK_LEN);
        drop(pmem);

        let (archive, _) = export_snapshot(&fake.host, TAG, Vec::new()).await.unwrap();

        let (_, files) = read_archive(&archive).unwrap();
        assert_eq!(
            files
                .iter()
                .filter(|file| file.name.starts_with("external"))
                .count(),
            2,
            "control: the export read both files"
        );
        assert_eq!(
            resident_pages(&disk, 0, IMAGE_DISK_LEN),
            cached_before,
            "the export dropped an image disk that was cached before it read it"
        );
        let pmem = File::open(&entry).unwrap();
        assert_eq!(
            any_page_cached(&pmem, PMEM_LEN),
            Some(false),
            "the export left a pmem entry cached that was not cached before it read it"
        );
    }

    /// A VM of the image that started during the export has the disk open and may have read some of
    /// it, so a disk that was not cached before stays in the page cache too.
    #[tokio::test]
    async fn an_image_disk_that_a_vm_has_open_stays_in_the_page_cache() {
        let (fake, externals) = fake_snapshot_with_externals();
        settle(&externals.image_disk);
        for with_a_vm in [true, false] {
            let disk = File::open(&externals.image_disk).unwrap();
            disk.sync_all().unwrap();
            posix_fadvise(&disk, 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED).unwrap();
            let cached = any_page_cached(&disk, IMAGE_DISK_LEN);
            assert_eq!(cached, Some(false), "control: it is not cached");
            let vm = with_a_vm.then_some(disk);

            let (_, digest) = export_whole(&fake).await;

            drop(vm);
            let disk = File::open(&externals.image_disk).unwrap();
            let cached = any_page_cached(&disk, IMAGE_DISK_LEN);
            assert_eq!(cached, Some(with_a_vm));

            // Nor do the samples stay that an export without the disk reads of it.
            posix_fadvise(&disk, 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED).unwrap();
            drop(disk);
            export_snapshot_with(&fake.host, TAG, Vec::new(), without(&digest))
                .await
                .unwrap();
            let disk = File::open(&externals.image_disk).unwrap();
            assert_eq!(any_page_cached(&disk, IMAGE_DISK_LEN), Some(false));
        }
    }

    /// One sentence, with the path, for each thing a restore reads that the archive does
    /// not carry.
    #[test]
    fn the_manifest_names_what_a_restore_reads_outside_the_archive() {
        let mut config = fake_config(
            Path::new("/example/snapshots/example-tag"),
            Path::new("/example/firecracker"),
        );
        assert_eq!(not_shipped(&config), Vec::<String>::new());

        let metadata = &mut config.metadata;
        metadata.image_disk_path = Some(PathBuf::from("/example/image-cache/layers.img"));
        metadata.pmem_devices = vec![crate::state::types::PmemDevice {
            path: "/example/data/pmem/0123.img".to_string(),
            source: "/example/models/model.img".to_string(),
            mount_path: "/models".to_string(),
            identity: "1:2:3".to_string(),
        }];
        metadata.volumes = vec![crate::storage::SnapshotVolumeConfig {
            host_path: PathBuf::from("/example/host/data"),
            guest_path: "/data".to_string(),
            read_only: false,
            vsock_port: 5000,
            portable: false,
        }];
        metadata.nfs_shares = vec![crate::state::types::NfsShare {
            host_path: "/example/host/share".to_string(),
            mount_path: "/share".to_string(),
            read_only: true,
        }];
        metadata.firmware = Some(PathBuf::from("/example/firmware/OVMF.fd"));

        // The image disk and the pmem image are carried, so they are not listed.
        assert_eq!(
            not_shipped(&config),
            [
                "The directory /example/host/data is mapped into the guest at /data.",
                "The directory /example/host/share is exported over NFS and mounted in the \
                 guest at /share.",
                "The UEFI firmware /example/firmware/OVMF.fd is booted again when the guest \
                 restarts.",
            ]
        );
    }

    /// The manifest's pmem owner is the uid that owns the snapshot's pmem entries, and an
    /// entry that is gone fails the export instead of leaving the owner unsaid.
    #[test]
    fn the_pmem_owner_is_the_owner_of_the_snapshots_entries() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("entry.img");
        std::fs::write(&entry, b"image").unwrap();
        let device = |path: &Path| crate::state::types::PmemDevice {
            path: path.to_string_lossy().into_owned(),
            source: "/example/models/model.img".to_string(),
            mount_path: "/models".to_string(),
            identity: "1:2:3".to_string(),
        };
        let mut config = fake_config(
            Path::new("/example/snapshots/example-tag"),
            Path::new("/example/firecracker"),
        );
        assert_eq!(pmem_owner_uid(&config).unwrap(), None);

        config.metadata.pmem_devices = vec![device(&entry)];
        assert_eq!(
            pmem_owner_uid(&config).unwrap(),
            Some(nix::unistd::geteuid().as_raw())
        );

        config.metadata.pmem_devices = vec![device(&dir.path().join("gone.img"))];
        let error = pmem_owner_uid(&config).unwrap_err();
        assert!(format!("{error:#}").contains("gone.img"), "{error:#}");
    }
}
