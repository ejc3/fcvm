//! `snapshot pack`, and what `--from` does for `snapshot run` and `snapshot hold`.

use std::path::Path;

use anyhow::{ensure, Context, Result};
use tracing::{info, warn};

use crate::cli::{SnapshotImportArgs, SnapshotPackArgs, SnapshotsArgs};
use crate::paths;
use crate::remote::{pack, Fetch, Pack};

pub(crate) async fn cmd_pack(args: SnapshotPackArgs) -> Result<()> {
    let snapshot_dir = paths::snapshot_dir().join(&args.tag);
    // On the store: the archive is as large as the snapshot.
    let work = tempfile::Builder::new()
        .prefix("pack-")
        .tempdir_in(paths::data_dir())?;
    let archive = work.path().join("archive");
    super::snapshot_export::cmd_snapshot_export(crate::cli::SnapshotExportArgs {
        tag: args.tag.clone(),
        output: Some(archive.clone()),
        without_image_disk: None,
    })
    .await?;
    let dir = work.path().join("unpacked");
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
    // It is for a serve, and the order of the packed memory says the same.
    let sidecar = dir.join("memory.bin.working-set");
    if sidecar.exists() {
        std::fs::remove_file(&sidecar)?;
    }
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
        })
    })
    .await??;
    println!("{}", serde_json::to_string(&packed)?);
    Ok(())
}

/// Begin to fetch the snapshot that `from` has the URLs of, and install it.
pub(crate) async fn fetch(from: &Path, connections: usize) -> Result<Fetch> {
    let from = from.to_path_buf();
    let fetch = tokio::task::spawn_blocking(move || Fetch::begin(&from, connections)).await??;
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
    })
    .await?;
    fetch.report();
    Ok(fetch)
}

/// Remove what [`fetch`] installed: without its memory nothing else can run it.
pub(crate) async fn remove(fetch: Fetch) -> Result<()> {
    let name = fetch.tag.clone();
    tokio::task::spawn_blocking(move || drop(fetch)).await?;
    info!(snapshot = %name, "removing the fetched snapshot");
    super::snapshots::cmd_snapshots(SnapshotsArgs {
        cmd: crate::cli::SnapshotsCommands::Delete(crate::cli::SnapshotsDeleteArgs {
            name,
            force: true,
        }),
    })
    .await
}
