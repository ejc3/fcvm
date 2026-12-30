//! `snapshot pack`, and what `--from` does for `snapshot run` and `snapshot hold`.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context, Result};
use tracing::warn;
use uuid::Uuid;

use crate::cli::{SnapshotImportArgs, SnapshotPackArgs};
use crate::paths;
use crate::reclaim::{Owner, Resource};
use crate::remote::{pack, Fetch, Pack};
use crate::storage::memory_runs;
use crate::storage::snapshot::{SnapshotKind, SNAPSHOT_MEMORY_FILE};

/// A directory on the store for a command that is as large as a snapshot. A launch after a
/// killed command removes it.
struct Work {
    owner: Owner,
    path: PathBuf,
}

impl Work {
    fn new(what: &str) -> Result<Self> {
        let id = format!("{what}-{}", Uuid::new_v4().simple());
        let path = paths::data_dir().join(&id);
        let owner = Owner::begin(&id)?;
        owner.record(Resource::Temp { path: path.clone() })?;
        std::fs::create_dir(&path).with_context(|| format!("making {}", path.display()))?;
        Ok(Self { owner, path })
    }

    /// Remove what is recorded, and give `result` on.
    async fn end<T>(self, result: Result<T>) -> Result<T> {
        let removed = self.owner.complete().await;
        let value = result?;
        removed.context("removing what the command made")?;
        Ok(value)
    }
}

pub(crate) async fn cmd_pack(args: SnapshotPackArgs) -> Result<()> {
    let work = Work::new("pack")?;
    let packed = pack_in(&work.path, args).await;
    work.end(packed).await
}

async fn pack_in(work: &Path, args: SnapshotPackArgs) -> Result<()> {
    let snapshot_dir = paths::snapshot_dir().join(&args.tag);
    // The archive, the write set and the working set are of one generation.
    let _generation = super::common::acquire_snapshot_dir_lock(&snapshot_dir, false).await?;
    let snapshots = crate::storage::SnapshotManager::new(paths::snapshot_dir());
    let (config, _) = snapshots.load_snapshot_with_generation(&args.tag).await?;
    ensure!(
        config.metadata.pmem_devices.is_empty(),
        "{} has --pmem images, which cannot arrive while the VM runs",
        args.tag
    );
    let recorded = crate::storage::write_set::Target::at_restore(
        &snapshot_dir,
        &config.memory_path,
        &snapshot_dir.join("config.json"),
    )?;
    let written = crate::storage::write_set::parent_set(&recorded)?;
    let archive = work.join("archive");
    super::snapshot_export::cmd_snapshot_export(crate::cli::SnapshotExportArgs {
        tag: args.tag.clone(),
        output: Some(archive.clone()),
        without_image_disk: None,
    })
    .await?;
    let dir = work.join("unpacked");
    std::fs::create_dir(&dir)?;
    let unpacked = tokio::process::Command::new("tar")
        .arg("-xSf")
        .arg(&archive)
        .arg("-C")
        .arg(&dir)
        .status()
        .await
        .context("running tar")?;
    ensure!(unpacked.success(), "tar cannot unpack the archive");
    std::fs::remove_file(&archive)?;
    let (recorded, _) = super::snapshot::open_snapshot_working_set(&snapshot_dir)?;
    let first: Vec<_> = recorded
        .to_prefetch_ordered()
        .iter()
        .flat_map(|tier| tier.runs().map(|run| (run.offset, run.len)))
        .collect();
    if first.is_empty() {
        warn!(
            snapshot = %args.tag,
            "no VM's use of the memory is recorded (snapshot serve), so nothing of it goes first"
        );
    }
    let packed = tokio::task::spawn_blocking(move || {
        pack(Pack {
            dir: &dir,
            tag: &args.tag,
            first,
            disk_reads: args.disk_reads.as_deref(),
            out: &args.out,
            front_chunk: u64::from(args.front_chunk) << 10,
            chunk: u64::from(args.chunk) << 10,
            written,
        })
    })
    .await??;
    println!("{}", serde_json::to_string(&packed)?);
    Ok(())
}

/// A snapshot that is installed while it still arrives, for one command.
pub(crate) struct Fetched {
    work: Work,
    fetch: Fetch,
}

impl Fetched {
    pub(crate) fn tag(&self) -> String {
        self.fetch.tag.clone()
    }

    pub(crate) fn socket(&self) -> PathBuf {
        self.fetch.socket.clone()
    }

    /// The snapshot's write set, if its maker had recorded one.
    pub(crate) fn written(&self) -> Option<String> {
        self.fetch.written.clone()
    }

    /// The command ended with `result`. Remove the snapshot, which nothing else can run without
    /// its memory. A command that ended because the snapshot did not arrive fails with why.
    pub(crate) async fn end(self, result: Result<()>) -> Result<()> {
        let result = result.and_then(|()| match self.fetch.failure() {
            Some(reason) => bail!("{reason}"),
            None => Ok(()),
        });
        let fetch = self.fetch;
        tokio::task::spawn_blocking(move || drop(fetch)).await?;
        self.work.end(result).await
    }
}

/// What of the config of the snapshot that has a tag says which state it is in.
#[derive(serde::Deserialize)]
struct Taken {
    generation_id: Uuid,
    kind: SnapshotKind,
    overlay_of: Option<serde_json::Value>,
}

/// What `--from` says when the snapshot's tag is taken. An import of an archive can be told to
/// delete it. Here the snapshot may be another command's, whose VMs run on it.
pub fn explain_taken(error: anyhow::Error) -> anyhow::Error {
    let Some(super::snapshot_import::TagTaken { tag, dir }) = error.downcast_ref() else {
        return error;
    };
    let config: Option<Taken> = std::fs::read(dir.join("config.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let disk_only = config
        .as_ref()
        .is_some_and(|config| config.kind == SnapshotKind::DiskOnly);
    let marked = |starts_vm| {
        let generation = config.as_ref().map(|config| config.generation_id);
        generation.is_some_and(|generation| fetch_mark(dir, generation, starts_vm).exists())
    };
    let overlay = config
        .as_ref()
        .is_some_and(|config| config.overlay_of.is_some());
    if overlay {
        anyhow!(
            "snapshot '{tag}' is on this host already, as an overlay on another snapshot, so start \
             VMs of it with `fcvm snapshot run --snapshot {tag} --memory-base PATH` with the PATH \
             that `fcvm snapshot hold` of that snapshot printed"
        )
    } else if disk_only || memory_runs::beside(&dir.join(SNAPSHOT_MEMORY_FILE)).is_none() {
        // Only an import whose memory stays away leaves the list of it. A snapshot with no
        // memory.bin and no list keeps its memory elsewhere, as Cloud Hypervisor's does.
        anyhow!(
            "snapshot '{tag}' is on this host already, so start VMs of it with \
             `fcvm snapshot run --snapshot {tag}` instead of --from"
        )
    } else if marked(false) {
        anyhow!(
            "snapshot '{tag}' is here without its memory because `snapshot hold` has it, so start \
             VMs of it with `fcvm snapshot run --snapshot {tag} --memory-base PATH` with the PATH \
             that hold printed"
        )
    } else if marked(true) {
        anyhow!(
            "snapshot '{tag}' is here without its memory because another command runs it, so wait \
             for that command to end; for several VMs then run `fcvm snapshot hold --from FILE` \
             once and `fcvm snapshot run --snapshot {tag} --memory-base PATH` with the PATH it \
             prints for each"
        )
    } else {
        anyhow!(
            "snapshot '{tag}' is here without its memory, which `fcvm snapshot import \
             --memory-arrives` leaves it, so start VMs of it with \
             `fcvm snapshot run --snapshot {tag} --memory-from SOCK` and send its memory on \
             SOCK, or delete it with `fcvm snapshots delete {tag}` and run this again"
        )
    }
}

/// The file beside the snapshot directory `dir` that says a `--from` command installs
/// `generation`: a `snapshot hold`, or with `starts_vm` a command that runs a VM of it. It is
/// written before the install, so no other command sees that generation without it, it matches
/// no generation that another command installs, and it goes when its command does.
pub(crate) fn fetch_mark(dir: &Path, generation: Uuid, starts_vm: bool) -> PathBuf {
    let what = if starts_vm { "run" } else { "hold" };
    dir.with_file_name(format!("{generation}.{what}"))
}

/// Begin to fetch the snapshot that `from` has the URLs of, and install it. With `starts_vm` what a
/// starting VM uses comes before the rest.
pub(crate) async fn fetch(from: &Path, connections: usize, starts_vm: bool) -> Result<Fetched> {
    // What a killed command left has this snapshot's name.
    crate::reclaim::reclaim_abandoned().await;
    let work = Work::new("fetch")?;
    match fetch_in(&work, from, connections, starts_vm).await {
        Ok(fetch) => Ok(Fetched { work, fetch }),
        Err(error) => work.end(Err(error)).await,
    }
}

async fn fetch_in(work: &Work, from: &Path, connections: usize, starts_vm: bool) -> Result<Fetch> {
    let (from, dir) = (from.to_path_buf(), work.path.clone());
    let begin = move || Fetch::begin(&from, connections, starts_vm, &dir);
    let fetch = tokio::task::spawn_blocking(begin).await??;
    let generation = Uuid::new_v4();
    let installed = paths::snapshot_dir().join(&fetch.tag);
    // A hold is the fetch that starts no VM of its own.
    let mark = fetch_mark(&installed, generation, starts_vm);
    work.owner.record(Resource::Temp { path: mark.clone() })?;
    crate::paths::ensure_dir(paths::snapshot_dir())?;
    std::fs::write(&mark, "").with_context(|| format!("writing {}", mark.display()))?;
    work.owner.record(Resource::FetchedSnapshot {
        path: installed,
        generation,
    })?;
    super::snapshot_import::cmd_snapshot_import(SnapshotImportArgs {
        input: None,
        input_socket: None,
        input_dir: Some(fetch.archive()),
        memory_arrives: true,
        overlay: None,
        on: None,
        tag: None,
        link: false,
        throwaway: false,
        generation: Some(generation),
    })
    .await
    .map_err(explain_taken)?;
    fetch.report();
    Ok(fetch)
}

#[cfg(test)]
mod tests {
    /// What a pack reads beside the archive, the write set and the working set, is of the
    /// generation that it exports.
    #[test]
    fn a_pack_holds_the_snapshot_from_its_first_read() {
        let source = include_str!("snapshot_remote.rs");
        let body = &source[source.find("async fn pack_in(").unwrap()..];
        let body = &body[..body.find("\n}").unwrap()];
        let at = |what: &str| body.find(what).unwrap_or_else(|| panic!("no {what}"));
        let locked = at("let _generation = super::common::acquire_snapshot_dir_lock(");
        assert!(locked < at("load_snapshot_with_generation"));
        assert!(!body.contains("drop(_generation)"));
    }
}
