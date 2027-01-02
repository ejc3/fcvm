use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use tracing::{debug, error, info, warn};

use super::podman::{
    check_podman_snapshot, create_snapshot_interruptible, startup_snapshot_key, BalloonRequirement,
    CreateSnapshotParams, SnapshotOutcome, SnapshotVmm,
};
use crate::cli::args::RunArgs;
use crate::cli::{
    SnapshotArgs, SnapshotCommands, SnapshotCreateArgs, SnapshotRunArgs, SnapshotServeArgs,
};
use crate::firecracker::FcNetworkMode;
use crate::network::tcp_proxy::PortListeners;
use crate::network::{BridgedNetwork, NetworkManager, PastaNetwork, RoutedNetwork};
use crate::paths;
use crate::state::{
    generate_vm_id, truncate_id, validate_vm_name, StateManager, VmState, VmStatus,
};
use crate::storage::memory_runs::MemoryRuns;
use crate::storage::overlay::{Overlay, MEMORY_NAME};
use crate::storage::{validate_snapshot_name, SnapshotGeneration, SnapshotManager};
use crate::uffd::failure::{firecracker_signal, VmmExited};
use crate::uffd::{
    record_window_from_env, FaultAround, Prefetch, ReplayLimit, ReplayThreads, ServeShape,
    UffdBacking, UffdServer, WorkingSetKey, DEFAULT_PREFETCH_RECORD_WINDOW,
};
use crate::volume::{SpawnedVolumes, VolumeConfig};

use super::common::{
    FirecrackerChoice, MemoryBackend, RestoreParams, RuntimeConfig, SnapshotRestoreConfig,
    VSOCK_OUTPUT_PORT, VSOCK_RESTORE_COMPLETE_PORT, VSOCK_STATUS_PORT, VSOCK_TTY_PORT,
};
use super::podman::{
    run_output_listener, run_status_listener, spawn_restore_completion_listener,
    RestoreCompletionReceiver,
};

const SNAPSHOT_LINEAGE_RETRY_LIMIT: usize = 64;
// Restore work can legitimately take minutes on a CPU-starved guest, but a live
// VMM that never acknowledges its generation must not hold an unpublished clone
// forever. Liveness and cancellation are checked independently during this bound.
const RESTORE_COMPLETION_ACK_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long a restore waits for its ACK before it logs the VMM's threads, and how often
/// after that. A healthy restore of a small guest acknowledges within a second.
const ACK_WAIT_SAMPLE_AFTER: Duration = Duration::from_secs(10);
const ACK_WAIT_SAMPLE_EVERY: Duration = Duration::from_secs(10);

fn record_snapshot_lineage_retry(retries: &mut usize) -> Result<()> {
    *retries += 1;
    anyhow::ensure!(
        *retries < SNAPSHOT_LINEAGE_RETRY_LIMIT,
        "snapshot lineage did not stabilize after {} lock acquisitions; retry after concurrent snapshot creators finish",
        SNAPSHOT_LINEAGE_RETRY_LIMIT
    );
    Ok(())
}

/// Resources acquired before a restored VMM is handed to the normal lifecycle.
///
/// Snapshot setup is deliberately transactional.  Every fallible setup step
/// writes its ownership here, and every error is routed through
/// [`CloneSetupResources::cleanup_failed`].  That prevents a new `?` in the
/// setup sequence from silently detaching a listener, proxy, UFFD server, or
/// partially-created network while deleting the state/data that identifies it.
struct CloneSetupResources {
    vm_id: String,
    /// The clone's runtime directory (sockets).
    data_dir: PathBuf,
    /// The clone's disk directory (disks, log).
    disk_dir: PathBuf,
    volume_servers: Option<SpawnedVolumes>,
    tty_cancel: tokio_util::sync::CancellationToken,
    tty_handle: Option<std::thread::JoinHandle<Result<i32>>>,
    output_handle: Option<tokio::task::JoinHandle<()>>,
    egress_proxy_handle: Option<tokio::task::JoinHandle<Option<String>>>,
    network: Option<Box<dyn NetworkManager>>,
    implicit_uffd_cancel: tokio_util::sync::CancellationToken,
    implicit_uffd_handle: Option<tokio::task::JoinHandle<Result<()>>>,
    status_handle: Option<tokio::task::JoinHandle<()>>,
    bootplan_handle: Option<tokio::task::JoinHandle<()>>,
    restore_completion_handle: Option<tokio::task::JoinHandle<()>>,
    restore_completion_rx: Option<RestoreCompletionReceiver>,
}

impl CloneSetupResources {
    fn new(vm_id: String, data_dir: PathBuf, disk_dir: PathBuf) -> Self {
        Self {
            vm_id,
            data_dir,
            disk_dir,
            volume_servers: None,
            tty_cancel: tokio_util::sync::CancellationToken::new(),
            tty_handle: None,
            output_handle: None,
            egress_proxy_handle: None,
            network: None,
            implicit_uffd_cancel: tokio_util::sync::CancellationToken::new(),
            implicit_uffd_handle: None,
            status_handle: None,
            bootplan_handle: None,
            restore_completion_handle: None,
            restore_completion_rx: None,
        }
    }

    fn network_mut(&mut self) -> &mut dyn NetworkManager {
        self.network
            .as_deref_mut()
            .expect("network is stored before use")
    }

    /// Stop and join every in-process owner before removing host/network/disk
    /// state.  Returning from this method is the barrier that makes it safe for
    /// the caller to propagate the setup error.
    async fn cleanup_failed(
        &mut self,
        state_manager: &StateManager,
    ) -> std::result::Result<(), CleanupFailure> {
        let mut errors = Vec::new();
        let mut server = None;
        self.tty_cancel.cancel();
        self.implicit_uffd_cancel.cancel();

        if let Some(network) = self.network.as_mut() {
            network.start_kill_processes();
        }
        if let Some(handle) = self.status_handle.as_ref() {
            handle.abort();
        }
        if let Some(handle) = self.bootplan_handle.as_ref() {
            handle.abort();
        }
        if let Some(handle) = self.restore_completion_handle.as_ref() {
            handle.abort();
        }
        if let Some(handle) = self.output_handle.as_ref() {
            handle.abort();
        }
        if let Some(handle) = self.egress_proxy_handle.as_ref() {
            handle.abort();
        }
        if let Some(volumes) = self.volume_servers.as_ref() {
            for handle in &volumes.handles {
                handle.abort();
            }
        }

        // Join aborted async tasks so none can recreate a socket after the
        // runtime directory is removed.  The implicit UFFD task is cancelled,
        // not aborted: its own shutdown removes the listening socket and drains
        // any admitted handler after the restore helper has killed its VMM.
        if let Some(handle) = self.status_handle.take() {
            let _ = handle.await;
        }
        if let Some(handle) = self.bootplan_handle.take() {
            let _ = handle.await;
        }
        if let Some(handle) = self.restore_completion_handle.take() {
            let _ = handle.await;
        }
        self.restore_completion_rx.take();
        if let Some(handle) = self.output_handle.take() {
            let _ = handle.await;
        }
        if let Some(handle) = self.egress_proxy_handle.take() {
            let _ = handle.await;
        }
        if let Some(volumes) = self.volume_servers.as_mut() {
            for handle in volumes.handles.drain(..) {
                let _ = handle.await;
            }
        }
        if let Some(handle) = self.implicit_uffd_handle.take() {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => server = Some(format!("{error:#}")),
                Err(error) => errors.push(format!(
                    "joining implicit UFFD server during failed clone setup: {error:#}"
                )),
            }
        }

        if let Some(handle) = self.tty_handle.take() {
            match tokio::task::spawn_blocking(move || handle.join()).await {
                Ok(Ok(Ok(_))) => {}
                Ok(Ok(Err(error))) => errors.push(format!(
                    "TTY listener failed during clone setup cleanup: {error:#}"
                )),
                Ok(Err(_)) => {
                    errors.push("TTY listener panicked during clone setup cleanup".to_string())
                }
                Err(error) => errors.push(format!("joining TTY listener cleanup task: {error:#}")),
            }
        }

        if let Some(network) = self.network.as_mut() {
            if let Err(error) = network.cleanup().await {
                errors.push(format!(
                    "cleaning network after failed clone setup: {error:#}"
                ));
            }
        }

        // NFS cleanup is idempotent and must run even if setup failed halfway
        // through exportfs. Data is removed only after all socket owners are
        // joined; state is the final deletion, so a disk-removal failure keeps
        // its identifying pointer instead of creating an unattributed orphan.
        if let Err(error) = crate::commands::podman::cleanup_nfs_exports(&self.vm_id).await {
            errors.push(format!(
                "removing NFS exports after failed clone setup: {error:#}"
            ));
        }
        let mut data_removed = true;
        if let Err(error) =
            crate::commands::common::remove_vm_dirs(&self.data_dir, &self.disk_dir).await
        {
            data_removed = false;
            errors.push(format!(
                "removing the VM's directories after failed clone setup: {error:#}"
            ));
        }
        if data_removed {
            if let Err(error) = state_manager.delete_state(&self.vm_id).await {
                errors.push(format!(
                    "deleting state after failed clone setup: {error:#}"
                ));
            }
        }
        // The mount targets the restore made, and the owner record.
        if let Err(error) = crate::reclaim::complete(&self.vm_id).await {
            errors.push(format!(
                "reclaiming the clone's resources after failed setup: {error:#}"
            ));
        }
        if errors.is_empty() && server.is_none() {
            info!(vm_id = %self.vm_id, "clone setup cleanup complete");
            return Ok(());
        }
        Err(CleanupFailure {
            server,
            steps: errors,
        })
    }
}

/// What `cleanup_failed` found. `server` is the implicit memory server's own failure, which is
/// usually the reason the setup failed; `steps` are teardown steps that failed.
#[derive(Debug)]
struct CleanupFailure {
    server: Option<String>,
    steps: Vec<String>,
}

impl std::fmt::Display for CleanupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts = Vec::new();
        if let Some(server) = &self.server {
            parts.push(format!(
                "implicit UFFD server failed during clone setup: {server}"
            ));
        }
        parts.extend(self.steps.iter().cloned());
        write!(f, "{}", parts.join("; "))
    }
}

impl std::error::Error for CleanupFailure {}

/// The error a failed clone setup returns: the original `error`, the memory server's failure
/// when `error` does not already carry it, and "cleanup also failed" only for teardown steps
/// that failed.
fn setup_failure_error(
    error: anyhow::Error,
    cleanup: std::result::Result<(), CleanupFailure>,
) -> anyhow::Error {
    let Err(cleanup) = cleanup else {
        return error;
    };
    let mut error = error;
    if let Some(server) = &cleanup.server {
        if !format!("{error:#}").contains(server.as_str()) {
            error = error.context(format!("the implicit UFFD server failed: {server}"));
        }
    }
    if !cleanup.steps.is_empty() {
        error = error.context(format!(
            "clone setup cleanup also failed: {}",
            cleanup.steps.join("; ")
        ));
    }
    error
}

/// Main dispatcher for snapshot commands
pub async fn cmd_snapshot(args: SnapshotArgs) -> Result<()> {
    match args.cmd {
        SnapshotCommands::Create(create_args) if create_args.stop || create_args.moves => {
            cmd_snapshot_create_and_stop(create_args).await
        }
        SnapshotCommands::Create(create_args) => cmd_snapshot_create(create_args).await,
        SnapshotCommands::Serve(serve_args) => cmd_snapshot_serve(serve_args).await,
        SnapshotCommands::Run(run_args) => cmd_snapshot_run(*run_args).await,
        SnapshotCommands::Hold(hold_args) => cmd_snapshot_hold(hold_args).await,
        SnapshotCommands::Pack(args) => super::snapshot_remote::cmd_pack(args).await,
        SnapshotCommands::PrefaultList(args) => super::snapshot_prefault::cmd(args).await,
        SnapshotCommands::Ls => cmd_snapshot_ls().await,
        SnapshotCommands::Export(export_args) => {
            super::snapshot_export::cmd_snapshot_export(export_args).await
        }
        SnapshotCommands::Import(crate::cli::SnapshotImportArgs {
            overlay: Some(overlay),
            on: Some(on),
            tag: Some(tag),
            link,
            throwaway,
            ..
        }) => {
            use super::snapshot_overlay::{import, Install};
            let how = match (link, throwaway) {
                (_, true) => Install::Throwaway,
                (true, false) => Install::Linked,
                (false, false) => Install::Durable,
            };
            import(&overlay, &on, &tag, how).await
        }
        SnapshotCommands::Import(import_args) => {
            super::snapshot_import::cmd_snapshot_import(import_args).await
        }
        SnapshotCommands::Check(check_args) => {
            super::snapshot_check::cmd_snapshot_check(check_args)
        }
        SnapshotCommands::SourceGuard(guard_args) => {
            super::snapshot_guard::cmd_snapshot_source_guard(guard_args).await
        }
    }
}

async fn snapshot_restore_runtime_config(
    args: &SnapshotRunArgs,
    kernel_profile: Option<&str>,
    recorded_firecracker: Option<&Path>,
) -> Result<(RuntimeConfig, FirecrackerChoice)> {
    snapshot_restore_runtime_config_with(
        args,
        kernel_profile,
        recorded_firecracker,
        crate::setup::get_kernel_profile,
        |profile, name| async move {
            crate::setup::get_configured_firecracker_for_profile(&profile, &name).await
        },
    )
    .await
}

/// Choose the Firecracker binary and args a restore runs with.
///
/// An explicit `--firecracker-bin` chooses the binary. Otherwise the restore runs on
/// the binary the snapshot recorded, and the snapshot's kernel profile resolves one
/// only when the snapshot records none or its binary no longer exists. Whichever
/// binary runs, the args are the caller's, else the snapshot's kernel profile's.
///
/// FCVM_FIRECRACKER_BIN does not apply to a restore that uses the recorded binary:
/// find_firecracker consults it only when neither the snapshot nor a kernel profile
/// names a binary.
async fn snapshot_restore_runtime_config_with<GetProfile, Resolve, ResolveFuture>(
    args: &SnapshotRunArgs,
    kernel_profile: Option<&str>,
    recorded_firecracker: Option<&Path>,
    mut get_profile: GetProfile,
    mut resolve: Resolve,
) -> Result<(RuntimeConfig, FirecrackerChoice)>
where
    GetProfile: FnMut(&str) -> Result<Option<crate::setup::KernelProfile>>,
    Resolve: FnMut(crate::setup::KernelProfile, String) -> ResolveFuture,
    ResolveFuture: std::future::Future<Output = Result<Option<PathBuf>>>,
{
    let mut config = RuntimeConfig {
        firecracker_bin: args.firecracker_bin.as_ref().map(PathBuf::from),
        firecracker_args: args.firecracker_args.clone(),
        boot_args: None,
        fuse_readers: None,
        gpu_driver_image: None,
    };
    let requested = config.firecracker_bin.is_some();

    // The clone must run on the binary that created the snapshot: a Firecracker
    // that writes a newer snapshot format rejects an older one. The snapshot
    // records that binary. Resolving one from the kernel profile is the fallback
    // for a snapshot that records none or whose binary no longer exists.
    let choice = match recorded_firecracker {
        _ if requested => FirecrackerChoice::Requested,
        Some(path) if path.exists() => FirecrackerChoice::Recorded,
        Some(path) => {
            warn!(
                recorded = %path.display(),
                "the snapshot's recorded Firecracker binary no longer exists; \
                 resolving one from its kernel profile"
            );
            FirecrackerChoice::RecordedMissing(path.to_path_buf())
        }
        None => FirecrackerChoice::NotRecorded,
    };

    // The snapshot's kernel profile supplies the Firecracker args, under an explicit
    // --firecracker-bin too: SnapshotRunArgs.firecracker_args has no CLI flag, and a
    // nested snapshot needs its profile's --enable-nv2 whichever binary restores it.
    // The profile also supplies the binary when the snapshot records none. Resolving
    // "default" for a nested-profile snapshot would restore a vEL2 (NV2) guest on a
    // Firecracker without NV2 support. Profiles that define no firecracker of their
    // own (e.g. btrfs) were CREATED on the default profile's custom Firecracker
    // (prepare_vm falls back to it), so the restore falls back the same way; a plain
    // PATH `firecracker` would be a different binary than the one that created the
    // snapshot.
    let profile_name = kernel_profile.unwrap_or("default");
    let Some(profile) = get_profile(profile_name)? else {
        anyhow::ensure!(
            requested,
            "snapshot kernel profile '{}' is not configured; refusing to restore with a different Firecracker",
            profile_name
        );
        warn!(
            profile = %profile_name,
            "the snapshot's kernel profile is not configured; restoring on the requested \
             Firecracker without the profile's arguments"
        );
        return Ok((config, choice));
    };
    if config.firecracker_args.is_none() {
        config.firecracker_args = profile_firecracker_args(kernel_profile, &mut get_profile)?;
    }

    let configured_profile = if profile.firecracker_repo.is_some()
        || profile.firecracker_commit.is_some()
    {
        Some((profile, profile_name.to_string()))
    } else if profile_name != "default" {
        match get_profile("default")? {
            Some(default_profile) => (default_profile.firecracker_repo.is_some()
                || default_profile.firecracker_commit.is_some())
            .then(|| (default_profile, "default".to_string())),
            None => {
                anyhow::ensure!(
                    requested,
                    "default kernel profile is not configured; refusing to restore snapshot profile '{}' through PATH Firecracker",
                    profile_name
                );
                None
            }
        }
    } else {
        None
    };

    // An explicit binary is never resolved from the profile.
    if choice == FirecrackerChoice::Recorded {
        config.firecracker_bin = recorded_firecracker.map(Path::to_path_buf);
    } else if let Some((configured_profile, configured_name)) =
        configured_profile.filter(|_| !requested)
    {
        config.firecracker_bin = Some(
            resolve(configured_profile, configured_name.clone())
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "profile '{}' configures Firecracker but resolved no binary",
                        configured_name
                    )
                })?,
        );
    }

    Ok((config, choice))
}

/// Why a restore with no serve process pages its memory in through an in-process
/// UFFD server instead of handing memory.bin to Firecracker's File backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImplicitUffdReason {
    /// Firecracker rejects the File backend for hugepage snapshots.
    Hugepages,
    /// The restore launches Firecracker with `--enable-nv2`, so the guest runs with a
    /// virtual EL2 (ARM64 NV2). The File backend maps memory.bin MAP_PRIVATE, so the
    /// guest's first write to each page is a host copy-on-write. On arm64 the MMU-notifier
    /// invalidate for that copy reaches `kvm_unmap_gfn_range`, which unmaps every nested
    /// stage-2 MMU over its whole range (`kvm_nested_s2_unmap`), so each first write
    /// throws away all of an L2 guest's translations. UFFD copy fills anonymous memory
    /// that a later write does not copy. This chain is read from
    /// arch/arm64/kvm/{mmu,nested}.c and has not been traced on hardware.
    Nv2,
    /// `FCVM_FORCE_UFFD`, for debugging and tests.
    Forced,
    /// `snapshot create`'s probe (`--write-set-probe`): its server records the snapshot's
    /// working set and tracks which pages the clone writes (`uffd::WriteTracker`), so one
    /// restore gives the snapshot both its working set and its write set.
    WriteSetProbe,
    /// The snapshot's guest reports free pages, and on the File backend each reported
    /// block can become a mapping of its own, more than `vm.max_map_count` allows. Copy
    /// mode's guest memory is anonymous, so Firecracker discards a reported block with
    /// `MADV_DONTNEED` and the mapping stays whole.
    MapCount(MapCountShortfall),
}

impl ImplicitUffdReason {
    /// Whether this restore's server first drops idle snapshots' memory files from the page
    /// cache (#1066, `uffd::release`). Not for `snapshot create`'s probe: it restores a
    /// snapshot whose memory file the create has just written, so there is nothing of its own
    /// to protect, and every create would otherwise drop the cache of every other idle
    /// snapshot. A File-backend restore of one of those then reads its memory file from disk:
    /// 2000 File restores at 512 at once ran 531 to 537 clones/s at 0.30 CPU-s a start with
    /// the memory file dropped, against 932 to 953 clones/s at 0.15 to 0.16 with it cached.
    fn releases_idle_snapshots(&self) -> bool {
        !matches!(self, Self::WriteSetProbe)
    }
}

impl std::fmt::Display for ImplicitUffdReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hugepages => f.write_str("hugepages require UFFD"),
            Self::Nv2 => f.write_str("NV2 guests avoid the File backend's copy-on-write"),
            Self::Forced => f.write_str("FCVM_FORCE_UFFD"),
            Self::WriteSetProbe => f.write_str("the write-set probe tracks its clone's writes"),
            Self::MapCount(shortfall) => write!(f, "{shortfall}"),
        }
    }
}

/// Mappings a Firecracker process holds besides the ones free page reporting can add to
/// its guest memory, bounded with headroom. A 4 GiB guest's Firecracker held 46 after a
/// cold boot at 1 vCPU, 102 at 8 and 294 at 32 (Firecracker's limit), about 8 per vCPU.
/// The 8-vCPU guest's File-backend restore held 108 before its guest freed memory, and 164
/// after it freed 1.5 GiB once, 32 of them pieces of memory.bin. 4096 leaves room for
/// allocator arenas and devices and is under 1 percent of the 1,048,576 Ubuntu sets.
const FIRECRACKER_BASELINE_MAPPINGS: u64 = 4096;

/// A restore whose guest can report free pages in more blocks than `vm.max_map_count`
/// allows mappings, on a transport that gives each reported block a mapping of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MapCountShortfall {
    /// The most mappings the restored Firecracker can need.
    needed: u64,
    /// The host's `vm.max_map_count`.
    max_map_count: u64,
    /// The guest's `page_reporting_order` the count assumes.
    order: u32,
}

impl std::fmt::Display for MapCountShortfall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "free page reporting at page_reporting_order {} can split guest memory into up to \
             {} mappings, and vm.max_map_count is {}",
            self.order, self.needed, self.max_map_count
        )
    }
}

/// The most mappings a restored Firecracker can hold when its guest reports free pages in
/// blocks of `order` and the memory transport replaces each reported range with a fresh
/// anonymous mapping (the File backend and minor mode: `discard_range` in the fork's
/// `vstate/memory.rs`).
///
/// A reported block is a free buddy block of at least `GUEST_PAGE_BYTES << order` bytes,
/// aligned to its size, so every split falls on a block boundary and no mapping of guest
/// memory is smaller than one block. Guest memory therefore never holds more mappings than
/// it holds blocks, which is reached when reported and unreported blocks alternate. The
/// split points between guest memory regions (two on x86 above 3 GiB) are within the
/// baseline's headroom.
fn free_page_reporting_mappings(memory_mib: u32, order: u32) -> u64 {
    let block = crate::storage::snapshot::GUEST_PAGE_BYTES << order.min(32);
    let memory = u64::from(memory_mib) * 1024 * 1024;
    memory.div_ceil(block) + FIRECRACKER_BASELINE_MAPPINGS
}

/// Whether a restore that splits guest memory on free page reports can exceed
/// `vm.max_map_count`: None when the guest does not report free pages, or when the
/// sysctl allows every mapping it can need.
fn free_page_reporting_shortfall(
    free_page_reporting: bool,
    memory_mib: u32,
    order: u32,
    max_map_count: u64,
) -> Option<MapCountShortfall> {
    if !free_page_reporting {
        return None;
    }
    let needed = free_page_reporting_mappings(memory_mib, order);
    (needed > max_map_count).then_some(MapCountShortfall {
        needed,
        max_map_count,
        order,
    })
}

/// [`free_page_reporting_shortfall`] for a snapshot's restore, with `vm.max_map_count` from
/// `max_map_count`, which is read only when the snapshot's guest reports free pages. A
/// snapshot that records no order was taken before fcvm recorded it (or the read failed),
/// and its guest is assumed to have held the default.
fn restore_map_count_shortfall_with(
    metadata: &crate::storage::SnapshotMetadata,
    memory_mib: u32,
    max_map_count: impl FnOnce() -> Result<u64>,
) -> Result<Option<MapCountShortfall>> {
    if !metadata.balloon_free_page_reporting {
        return Ok(None);
    }
    let order = match metadata.page_reporting_order {
        Some(order) => order,
        None => {
            let order = crate::storage::snapshot::DEFAULT_PAGE_REPORTING_ORDER;
            info!(
                order,
                block_kib = (crate::storage::snapshot::GUEST_PAGE_BYTES << order) / 1024,
                "the snapshot records no free page reporting order; assuming the guest default"
            );
            order
        }
    };
    Ok(free_page_reporting_shortfall(
        true,
        memory_mib,
        order,
        max_map_count()?,
    ))
}

/// [`restore_map_count_shortfall_with`] against this host's `vm.max_map_count`.
fn restore_map_count_shortfall(
    metadata: &crate::storage::SnapshotMetadata,
    memory_mib: u32,
) -> Result<Option<MapCountShortfall>> {
    restore_map_count_shortfall_with(metadata, memory_mib, crate::utils::read_max_map_count)
}

/// The UFFD mode an implicit server runs for a restore that cannot take a minor-mode split
/// of its guest memory: copy, whose anonymous memory a reported block does not split.
fn backing_within_map_count(
    backing: UffdBacking,
    shortfall: Option<MapCountShortfall>,
) -> UffdBacking {
    match (backing, shortfall) {
        (UffdBacking::Minor { .. }, Some(_)) => UffdBacking::Copy,
        _ => backing,
    }
}

/// Refuse a minor-mode restore that can exceed `vm.max_map_count`. A minor-mode clone maps
/// its guest memory `MAP_PRIVATE` over the server's memfd, so Firecracker replaces each
/// block the guest reports with a mapping of its own, and once the count passes the sysctl
/// the replacement fails after `MAP_FIXED` has unmapped the range and Firecracker panics.
/// The mode is the serve's, so the restore has no other transport to fall back to.
fn ensure_minor_within_map_count(
    backing: UffdBacking,
    shortfall: Option<MapCountShortfall>,
    remedy: &str,
) -> Result<()> {
    match (backing, shortfall) {
        (UffdBacking::Minor { .. }, Some(shortfall)) => bail!(
            "{shortfall}: a minor-mode restore of this snapshot can exceed vm.max_map_count and \
             Firecracker would panic. Raise it to at least {} (`sysctl -w vm.max_map_count={}`), \
             or {remedy}",
            shortfall.needed,
            shortfall.needed
        ),
        _ => Ok(()),
    }
}

/// The page-materialisation mode a UFFD server runs, given the requested one
/// (`--uffd-mode` or `FCVM_UFFD_MODE`) and whether the guest is NV2.
///
/// An NV2 guest always gets copy mode: MINOR maps the snapshot memfd MAP_PRIVATE, so the
/// guest's first write to a page is the same copy-on-write that rules out the File
/// backend.
fn uffd_backing_for(requested: UffdBacking, nv2: bool) -> UffdBacking {
    if nv2 {
        UffdBacking::Copy
    } else {
        requested
    }
}

/// The Firecracker arguments a snapshot's clones run with when the caller gives none:
/// the recorded profile's own, or the default profile's for a profile that defines
/// neither a Firecracker nor arguments of its own. Such a profile was created on the
/// default profile's Firecracker, and `snapshot_restore_runtime_config_with` restores
/// it there, so it runs with the default profile's arguments too.
fn profile_firecracker_args<GetProfile>(
    kernel_profile: Option<&str>,
    mut get_profile: GetProfile,
) -> Result<Option<String>>
where
    GetProfile: FnMut(&str) -> Result<Option<crate::setup::KernelProfile>>,
{
    let name = kernel_profile.unwrap_or("default");
    let Some(profile) = get_profile(name)? else {
        return Ok(None);
    };
    let own_firecracker =
        profile.firecracker_repo.is_some() || profile.firecracker_commit.is_some();
    if profile.firecracker_args.is_some() || own_firecracker || name == "default" {
        return Ok(profile.firecracker_args);
    }
    Ok(get_profile("default")?.and_then(|default| default.firecracker_args))
}

/// `snapshot serve`'s mode, and whether the snapshot's clones run with `--enable-nv2`: the
/// requested mode, or copy for NV2 clones. A serve launches no Firecracker, so it applies the
/// rule the clones take their Firecracker arguments by (`profile_firecracker_args`).
fn serve_uffd_backing<GetProfile>(
    requested: UffdBacking,
    kernel_profile: Option<&str>,
    get_profile: GetProfile,
) -> Result<(UffdBacking, bool)>
where
    GetProfile: FnMut(&str) -> Result<Option<crate::setup::KernelProfile>>,
{
    let nv2 = profile_firecracker_args(kernel_profile, get_profile)?
        .as_deref()
        .is_some_and(crate::setup::firecracker_args_enable_nv2);
    Ok((uffd_backing_for(requested, nv2), nv2))
}

/// Memory transport for a Firecracker restore with no serve process: every
/// `snapshot run --snapshot`, which is also how the podman snapshot cache restores,
/// on a hit and when the NV2 miss path relaunches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectRestoreMemory {
    /// Firecracker maps memory.bin MAP_PRIVATE; clean pages stay shared through the
    /// host page cache.
    File,
    /// An in-process UFFD server fills the guest's memory.
    ImplicitUffd(ImplicitUffdReason),
}

/// `FCVM_GPU_GUEST_MEMORY`: `hugepages` (the default) restores a GPU clone into prefilled
/// hugepage memory; `file` keeps the File backend.
const GPU_GUEST_MEMORY_ENV: &str = "FCVM_GPU_GUEST_MEMORY";

/// Whether a restore attaches its GPUs over prefilled hugepage memory
/// (`crate::storage::hugepage_spares`) instead of `direct`. Only a restore with GPUs does: the
/// DMA map pins every page of guest memory, which costs about 0.65 s per GiB on the File
/// backend's 4 KiB copy-on-write pages, while prefilled 2 MiB pages pin in milliseconds and
/// cost nothing in sharing, since a pinned private mapping shares no page anyway. A snapshot
/// whose guest reports free pages keeps its backend: hugepages cannot return them.
fn prefill_gpu_memory(
    gpus: &[String],
    direct: DirectRestoreMemory,
    free_page_reporting: bool,
) -> bool {
    if gpus.is_empty() || free_page_reporting {
        return false;
    }
    if std::env::var(GPU_GUEST_MEMORY_ENV).is_ok_and(|v| v == "file") {
        return false;
    }
    matches!(
        direct,
        DirectRestoreMemory::File
            | DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Hugepages)
    )
}

/// Whether the Firecracker this restore runs on takes a prefilled backing: the fork's
/// binary carries the greeting the backend expects (`FCVM_PREFILLED_MEMORY`). A snapshot
/// records the binary that made it, and one made before the backend existed restores on that
/// binary, which would refuse the load.
fn restore_vmm_accepts_prefilled(
    runtime_config: &RuntimeConfig,
    kernel_profile: Option<&str>,
    fallback: DirectRestoreMemory,
) -> bool {
    let firecracker = super::common::find_firecracker(runtime_config).ok();
    let accepts = firecracker
        .as_ref()
        .and_then(|bin| std::fs::read(bin).ok())
        .is_some_and(|bytes| binary_names_prefilled(&bytes));
    if !accepts {
        // Loud: the restore still works, seconds slower for a GPU guest, and nothing else
        // says why.
        let profile = kernel_profile.unwrap_or("default");
        let configured = crate::setup::configured_profile_firecracker_commit(profile)
            .ok()
            .flatten();
        let built = crate::setup::embedded_profile_firecracker_commit(profile);
        let (backend, transport) = fallback_transport(fallback);
        warn!(
            firecracker = ?firecracker,
            profile,
            configured_commit = ?configured,
            this_build_commit = ?built,
            backend,
            "{}",
            prefilled_fallback_message(transport, profile, configured.as_deref(), built.as_deref())
        );
    }
    accepts
}

/// The restored record's backend name and a description of the transport a GPU restore
/// uses instead of prefilled hugepages: the File backend, or the implicit UFFD server a
/// hugepage snapshot restores through.
fn fallback_transport(fallback: DirectRestoreMemory) -> (&'static str, &'static str) {
    match fallback {
        DirectRestoreMemory::File => ("file", "the File backend"),
        DirectRestoreMemory::ImplicitUffd(_) => ("uffd-file", "an implicit UFFD server"),
    }
}

/// Why a GPU restore runs on `transport`, and what puts it on prefilled hugepages.
fn prefilled_fallback_message(
    transport: &str,
    profile: &str,
    configured: Option<&str>,
    built: Option<&str>,
) -> String {
    let base = format!(
        "this GPU restore loads guest memory through {transport}, not prefilled hugepages, \
         because its Firecracker has no Prefilled memory backend"
    );
    match (configured, built) {
        (Some(configured), Some(built)) if configured != built => format!(
            "{base}: the host's rootfs-config.toml pins Firecracker {configured} for profile \
             '{profile}' and this fcvm build pins {built}. Run `fcvm setup --generate-config \
             --force` and `fcvm setup --kernel-profile {profile}`, then remake the snapshot"
        ),
        _ => format!(
            "{base}: the snapshot records a Firecracker built before the backend existed. \
             Remake the snapshot with this host's profile '{profile}'"
        ),
    }
}

fn binary_names_prefilled(bytes: &[u8]) -> bool {
    const GREETING: &[u8] = b"FCVM_PREFILLED_MEMORY";
    bytes.windows(GREETING.len()).any(|w| w == GREETING)
}

/// A prefilled backing and the pool slot it came from.
struct PrefilledBacking {
    file: std::sync::Arc<PrefillMemory>,
    gate: SpareGate,
}

/// Whether a restore's prefill may still take a spare from the pool, what it took, and who
/// refills it.
///
/// A spare the restore does not keep is refilled only once its memory is freed (#1880): on a
/// fixed hugepage pool the refill needs those pages, and a cancelled copy (a blocking task
/// that cannot be aborted) holds them until it finishes.
#[derive(Debug, Default)]
enum SpareClaim {
    /// Nothing taken yet; the prefill may take one.
    #[default]
    Open,
    /// A spare is in the restore's memory.
    Taken(PrefillRefill),
    /// The memory of a taken spare was freed before the restore gave it up.
    Released(PrefillRefill),
    /// The restore gave up a taken spare whose memory is not freed yet: freeing it refills.
    Owed(PrefillRefill),
    /// The pool had none, so the memory was allocated outside it: a clone that runs on it
    /// still fills the pool, so restores warm a cold pool.
    Unclaimed(PrefillRefill),
    /// Given up before a spare was taken, or settled: nothing more to refill.
    Closed,
}

/// A restore's [`SpareClaim`] and how it starts a refill.
#[derive(Debug)]
struct ClaimGate {
    state: std::sync::Mutex<SpareClaim>,
    refill: fn(&PrefillRefill),
}

type SpareGate = std::sync::Arc<ClaimGate>;

impl ClaimGate {
    fn new(refill: fn(&PrefillRefill)) -> SpareGate {
        std::sync::Arc::new(Self {
            state: std::sync::Mutex::new(SpareClaim::Open),
            refill,
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, SpareClaim> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Take a spare: `claim` runs under the lock unless the restore has given the prefill up,
    /// so giving up either comes first (nothing is taken) or sees what was taken. `None` when
    /// given up.
    fn claim<T>(
        &self,
        refill: PrefillRefill,
        claim: impl FnOnce() -> Result<Option<T>>,
    ) -> Result<Option<Option<T>>> {
        let mut state = self.state();
        if !matches!(*state, SpareClaim::Open) {
            return Ok(None);
        }
        let claimed = claim()?;
        *state = if claimed.is_some() {
            SpareClaim::Taken(refill)
        } else {
            SpareClaim::Unclaimed(refill)
        };
        Ok(Some(claimed))
    }

    /// The restore gives the memory up: a spare whose memory is already freed is refilled now,
    /// one still held is refilled when it is freed, and none is taken from now on.
    fn give_up(&self) {
        let mut state = self.state();
        let refill = match std::mem::replace(&mut *state, SpareClaim::Closed) {
            SpareClaim::Released(refill) => Some(refill),
            SpareClaim::Taken(refill) => {
                *state = SpareClaim::Owed(refill);
                None
            }
            SpareClaim::Owed(refill) => {
                *state = SpareClaim::Owed(refill);
                None
            }
            _ => None,
        };
        drop(state);
        if let Some(refill) = refill {
            (self.refill)(&refill);
        }
    }

    /// The memory was freed: a spare the restore gave up is refilled now.
    fn released(&self) {
        let mut state = self.state();
        let refill = match std::mem::replace(&mut *state, SpareClaim::Closed) {
            SpareClaim::Owed(refill) => Some(refill),
            SpareClaim::Taken(refill) => {
                *state = SpareClaim::Released(refill);
                None
            }
            other => {
                *state = other;
                None
            }
        };
        drop(state);
        if let Some(refill) = refill {
            (self.refill)(&refill);
        }
    }

    /// The clone runs on the memory: the pool gets a spare for it now, once, whether the
    /// memory came from the pool or was allocated because the pool had none.
    fn settle(&self) {
        let refill = match std::mem::replace(&mut *self.state(), SpareClaim::Closed) {
            SpareClaim::Taken(refill)
            | SpareClaim::Released(refill)
            | SpareClaim::Unclaimed(refill) => Some(refill),
            _ => None,
        };
        if let Some(refill) = refill {
            (self.refill)(&refill);
        }
    }
}

/// The hugepage memory a prefill fills. Its pages are freed when it is dropped (and every
/// mapping of it is gone), and only then is a spare the restore gave up refilled.
#[derive(Debug)]
struct PrefillMemory {
    file: Option<std::fs::File>,
    gate: SpareGate,
}

impl PrefillMemory {
    fn file(&self) -> &std::fs::File {
        self.file.as_ref().expect("held until drop")
    }
}

impl std::os::fd::AsRawFd for PrefillMemory {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.file().as_raw_fd()
    }
}

impl Drop for PrefillMemory {
    fn drop(&mut self) {
        drop(self.file.take());
        self.gate.released();
    }
}

/// [`prepare_prefilled_memory`] running beside the clone's setup. A restore that stops
/// before it uses the memory drops this: the prefill takes no spare from then on, and one it
/// already took is refilled once its memory is freed (a started copy cannot be cancelled; it
/// finishes and frees its memory on its own).
struct EarlyPrefill {
    started: std::time::Instant,
    task: Option<tokio::task::JoinHandle<Option<PrefilledBacking>>>,
    gate: SpareGate,
}

impl EarlyPrefill {
    fn start(gpus: Vec<String>, memory_path: PathBuf) -> Self {
        let gate = ClaimGate::new(spawn_refill);
        let task_gate = gate.clone();
        Self {
            started: std::time::Instant::now(),
            task: Some(tokio::spawn(async move {
                prepare_prefilled_memory(&gpus, &memory_path, task_gate).await
            })),
            gate,
        }
    }

    /// The prefilled backing, or none: the restore then loads without hugepages, and a spare
    /// the failed prefill took is refilled.
    async fn wait(mut self) -> Option<PrefilledBacking> {
        let task = self.task.take().expect("waited once");
        let backing = match task.await {
            Ok(backing) => backing,
            Err(error) => {
                warn!(error = %error, "the hugepage prefill task ended; restoring without it");
                None
            }
        };
        if backing.is_none() {
            self.gate.give_up();
        }
        backing
    }
}

impl Drop for EarlyPrefill {
    fn drop(&mut self) {
        let Some(task) = self.task.take() else {
            return;
        };
        task.abort();
        // Given up before the task's output (the memory, if it finished) is dropped with it,
        // so freeing the memory finds the refill owed.
        self.gate.give_up();
        drop(task);
    }
}

/// The pool a restore took its memory from, refilled after the clone is acknowledged.
#[derive(Debug, Clone)]
struct PrefillRefill {
    node: Option<u32>,
    mib: u64,
}

/// Claim a hugepage spare on the first GPU's NUMA node (or allocate one) and copy the memory
/// file into it. `None`, with a warning, when the host cannot give hugepages: the restore then
/// uses the transport it would have used without them.
async fn prepare_prefilled_memory(
    gpus: &[String],
    memory_path: &Path,
    gate: SpareGate,
) -> Option<PrefilledBacking> {
    use crate::storage::hugepage_spares as spares;
    let node = gpus.first().and_then(|g| spares::pci_numa_node(g));
    let memory_path = memory_path.to_path_buf();
    let started = std::time::Instant::now();
    let result = tokio::task::spawn_blocking(
        move || -> Result<Option<(PrefillMemory, bool, spares::FillStats, u64)>> {
            let size = std::fs::metadata(&memory_path)
                .with_context(|| format!("stat {}", memory_path.display()))?
                .len();
            let size = size.div_ceil(spares::HUGE_PAGE) * spares::HUGE_PAGE;
            let mib = size >> 20;
            let dir = spares::default_dir();
            let pool = spares::Spares::open(&dir)?;
            let Some(claimed) =
                gate.claim(PrefillRefill { node, mib }, || pool.claim(node, mib))?
            else {
                return Ok(None);
            };
            let (file, claimed) = match claimed {
                Some(file) => (file, true),
                None => (
                    spares::allocate_unnamed(&dir, size, node, spares::COPY_THREADS)?,
                    false,
                ),
            };
            // Owned with the gate from here, so whatever drops it reports the pages freed.
            let memory = PrefillMemory {
                file: Some(file),
                gate: gate.clone(),
            };
            let stats = spares::fill_from(memory.file(), &memory_path, spares::FILL_THREADS, node)?;
            Ok(Some((memory, claimed, stats, mib)))
        },
    )
    .await;
    match result {
        Ok(Ok(None)) => {
            info!("the restore no longer needs its hugepage prefill");
            None
        }
        Ok(Ok(Some((memory, claimed, stats, mib)))) => {
            info!(
                node = ?node,
                mib,
                spare = claimed,
                copied_mib = stats.data_mib,
                hole_mib = stats.hole_mib,
                copy_ms = stats.ms,
                total_ms = started.elapsed().as_millis() as u64,
                "guest memory prefilled into hugepages"
            );
            Some(PrefilledBacking {
                gate: memory.gate.clone(),
                file: std::sync::Arc::new(memory),
            })
        }
        Ok(Err(error)) => {
            warn!(
                error = %format!("{error:#}"),
                "no hugepage memory for this GPU restore; restoring without it"
            );
            None
        }
        Err(error) => {
            warn!(error = %error, "the hugepage prefill panicked; restoring without it");
            None
        }
    }
}

/// Start `fcvm gpu spares fill` for the pool a restore used, detached: it holds the
/// pool's lock, so concurrent restores' refills add up to the pool's count, and it is never
/// on a restore's path. A refill that dies leaves at most an unfinished `.tmp-` file, which
/// the next fill removes.
fn spawn_refill(refill: &PrefillRefill) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = std::process::Command::new(exe);
    command.args(["gpu", "spares", "fill", "--mib", &refill.mib.to_string()]);
    if let Some(node) = refill.node {
        command.args(["--node", &node.to_string()]);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid in the child between fork and exec, async-signal-safe.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    match command.spawn() {
        Ok(child) => {
            info!(pid = child.id(), node = ?refill.node, mib = refill.mib, "refilling the hugepage spare pool")
        }
        Err(error) => warn!(error = %error, "could not start the hugepage spare refill"),
    }
}

/// How long `snapshot create`'s write-set probe may run: a hang guard, not a budget. The
/// probe publishes its write set [`crate::storage::write_set::RECORD_AFTER`] after its output
/// connects and stops itself once that is done and it is healthy.
const WRITE_SET_PROBE_GUARD: Duration = Duration::from_secs(300);

/// Whether `snapshot create` records the new snapshot's write set with a probe before it
/// returns: only for a Firecracker memory image that got no set from its parent. Never for a
/// TTY snapshot (its restores make no output handshake, and a clone records only after
/// one), hugepage memory (its restores page in through UFFD and take no write set, which covers GPU
/// snapshots), a GPU-warm snapshot, or a create whose GPU recovery failed. `--no-probe`
/// (`no_probe`) turns it off.
/// A snapshot whose parent had a set inherits it instead ([`give_parent_write_set`]), at no
/// cost to the create. The podman snapshot cache's creates (`commands::podman::snapshot`)
/// never record one: the probe costs the create a restore, which on the cache's miss path is
/// the first run's own wait.
fn create_records_write_set(
    memory_published: bool,
    inherited: bool,
    hugepages: bool,
    tty: bool,
    gpu_warm: bool,
    gpu_recovery_failed: bool,
    no_probe: bool,
) -> bool {
    memory_published
        && !inherited
        && !hugepages
        && !tty
        && !gpu_warm
        && !gpu_recovery_failed
        && !no_probe
}

/// `snapshot create`'s write-set probe: `snapshot run --snapshot <tag> --write-set-probe` of
/// the binary `exe`. It publishes no host port, because the source still holds its listeners,
/// and it is confined when the source is (`confine`). A source with `--host-loopback-ports`
/// (`limited`) recorded it in the snapshot, which then restores on the TUN stack alone.
fn write_set_probe_command(
    exe: &Path,
    snapshot_name: &str,
    name: &str,
    confine: bool,
    limited: bool,
) -> tokio::process::Command {
    let mut command = super::podman::restore_probe_command(exe, snapshot_name, name);
    command
        .args(["--write-set-probe", "--publish", PUBLISH_NONE])
        .args(confine.then_some("--confine"));
    if limited {
        command.args(["--rootless-stack", "tun"]);
    }
    command
}

/// Refuses `snapshot run --write-set-probe` for a snapshot the probe cannot record: a
/// disk-only snapshot cold-boots, and a raw guest restores on a path with no recording.
fn refuse_write_set_probe(
    write_set_probe: bool,
    kind: crate::storage::SnapshotKind,
    runs_fc_agent: bool,
    snapshot_name: &str,
) -> Result<()> {
    if write_set_probe && (kind == crate::storage::SnapshotKind::DiskOnly || !runs_fc_agent) {
        bail!(
            "a write-set probe has nothing to record: '{snapshot_name}' is a disk-only \
             snapshot or a raw guest's, which restore on no File backend"
        );
    }
    Ok(())
}

/// Refuses a write-set probe whose restore would not run on a write-tracking server: hugepage
/// memory (hugetlb refuses the zero copies the tracking installs, and its restores take no
/// write set) and NV2 guests (copy mode's write-protect faults are untried under nested
/// virtualization).
fn refuse_write_set_probe_memory(
    write_set_probe: bool,
    direct: DirectRestoreMemory,
    snapshot_name: &str,
) -> Result<()> {
    if write_set_probe
        && direct != DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::WriteSetProbe)
    {
        bail!(
            "a write-set probe has nothing to record: '{snapshot_name}' restores into hugepage \
             or NV2 memory ({direct:?}), which the probe's write tracking does not serve"
        );
    }
    Ok(())
}

/// Restore the snapshot just created once, with a probe clone (`snapshot run
/// --write-set-probe`) on a write-tracking memory server, and stop it once it is healthy and
/// its write set is published, which is [`crate::storage::write_set::RECORD_AFTER`] after its
/// output connects. Holding the probe up longer after healthy did not help the first burst:
/// with holds of 0, 1, 2, 3 and 5 s (two creates each; 2000 clones of a 256 MiB nginx guest,
/// 512 at once, UFFD, c9gd.metal-48xl) the creates took 2.39, 2.40, 2.40, 3.40 and 5.41 s,
/// and the first bursts on them ran 950.1 and 935.5, 856.9 and 952.3, 879.9 and 874.4, 862.9
/// and 896.0, and 917.7 and 902.9 clones/s, at 0.149 to 0.164 CPU-s a start.
///
/// Its server records the snapshot's UFFD working set, and the pages it wrote are published
/// as a provisional write set (`storage::write_set`), so the snapshot's first
/// clones replay a working set and its first File-backend clones populate a write set. The
/// first File-backend clone after it records the generation's own write set, which replaces
/// the probe's. A probe that records nothing is logged and the snapshot stands: both sets are
/// hints.
async fn record_write_set_by_probe(
    snapshot_name: &str,
    snapshot_dir: &Path,
    memory: &Path,
    confine: bool,
    limited: bool,
) {
    let started = std::time::Instant::now();
    let probe = async {
        let exe = std::env::current_exe().context("locating the fcvm binary")?;
        let mut command = write_set_probe_command(
            &exe,
            snapshot_name,
            &format!("write-set-{}", std::process::id()),
            confine,
            limited,
        );
        // The probe stops itself; an error here names a probe that exited unrecorded or ran
        // past the guard, and the sidecar below is what decides.
        let ran = super::podman::run_recording(
            &mut command,
            WRITE_SET_PROBE_GUARD,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await;
        let target = crate::storage::write_set::Target::at_restore(
            snapshot_dir,
            memory,
            &snapshot_dir.join("config.json"),
        )?;
        let provisional = target.provisional();
        if !provisional.is_file() {
            return Err(ran
                .err()
                .unwrap_or_else(|| anyhow::anyhow!("the probe exited"))
                .context("the probe recorded no write set"));
        }
        if let Err(error) = &ran {
            warn!(
                snapshot = %snapshot_name,
                error = %format!("{error:#}"),
                "the write-set probe recorded the set but did not stop cleanly"
            );
        }
        let working_set_pages = open_snapshot_working_set(snapshot_dir)
            .map(|(store, _)| store.to_prefetch().len())
            .unwrap_or(0);
        Ok((
            std::fs::read_to_string(&provisional)?.lines().count(),
            working_set_pages,
        ))
    };
    match probe.await {
        Ok((ranges, working_set_pages)) => info!(
            snapshot = %snapshot_name,
            ranges,
            working_set_pages,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "recorded a provisional write set and the working set; the snapshot's first \
             File-backend clone records its own write set"
        ),
        Err(error) => warn!(
            snapshot = %snapshot_name,
            error = %format!("{error:#}"),
            "the write-set probe recorded nothing; the snapshot's first clone will record its set"
        ),
    }
}

/// The list of the data in the memory of a snapshot that `--memory-from` restores, or that
/// `snapshot hold` keeps: what it has in place of its memory image when it was imported with
/// --memory-arrives.
///
/// `flag` is the option the user gave (`--memory-from` or `--memory-base`), which the refusals
/// name.
fn arriving_memory_runs(
    config: &crate::storage::SnapshotConfig,
    name: &str,
    flag: &str,
) -> Result<MemoryRuns> {
    use crate::storage::memory_runs::beside;
    anyhow::ensure!(
        config.overlay_of.is_none(),
        "{name} is only what changed in the snapshot it was made from: `snapshot run --snapshot \
         {name} --memory-base FILE` runs it on that one's held memory"
    );
    let list = beside(&config.memory_path).with_context(|| {
        format!("{flag} is for a snapshot imported with --memory-arrives, and {name} is not")
    })?;
    anyhow::ensure!(
        config.metadata.guest.runs_fc_agent(),
        "{flag} does not restore {name}, whose guest runs no fc-agent"
    );
    let runs = MemoryRuns::read(&list)?;
    let memory = u64::from(config.metadata.memory_mib) << 20;
    anyhow::ensure!(
        runs.image_len() == memory,
        "{} is of an image of {} bytes, and the snapshot's memory has {memory}",
        list.display(),
        runs.image_len()
    );
    Ok(runs)
}

/// Refuse a snapshot that `--memory-base` cannot run: one that is not an overlay and whose memory
/// `snapshot hold` cannot keep.
fn check_memory_base(config: &crate::storage::SnapshotConfig, name: &str) -> Result<()> {
    if config.overlay_of.is_none() && !memory_is_here(config) {
        arriving_memory_runs(config, name, "--memory-base")?;
    }
    Ok(())
}

/// Whether the snapshot's memory image is on this host. An overlay has none, nor has a snapshot that
/// was imported with --memory-arrives.
fn memory_is_here(config: &crate::storage::SnapshotConfig) -> bool {
    config.overlay_of.is_none() && config.memory_path.exists()
}

/// The memory of a snapshot that `snapshot hold` holds.
#[derive(Debug)]
enum MemoryToHold {
    /// Its memory image, which is on this host.
    Image(ImageToHold),
    /// The list of its memory's data, which arrives from `from` (--memory-from).
    Arriving {
        runs: crate::storage::memory_runs::MemoryRuns,
        from: PathBuf,
    },
}

/// What `snapshot hold` reads when a snapshot's memory is on this host.
#[derive(Debug)]
struct ImageToHold {
    image: std::fs::File,
    len: u64,
    /// The snapshot's lock, for as long as the image is read: a save with --consume-parent takes
    /// pages out of its parent's image, and they would read as zeros.
    _generation: std::fs::File,
}

/// What `snapshot hold` needs of a snapshot: its generation, its memory, and the disks that arrive
/// with it, which the hold drops from the page cache once they are whole, whatever its memory.
#[derive(Debug)]
struct ToHold {
    of: uuid::Uuid,
    memory: MemoryToHold,
    disks: Vec<crate::storage::arrival::ArrivingDisk>,
    /// Where the snapshot has its disks.
    disk_dir: PathBuf,
}

/// Reads what `snapshot hold` needs of the snapshot `name` in `snapshots`: the memory that arrives
/// from `memory_from`, or without it the memory image that is on this host. The snapshot's lock is
/// held meanwhile, so all of it is of one generation, and that of an image disk that arrives.
async fn snapshot_to_hold(
    snapshots: PathBuf,
    name: &str,
    memory_from: Option<&Path>,
) -> Result<ToHold> {
    validate_snapshot_name(name)?;
    let generation = super::common::acquire_snapshot_dir_lock(&snapshots.join(name), false).await?;
    let (config, _) = SnapshotManager::new(snapshots)
        .load_snapshot_for_restore(name)
        .await
        .context("loading snapshot configuration")?;
    let memory = match memory_from {
        Some(from) => MemoryToHold::Arriving {
            runs: arriving_memory_runs(&config, name, "--memory-from")?,
            from: from.to_path_buf(),
        },
        None => MemoryToHold::Image(image_to_hold(&config, name, generation).await?),
    };
    let _image = match config.metadata.image_disk_path.as_deref() {
        Some(image) => super::podman::lock_incomplete_image_disk(image).await?,
        None => None,
    };
    Ok(ToHold {
        of: config.generation_id,
        memory,
        disks: arriving_disks_of(&config),
        disk_dir: config
            .disk_path
            .parent()
            .context("a disk path has a directory")?
            .to_path_buf(),
    })
}

/// The memory image of the snapshot `name` of `config`, for `snapshot hold` without --memory-from.
/// `generation` is the snapshot's lock, held while the image is read.
async fn image_to_hold(
    config: &crate::storage::SnapshotConfig,
    name: &str,
    generation: std::fs::File,
) -> Result<ImageToHold> {
    let about = &config.metadata;
    crate::storage::disk::ensure_memory_file_present(&config.memory_path, name)?;
    anyhow::ensure!(
        config.kind == crate::storage::SnapshotKind::Full
            && !about.hugepages
            && about.guest.runs_fc_agent(),
        "`snapshot hold` keeps the memory of a whole snapshot on 4 KiB pages whose guest runs \
         fc-agent, and {name} is not one"
    );
    let image = std::fs::File::open(&config.memory_path)
        .with_context(|| format!("opening {}", config.memory_path.display()))?;
    // A server of another snapshot that starts meanwhile leaves its pages in the page cache.
    crate::uffd::mark_in_use(&image)
        .await
        .context("marking the memory image in use")?;
    Ok(ImageToHold {
        image,
        len: u64::from(about.memory_mib) << 20,
        _generation: generation,
    })
}

/// The disks that still arrive for the snapshot of `config`, to drop from the page cache later
/// ([`crate::storage::arrival::open_incomplete_disks`]). Without them only their pages stay, so a
/// failure is logged.
fn arriving_disks_of(
    config: &crate::storage::SnapshotConfig,
) -> Vec<crate::storage::arrival::ArrivingDisk> {
    let image = config.metadata.image_disk_path.as_deref();
    super::snapshot_overlay::root_disk(config)
        .and_then(|disk| crate::storage::arrival::open_incomplete_disks(&disk, image))
        .unwrap_or_else(|error| {
            warn!(error = %format!("{error:#}"), "arrived disks stay in the page cache");
            Vec::new()
        })
}

/// What `waits` gives, or None when `cancel` comes first. `waits` is dropped then, so it only waits
/// for something and leaves nothing half done.
async fn unless_cancelled<T>(
    cancel: &tokio_util::sync::CancellationToken,
    waits: impl std::future::Future<Output = Result<T>>,
) -> Result<Option<T>> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Ok(None),
        done = waits => done.map(Some),
    }
}

/// How often a hold looks whether the snapshot's disk is whole.
const DISK_LOOK_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

/// Keeps a copy of the disk of the snapshot `name` ready for the next VM on its held memory, and
/// makes another when a VM took it, until `cancel`.
async fn keep_a_disk_ready(
    name: &str,
    of: uuid::Uuid,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<()> {
    let owners = crate::reclaim::owner_dir()?;
    let mut ready = crate::storage::vm_disks::ReadyDisk::begin(&paths::data_dir(), &owners, of)?;
    let ended = keep_making(&mut ready, name, of, cancel).await;
    ready.end().await?;
    ended
}

async fn keep_making(
    ready: &mut crate::storage::vm_disks::ReadyDisk,
    name: &str,
    of: uuid::Uuid,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<()> {
    loop {
        let locked = tokio::select! {
            locked = disk_to_copy(name, of) => locked?,
            () = cancel.cancelled() => return Ok(()),
        };
        let Some((source, generation)) = locked else {
            return Ok(());
        };
        if crate::storage::arrival::is_incomplete(&source)? {
            drop(generation);
            while crate::storage::arrival::is_incomplete(&source)? {
                tokio::select! {
                    () = tokio::time::sleep(DISK_LOOK_EVERY) => {}
                    () = cancel.cancelled() => return Ok(()),
                }
            }
            continue;
        }
        let started = std::time::Instant::now();
        // Never left halfway: it would make a file after its record is gone.
        tokio::task::spawn_blocking(ready.copy_of(source))
            .await
            .context("copying the disk")??;
        drop(generation);
        info!(
            snapshot = name,
            duration_ms = started.elapsed().as_millis() as u64,
            "a copy of the disk is ready for the next VM"
        );
        tokio::select! {
            taken = ready.taken() => taken?,
            () = cancel.cancelled() => return Ok(()),
        }
    }
}

/// The disk of the snapshot `name`, and the snapshot's lock: while that is held, the disk is of the
/// generation `of`. None where the store makes subvolume snapshots, which give a VM its disk as
/// fast.
async fn disk_to_copy(name: &str, of: uuid::Uuid) -> Result<Option<(PathBuf, std::fs::File)>> {
    let snapshots = paths::snapshot_dir();
    let generation = super::common::acquire_snapshot_dir_lock(&snapshots.join(name), false).await?;
    let (config, _) = SnapshotManager::new(snapshots)
        .load_snapshot_for_restore(name)
        .await
        .context("loading snapshot configuration")?;
    anyhow::ensure!(
        config.generation_id == of,
        "{name} was made again since its memory is held"
    );
    let in_subvolume = config
        .disk_path
        .parent()
        .is_some_and(crate::storage::disk::is_snapshot_disk_subvolume);
    Ok((!in_subvolume).then_some((config.disk_path, generation)))
}

/// `snapshot hold`: keep a snapshot's memory until SIGTERM or SIGINT.
async fn cmd_snapshot_hold(mut args: crate::cli::SnapshotHoldArgs) -> Result<()> {
    let Some(from) = args.from.take() else {
        let snapshot = args.snapshot.context("no snapshot")?;
        return hold_snapshot(snapshot, args.memory_from, None, false).await;
    };
    let fetched = super::snapshot_remote::fetch(&from, args.fetch_connections, false).await?;
    let held = hold_snapshot(
        fetched.tag(),
        Some(fetched.socket()),
        fetched.written(),
        true,
    )
    .await;
    fetched.end(held).await
}

/// `written` is the write set that the snapshot came with. With `whole_disks` the hold says where
/// the memory is only once the snapshot's disks are whole: the first VM takes one that still
/// arrives, and there is none for the next.
async fn hold_snapshot(
    snapshot: String,
    memory_from: Option<PathBuf>,
    written: Option<String>,
    whole_disks: bool,
) -> Result<()> {
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
        }
        stop.cancel();
    });
    let mut disk = tokio::task::JoinSet::new();
    let held = hold_until(
        &snapshot,
        memory_from.as_deref(),
        written,
        whole_disks,
        &cancel,
        &mut disk,
    )
    .await;
    cancel.cancel();
    // It removes the copy that no VM took.
    disk.join_all().await;
    held
}

/// Give a held snapshot without a list of the pages that its VMs use (`storage::prefault_list`) one
/// of those they write, which its write set knows: `written`, that it came with, or its own. Each
/// VM then has its copies of them before it runs. Without that every copy interrupts all
/// processors, and on 96 arm64 cores no more than 84 VMs started in a second. A list made of a
/// set that no VM of the snapshot recorded is replaced once one has.
///
/// `of` is the generation that is held, of `memory` bytes. A snapshot that replaced it meanwhile gets
/// no list.
async fn list_written_pages(
    snapshots: PathBuf,
    snapshot: &str,
    of: uuid::Uuid,
    memory: u64,
    written: Option<String>,
) -> Result<()> {
    use crate::storage::{prefault_list, write_set};
    let dir = snapshots.join(snapshot);
    let _generation = super::common::acquire_snapshot_dir_lock(&dir, false).await?;
    let now = SnapshotManager::new(snapshots)
        .load_snapshot_with_generation(snapshot)
        .await?;
    if now.0.generation_id != of {
        return Ok(());
    }
    let image = &now.0.memory_path;
    let target = match image.exists() {
        true => Some(write_set::Target::at_restore(
            &dir,
            image,
            &dir.join("config.json"),
        )?),
        false => None,
    };
    let listed = dir.join(prefault_list::FILE).exists();
    // What a VM of this snapshot recorded, else what came with it or what its create gave it.
    let recorded = target.as_ref().and_then(|target| target.recorded());
    if let Some(recorded) = recorded {
        let text = std::fs::read_to_string(recorded)
            .with_context(|| format!("reading {}", recorded.display()))?;
        let pages = write_set::parse(&text)?;
        return match listed {
            true => prefault_list::replace_provisional(&dir, memory, &pages),
            false => prefault_list::install_written(&dir, memory, &pages),
        };
    }
    if listed {
        return Ok(());
    }
    let written = match written {
        None => match &target {
            Some(target) => write_set::parent_set(target)?,
            None => None,
        },
        written => written,
    };
    let Some(written) = written else {
        warn!(
            snapshot,
            "no write set of this snapshot is recorded, so VMs copy the pages they write one by one"
        );
        return Ok(());
    };
    prefault_list::install_provisional(&dir, memory, &write_set::parse(&written)?)
}

async fn hold_until(
    snapshot: &str,
    memory_from: Option<&Path>,
    written: Option<String>,
    whole_disks: bool,
    cancel: &tokio_util::sync::CancellationToken,
    disk: &mut tokio::task::JoinSet<()>,
) -> Result<()> {
    use std::os::fd::AsRawFd;
    let mut keep_a_disk = |of| {
        let (name, cancel) = (snapshot.to_string(), cancel.clone());
        disk.spawn(async move {
            // The memory is what the command is for. Without a ready disk a VM copies it itself.
            if let Err(error) = keep_a_disk_ready(&name, of, &cancel).await {
                warn!(error = %format!("{error:#}"), "no copy of the disk is kept ready");
            }
        });
    };
    let to_hold = snapshot_to_hold(paths::snapshot_dir(), snapshot, memory_from);
    let Some(to_hold) = unless_cancelled(cancel, to_hold).await? else {
        return Ok(());
    };
    let ToHold {
        of,
        memory,
        disks,
        disk_dir,
    } = to_hold;
    // A VM may be asked for long after they are whole, and `snapshot run` drops only those that
    // arrive then.
    crate::storage::arrival::drop_from_cache(disks);
    keep_a_disk(of);
    let held = match memory {
        MemoryToHold::Arriving { runs, from } => {
            let owners = crate::reclaim::owner_dir()?;
            crate::uffd::hold(runs, of, &from, &owners, cancel).await?
        }
        MemoryToHold::Image(image) => {
            let stop = cancel.clone();
            tokio::task::spawn_blocking(move || {
                crate::uffd::hold_image(&image.image, image.len, of, &stop)
            })
            .await
            .context("reading the memory image")??
        }
    };
    let Some(held) = held else {
        return Ok(());
    };
    let memory = held.metadata()?.len();
    let lists = list_written_pages(paths::snapshot_dir(), snapshot, of, memory, written);
    match unless_cancelled(cancel, lists).await {
        Ok(Some(())) => {}
        Ok(None) => return Ok(()),
        Err(error) => {
            warn!(error = %format!("{error:#}"), "VMs copy the pages they write one by one")
        }
    }
    // A fetch that fails ends the hold, and so the wait.
    while whole_disks && !crate::storage::arrival::incomplete_in(&disk_dir)?.is_empty() {
        tokio::select! {
            () = tokio::time::sleep(DISK_LOOK_EVERY) => {}
            () = cancel.cancelled() => return Ok(()),
        }
    }
    let path = format!("/proc/{}/fd/{}", std::process::id(), held.as_raw_fd());
    crate::utils::write_whole_line(
        &mut std::io::stdout(),
        &serde_json::json!({ "memory_base": path }).to_string(),
    )?;
    cancel.cancelled().await;
    Ok(())
}

/// Choose the memory transport for a restore with no serve process.
///
/// `nv2` says whether this restore launches Firecracker with `--enable-nv2`
/// (`RuntimeConfig::effective_firecracker_args`). Unless the caller overrides them, the
/// restore resolves those arguments from the snapshot's recorded kernel profile
/// (`snapshot_restore_runtime_config`), so an NV2 snapshot restores with the flag.
///
/// `map_count` is set when the File backend could take more mappings than `vm.max_map_count`
/// allows (`restore_map_count_shortfall`). Such a restore runs on a copy-mode server instead
/// of failing, so a cache hit restores wherever the cold boot that made the snapshot ran.
///
/// `probe` says this restore is `snapshot create`'s probe (`--write-set-probe`), which
/// restores through a server that tracks its writes. A hugepage or NV2 probe keeps that reason
/// and is refused ([`refuse_write_set_probe_memory`]).
fn direct_restore_memory(
    hugepages: bool,
    nv2: bool,
    forced: bool,
    probe: bool,
    map_count: Option<MapCountShortfall>,
) -> DirectRestoreMemory {
    if hugepages {
        DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Hugepages)
    } else if nv2 {
        DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Nv2)
    } else if probe {
        DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::WriteSetProbe)
    } else if forced {
        DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Forced)
    } else if let Some(shortfall) = map_count {
        DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::MapCount(shortfall))
    } else {
        DirectRestoreMemory::File
    }
}

/// Memory that arrives (`uffd::ArrivingMemory`) goes into 4 KiB pages of a Firecracker that a
/// userfaultfd serves.
fn refuse_arriving_memory(
    cloud_hypervisor: bool,
    hugepages: bool,
    nv2: bool,
    gpus: bool,
) -> Result<()> {
    for (has, what) in [
        (cloud_hypervisor, "a Cloud Hypervisor snapshot"),
        (hugepages, "a VM on huge pages"),
        (nv2, "a VM with nested virtualization"),
        (gpus, "a VM with GPUs"),
    ] {
        anyhow::ensure!(!has, "--memory-from does not restore {what}");
    }
    Ok(())
}

/// How the wait for the restored guest's output channel ended without an error.
#[derive(Debug, PartialEq, Eq)]
enum OutputHandshake {
    /// fc-agent's output channel connected: the exec server is ready.
    Connected,
    /// fcvm was told to stop.
    Cancelled,
    /// The container had exited and the guest did not power off by the power-off watchdog's
    /// deadline, so the watchdog killed the VMM. That is not a clone failure (#998, #1006).
    WatchdogKilled,
}

/// The VMM as the output handshake needs it: whether it has exited, and a kill for the
/// power-off watchdog.
trait HandshakeVmm: super::podman::Killable {
    fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>>;
}

impl HandshakeVmm for dyn crate::hypervisor::Hypervisor {
    fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        crate::hypervisor::Hypervisor::try_wait(self)
    }
}

/// Wait for the restored guest's output channel, which is the final fc-agent
/// rebind handshake before health monitoring may begin.
///
/// A dropped sender, an exited VMM, or a failed liveness query is a restore
/// failure, not a reason to continue. Returning those errors through the
/// caller's shared verification/cleanup path keeps `lifecycle_ready` false.
///
/// The wait has no deadline of its own (a freshly restored guest can be starved for
/// minutes), but it is bounded by the same power-off watchdog as the supervision loop: a
/// container that exits before the handshake completes, in a guest that then wedges in
/// shutdown, would otherwise hold this wait for ever (#1006).
async fn wait_for_restored_output<V: HandshakeVmm + ?Sized>(
    vm_id: &str,
    output_connected_rx: &mut tokio::sync::oneshot::Receiver<()>,
    cancel: &tokio_util::sync::CancellationToken,
    liveness_interval: &mut tokio::time::Interval,
    watchdog: &mut super::podman::PoweroffWatchdog,
    vmm: &mut V,
) -> Result<OutputHandshake> {
    loop {
        tokio::select! {
            result = &mut *output_connected_rx => {
                match result {
                    Ok(()) => {
                        info!(vm_id = %vm_id, "fc-agent output connected, exec server ready");
                        return Ok(OutputHandshake::Connected);
                    }
                    Err(error) => {
                        bail!(
                            "fc-agent output listener ended before the restored guest connected: {error}"
                        );
                    }
                }
            }
            _ = liveness_interval.tick() => {
                match vmm.try_wait() {
                    Ok(Some(status)) => {
                        return Err(anyhow::Error::new(VmmExited(status))
                            .context("VM exited before fc-agent output connected"));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        return Err(error).context(
                            "checking VM liveness before fc-agent output connected"
                        );
                    }
                }
            }
            _ = watchdog.expired() => {
                warn!(
                    vm_id = %vm_id,
                    deadline_s = super::podman::GUEST_POWEROFF_DEADLINE.as_secs(),
                    "the container exited and the guest did not power off before fc-agent's \
                     output connected; killing the VMM"
                );
                watchdog.fire(vmm).context(
                    "killing a VMM whose guest did not power off after the container exited",
                )?;
                return Ok(OutputHandshake::WatchdogKilled);
            }
            _ = cancel.cancelled() => {
                info!(vm_id = %vm_id, "shutdown requested while waiting for fc-agent output");
                return Ok(OutputHandshake::Cancelled);
            }
        }
    }
}

/// The serve's one-line machine-readable ready record.
///
/// Consumers poll serve stdout for exactly this line (external harnesses
/// grepped the human prose banner before this existed), so its fields are a
/// contract: add, never rename or remove.
fn serve_ready_record(
    snapshot: &str,
    serve_pid: u32,
    socket: &std::path::Path,
    uffd_mode: &str,
    prefetch: bool,
    working_set: Option<(u64, u64)>,
) -> serde_json::Value {
    serde_json::json!({
        "status": "serving",
        "snapshot": snapshot,
        "serve_pid": serve_pid,
        "socket": socket.display().to_string(),
        "uffd_mode": uffd_mode,
        "prefetch": prefetch,
        "working_set_pages": working_set.map(|(pages, _)| pages),
        "working_set_bytes": working_set.map(|(_, bytes)| bytes),
    })
}

/// Outcome of the restore-completion gate: the guest acknowledged this exact
/// restore generation (carrying its per-phase timing telemetry), or a
/// shutdown request interrupted the wait.
#[derive(Debug)]
enum RestoreAck {
    Acked { guest_phases: Option<String> },
    Interrupted,
}

/// The clone's one-line machine-readable restored record, printed on stdout
/// after the guest acknowledges the exact restore generation. Same contract
/// rules as the serve record: add fields, never rename or remove them.
///
/// `backend` is the memory transport (`uffd` | `uffd-file` | `uffd-arriving` | `held-base` | `hugepage-prefilled` | `file`), the
/// vocabulary benchmark arms use; `hypervisor` names the VMM, so a
/// cloud-hypervisor file restore is distinguishable from a firecracker one.
/// `ack_ms` is the host-observed clock from the start of the restore call to
/// the guest's ACK. `guest_phases` embeds the agent's telemetry as parsed
/// JSON; an unparseable payload is kept as a raw string rather than dropped,
/// and null means no telemetry arrived, so absence is distinguishable from a
/// parse failure.
fn restored_record(
    name: &str,
    snapshot: &str,
    vm_id: &str,
    backend: &str,
    hypervisor: &str,
    ack_ms: u64,
    guest_phases: Option<&str>,
) -> serde_json::Value {
    let phases = match guest_phases {
        None => serde_json::Value::Null,
        Some(raw) => {
            serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_string()))
        }
    };
    serde_json::json!({
        "status": "restored",
        "name": name,
        "snapshot": snapshot,
        "vm_id": vm_id,
        "backend": backend,
        "hypervisor": hypervisor,
        "ack_ms": ack_ms,
        "guest_phases": phases,
    })
}

/// Wait for fc-agent to acknowledge this exact restore generation.
///
/// This is the single correctness gate shared by ordinary, TTY, and `--exec`
/// restores. Output/TTY connectivity only proves a workload transport exists;
/// this one-shot proves guest cleanup, exec/egress rebind, and the shared
/// Succeeded transition all happened for `expected_epoch`. `vmm_pid`, when known, is the
/// VMM whose threads are logged while the ACK is late.
#[allow(clippy::too_many_arguments)]
async fn wait_for_restore_completion<F>(
    vm_id: &str,
    expected_epoch: &str,
    completion_rx: &mut RestoreCompletionReceiver,
    cancel: &tokio_util::sync::CancellationToken,
    timeout: Duration,
    liveness_interval: &mut tokio::time::Interval,
    vmm_pid: Option<u32>,
    mut try_wait: F,
) -> Result<RestoreAck>
where
    F: FnMut() -> Result<Option<std::process::ExitStatus>>,
{
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let waiting_since = std::time::Instant::now();
    let mut next_sample = ACK_WAIT_SAMPLE_AFTER;
    loop {
        tokio::select! {
            result = &mut *completion_rx => {
                match result {
                    Ok(Ok(guest_phases)) => {
                        // guest_phases is the agent's per-phase restore timing
                        // telemetry (compact JSON), the only host-visible
                        // attribution of the guest's ACK critical path.
                        info!(
                            vm_id = %vm_id,
                            restore_epoch = %expected_epoch,
                            guest_phases = %guest_phases.as_deref().unwrap_or("<none>"),
                            "fc-agent acknowledged exact restore generation"
                        );
                        if guest_nfs_renew_failed(guest_phases.as_deref()) {
                            warn!(
                                vm_id = %vm_id,
                                restore_epoch = %expected_epoch,
                                "the clone's NFS clients kept the snapshot's identity (the renewal \
                                 failed or timed out): files it held across the snapshot share \
                                 their server state with every other clone of it (#1737)"
                            );
                        }
                        return Ok(RestoreAck::Acked { guest_phases });
                    }
                    Ok(Err(error)) => {
                        return Err(error).context(format!(
                            "restore-completion gate rejected guest ACK (phase=listener-result expected_epoch={expected_epoch})"
                        ));
                    }
                    Err(error) => {
                        bail!(
                            "restore-completion gate failed (phase=listener-task expected_epoch={expected_epoch} observed_epoch=<none>): {error}"
                        );
                    }
                }
            }
            _ = &mut deadline => {
                bail!(
                    "restore-completion gate timed out (phase=await-ack expected_epoch={expected_epoch} observed_epoch=<none> timeout={timeout:?})"
                );
            }
            _ = liveness_interval.tick() => {
                match try_wait() {
                    Ok(Some(status)) => {
                        return Err(anyhow::Error::new(VmmExited(status)).context(format!(
                            "VM exited before restore-completion ACK (phase=vmm-liveness expected_epoch={expected_epoch} observed_epoch=<none> status={status})"
                        )));
                    }
                    Ok(None) => {
                        // A guest that has not acknowledged by now is stalled or slow, and
                        // the VMM's threads say which: a vCPU sleeping in
                        // handle_userfault waits on a page fault the memory server has
                        // not served (#1148), one that is running is executing.
                        let waited = waiting_since.elapsed();
                        if let (Some(pid), true) = (vmm_pid, waited >= next_sample) {
                            next_sample = waited + ACK_WAIT_SAMPLE_EVERY;
                            info!(
                                vm_id = %vm_id,
                                restore_epoch = %expected_epoch,
                                waited_ms = waited.as_millis() as u64,
                                vmm_threads = %crate::utils::thread_sample(pid),
                                "no restore ACK yet; the VMM's threads"
                            );
                        }
                    }
                    Err(error) => {
                        return Err(error).context(format!(
                            "checking VM liveness before restore-completion ACK (phase=vmm-liveness expected_epoch={expected_epoch} observed_epoch=<none>)"
                        ));
                    }
                }
            }
            _ = cancel.cancelled() => {
                info!(
                    vm_id = %vm_id,
                    restore_epoch = %expected_epoch,
                    "shutdown requested while waiting for restore-completion ACK"
                );
                return Ok(RestoreAck::Interrupted);
            }
        }
    }
}

/// Load the VM state targeted by `snapshot create` (selected via --name or --pid).
///
/// The state file is updated concurrently by the VM-owning process (health monitor,
/// startup snapshot), so callers re-read it whenever they need a current copy instead
/// of reusing an earlier read.
async fn load_snapshot_create_target(
    state_manager: &StateManager,
    args: &SnapshotCreateArgs,
) -> Result<VmState> {
    if let Some(name) = &args.name {
        state_manager.load_state_by_name(name).await
    } else if let Some(pid) = args.pid {
        state_manager.load_state_by_pid(pid).await
    } else {
        anyhow::bail!("Either --name or --pid must be specified");
    }
}

/// A snapshot directory's working-set store, and the length of its memory image.
pub(crate) fn open_snapshot_working_set(
    snapshot_dir: &Path,
) -> Result<(crate::uffd::WorkingSetStore, u64)> {
    open_working_set_with(snapshot_dir, crate::uffd::WorkingSetStore::open)
}

/// [`open_snapshot_working_set`] of a snapshot whose generation lock the caller holds
/// exclusively.
fn open_held_snapshot_working_set(
    snapshot_dir: &Path,
) -> Result<(crate::uffd::WorkingSetStore, u64)> {
    open_working_set_with(
        snapshot_dir,
        crate::uffd::WorkingSetStore::open_held_generation,
    )
}

fn open_working_set_with(
    snapshot_dir: &Path,
    open: impl FnOnce(
        &Path,
        u64,
        &Path,
        &Path,
        &crate::uffd::WorkingSetKey,
    ) -> Result<crate::uffd::WorkingSetStore>,
) -> Result<(crate::uffd::WorkingSetStore, u64)> {
    let memory = snapshot_dir.join("memory.bin");
    let mem_len = std::fs::metadata(&memory)
        .with_context(|| format!("reading the size of {}", memory.display()))?
        .len();
    let store = open(
        &memory,
        mem_len,
        &snapshot_dir.join("config.json"),
        &super::common::snapshot_sibling(snapshot_dir, "lock"),
        &crate::uffd::WorkingSetKey::UNKEYED,
    )?;
    Ok((store, mem_len))
}

/// `--inherit-working-set`: write `parent`'s recorded working set as the recorded working set
/// of the snapshot at `child_dir`, replacing any. Returns the pages and bytes inherited,
/// `(0, 0)` when the parent recorded none.
///
/// The create calls this while it still holds the child's generation lock exclusively, so
/// it takes no generation lock itself: see
/// [`crate::uffd::WorkingSetStore::seed_held_generation`].
fn inherit_working_set(
    parent: &crate::uffd::WorkingSetStore,
    parent_len: u64,
    child_dir: &Path,
) -> Result<(u64, u64)> {
    let inherited = parent.to_prefetch();
    if inherited.is_empty() {
        return Ok((0, 0));
    }
    let memory = child_dir.join("memory.bin");
    let child_len = std::fs::metadata(&memory)
        .with_context(|| format!("reading the size of {}", memory.display()))?
        .len();
    anyhow::ensure!(
        child_len == parent_len,
        "the new memory image is {child_len} bytes and the parent's is {parent_len}, \
         so the parent's offsets do not name the same guest pages"
    );
    crate::uffd::WorkingSetStore::seed_held_generation(
        &memory,
        child_len,
        &child_dir.join("config.json"),
        &inherited,
    )?;
    Ok((inherited.len(), inherited.bytes()))
}

/// A parent generation's write set (`storage::write_set`): its own set, else its provisional
/// one, with the length of its memory image.
pub(crate) struct ParentWriteSet {
    text: String,
    image_len: u64,
}

/// Reads the write set of the parent generation in `parent_dir`, for
/// [`give_parent_write_set`]. Called by a create while it holds the parent's generation lock
/// and before the new generation is published: a create into the tag its VM was restored
/// from replaces its parent, and the parent's set goes with the replaced generation. None
/// when the parent has no set or it cannot be read; the new generation then starts without
/// one.
pub(crate) fn read_parent_write_set(
    parent_dir: &Path,
    snapshot_name: &str,
) -> Option<ParentWriteSet> {
    let read = (|| -> Result<Option<ParentWriteSet>> {
        let config_path = parent_dir.join("config.json");
        let config: crate::storage::snapshot::SnapshotConfig = serde_json::from_slice(
            &std::fs::read(&config_path)
                .with_context(|| format!("reading {}", config_path.display()))?,
        )
        .with_context(|| format!("parsing {}", config_path.display()))?;
        let parent = crate::storage::write_set::Target::at_restore(
            parent_dir,
            &config.memory_path,
            &config_path,
        )?;
        let Some(text) = crate::storage::write_set::parent_set(&parent)? else {
            return Ok(None);
        };
        Ok(Some(ParentWriteSet {
            text,
            image_len: crate::storage::write_set::image_len(&parent)?,
        }))
    })();
    match read {
        Ok(Some(set)) => Some(set),
        Ok(None) => {
            debug!(snapshot = %snapshot_name, "the parent snapshot has no write set");
            None
        }
        Err(error) => {
            warn!(
                snapshot = %snapshot_name,
                error = %format!("{error:#}"),
                "could not read the parent snapshot's write set; the new snapshot starts without one"
            );
            None
        }
    }
}

/// Gives the new generation in `snapshot_dir`, whose memory image is `memory`, its parent
/// generation's write set (`parent`, read by [`read_parent_write_set`]) as a provisional set.
/// Called by a create while it still holds the new generation's lock exclusively, so the new
/// generation's first restore finds it. Not a flag: a set is a hint whose cost is bounded,
/// and the new generation's first clone records its own in its place. Any failure leaves the
/// new generation without a set, as before. Returns whether it gave one.
pub(crate) fn give_parent_write_set(
    parent: Option<&ParentWriteSet>,
    snapshot_dir: &Path,
    memory: &Path,
    snapshot_name: &str,
) -> bool {
    let Some(parent) = parent else {
        return false;
    };
    let given = (|| -> Result<usize> {
        let child = crate::storage::write_set::Target::at_restore(
            snapshot_dir,
            memory,
            &snapshot_dir.join("config.json"),
        )?;
        crate::storage::write_set::inherit(&parent.text, parent.image_len, &child)
    })();
    match given {
        Ok(ranges) => {
            info!(
                snapshot = %snapshot_name,
                ranges,
                "gave the snapshot its parent's write set until its first clone records its own"
            );
            true
        }
        Err(error) => {
            warn!(
                snapshot = %snapshot_name,
                error = %format!("{error:#}"),
                "the new snapshot starts without a write set"
            );
            false
        }
    }
}

/// How long `snapshot create --stop` waits for the VM's fcvm to exit after SIGTERM before
/// it sends SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(30);

/// Sends SIGTERM to the watched process when dropped while armed: `--stop`'s source is
/// stopped also when the create unwinds.
struct StopOnDrop<'a> {
    watch: &'a crate::utils::ProcessWatch,
    armed: bool,
}

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.watch.signal(libc::SIGTERM);
        }
    }
}

/// `--full` asks for a memory file of the snapshot's own, and `--memory-dir --consume-parent`
/// for the parent's.
fn refuse_a_whole_file_over_the_parents(args: &SnapshotCreateArgs) -> Result<()> {
    anyhow::ensure!(
        !(args.full && args.consume_parent && args.memory_dir.is_some()),
        "--full writes a new memory file, and --consume-parent with --memory-dir writes over the \
         parent's: give one of --full and --memory-dir"
    );
    Ok(())
}

/// `snapshot create --stop`: the snapshot with the source left paused, then the source's
/// fcvm stopped, also when the snapshot failed, unless a signal interrupted it in time
/// (`super::interrupt`). The fcvm process is pinned with a pidfd before the snapshot, so the
/// signals reach that process and never one that reused its PID.
async fn cmd_snapshot_create_and_stop(mut args: SnapshotCreateArgs) -> Result<()> {
    args.stop = true;
    refuse_a_whole_file_over_the_parents(&args)?;
    let state_manager = StateManager::new(paths::state_dir());
    let vm_state = load_snapshot_create_target(&state_manager, &args)
        .await
        .context("loading VM state")?;
    let pid = vm_state
        .pid
        .context("the VM's state names no fcvm process to stop")?;
    anyhow::ensure!(
        crate::state::owner_is_live(&vm_state),
        "the VM's fcvm process {pid} is not running"
    );
    if args.moves {
        // Asked before anything touches the VM, which is then left running.
        crate::commands::proxy::require_movable(&vm_state.config)?;
    }
    let mut watch = crate::utils::ProcessWatch::open(pid)?
        .with_context(|| format!("the VM's fcvm process {pid} exited"))?;
    anyhow::ensure!(
        vm_state.pid_start_time.is_none()
            || crate::utils::process_start_time(pid) == vm_state.pid_start_time,
        "PID {pid} is no longer the VM's fcvm process"
    );
    // A clone whose restore is not acknowledged is refused here, before the guard: nothing
    // has touched it, so it is left running and not stopped. `cmd_snapshot_create` makes
    // the same check again; a VM acknowledged here passes that one without waiting.
    let vm_state = super::common::await_restore_acknowledged(
        &state_manager,
        vm_state,
        Duration::from_secs(args.await_restore),
    )
    .await?;
    // The same for a parent that cannot be consumed: the VM is left running. The create asks
    // again once it holds the parent's generation lock.
    let mut consumed_parent = None;
    if args.consume_parent && args.memory_dir.is_some() {
        // A parent that cannot be taken over is left alone and a whole new file is written, so
        // there is nothing to refuse.
        if let Some(parent) = &vm_state.config.snapshot_name {
            validate_snapshot_name(parent).context("invalid parent snapshot name in VM state")?;
            consumed_parent = Some((parent.clone(), paths::snapshot_dir().join(parent)));
        }
    } else if args.consume_parent {
        let parent = vm_state.config.snapshot_name.as_deref().context(
            "--consume-parent: the VM has no parent snapshot (a create that fails forgets it)",
        )?;
        validate_snapshot_name(parent).context("invalid parent snapshot name in VM state")?;
        let dir = paths::snapshot_dir().join(parent);
        refuse_a_clone_of_a_separate_serve(vm_state.config.serve_pid, parent)?;
        // Asked here, a VM whose memory file cannot be completed from the parent's is left
        // running.
        ensure_vm_parent_can_be_consumed(&vm_state, &dir).await?;
        ensure_sole_reader(pid, &dir).await?;
        consumed_parent = Some((parent.to_string(), dir));
    }
    // From here the VM may be paused, so it is stopped on every way out but an interrupt that
    // gave it back (`super::interrupt`), a panic included
    // (a print to a closed stdout panics while the source is still paused).
    let guard = StopOnDrop {
        watch: &watch,
        armed: true,
    };
    args.expect_vm_id = Some(vm_state.vm_id.clone());
    let moves = args.moves;
    let created = cmd_snapshot_create(args).await;
    let created = match &consumed_parent {
        Some((name, dir)) if crate::storage::consume::ensure_not_consumed(name, dir).is_err() => {
            created.with_context(|| {
                format!(
                    "--consume-parent: the snapshot was not made, and its parent '{name}' cannot be \
                     restored either, because its memory was given back or written over"
                )
            })
        }
        _ => created,
    };
    let unmoved = moves && crate::proxy::is_unsettled(&vm_state.vm_id);
    if runs_on(&created, unmoved, consumed_parent.is_some()) {
        match let_it_run_on(&state_manager, &vm_state).await {
            Ok(()) => {
                let mut guard = guard;
                guard.armed = false;
                return created.context("the VM did not move, and runs on here");
            }
            Err(error) => warn!(pid, error = %format!("{error:#}"), "the VM cannot run on"),
        }
    }
    let mut guard = guard;
    guard.armed = false;
    drop(guard);
    if matches!(&created, Err(error) if error.is::<super::snapshot_overlay::Untouched>()
        || error.is::<super::interrupt::StillRuns>())
    {
        return created;
    }
    let started = std::time::Instant::now();
    if let Err(e) = watch.signal(libc::SIGTERM) {
        if e.raw_os_error() != Some(libc::ESRCH) {
            return created.and(Err(e).context("sending SIGTERM to the VM's fcvm"));
        }
    }
    let killed = tokio::time::timeout(STOP_GRACE, watch.exited())
        .await
        .is_err();
    if killed {
        warn!(
            pid,
            grace_secs = STOP_GRACE.as_secs(),
            "the VM's fcvm did not exit after SIGTERM; sending SIGKILL"
        );
        let _ = watch.signal(libc::SIGKILL);
        watch.exited().await;
    }
    let stop_ms = started.elapsed().as_secs_f64() * 1000.0;
    info!(
        pid,
        stop_ms = (stop_ms * 10.0).round() / 10.0,
        killed,
        "stopped the VM after its snapshot"
    );
    if created.is_ok() {
        println!("VM stopped in {stop_ms:.0} ms (fcvm process {pid} exited).");
    }
    created
}

/// Whether a VM of `--stop` runs on after `created`: when its `--move` failed and nothing has
/// moved. Not with `--consume-parent`, whose save gives the memory file back that the VM maps. Its
/// parent's directory cannot say afterwards how far that got, because the parent's lock is free by
/// then and another command may have removed or replaced it.
fn runs_on(created: &Result<()>, unmoved: bool, consumes_parent: bool) -> bool {
    let gave_up = matches!(created, Err(error) if !error.is::<super::interrupt::StillRuns>());
    gave_up && unmoved && !consumes_parent
}

/// After a `--move` whose snapshot was not made: resume the VM, which may be paused, and open its
/// network again. Its connections are as they were, and their other ends have only waited.
async fn let_it_run_on(state_manager: &StateManager, vm_state: &VmState) -> Result<()> {
    let _vm_lock = super::common::acquire_vm_snapshot_lock_for_create(
        &vm_state.vm_runtime_dir(),
        state_manager,
        &vm_state.vm_id,
        super::common::RESTORE_PUBLICATION_LIMIT,
    )
    .await?;
    let vsock_socket_path = super::common::recorded_vsock_socket_path(vm_state)?;
    crate::firecracker::FirecrackerClient::new(vm_state.vm_runtime_dir().join("firecracker.sock"))?
        .patch_vm_state(crate::firecracker::api::VmState {
            state: "Resumed".to_string(),
        })
        .await
        .context("resuming the VM")?;
    super::common::resume_paused_source(vsock_socket_path, &vm_state.vm_id).await
}

/// Create snapshot from running VM
async fn cmd_snapshot_create(args: SnapshotCreateArgs) -> Result<()> {
    use super::common::VSOCK_VOLUME_PORT_BASE;
    use crate::storage::snapshot::{SnapshotType, SnapshotVolumeConfig};

    // Determine which VM to snapshot
    let state_manager = StateManager::new(paths::state_dir());

    if let Some(name) = &args.name {
        info!("Creating snapshot from VM: {}", name);
    } else if let Some(pid) = args.pid {
        info!("Creating snapshot from VM with PID: {}", pid);
    }
    let vm_state = load_snapshot_create_target(&state_manager, &args)
        .await
        .context("loading VM state")?;
    if let Some(pinned) = &args.expect_vm_id {
        anyhow::ensure!(
            &vm_state.vm_id == pinned,
            "the selector now names VM {}, not the VM {pinned} that --stop pinned",
            vm_state.vm_id
        );
    }
    // A clone whose restore is not acknowledged is refused here, before any lock is waited
    // for, or waited for when --await-restore says so. Checked again below on the state the
    // create acts on.
    let vm_state = super::common::await_restore_acknowledged(
        &state_manager,
        vm_state,
        Duration::from_secs(args.await_restore),
    )
    .await?;

    // Fail fast: the disk-only capture path (freeze -> reflink -> unfreeze, no
    // memory dump) is dispatched below when args.disk_only is set.

    ensure_gpu_snapshot_mode(&vm_state.config.gpus, args.disk_only, args.gpu_warm)?;
    ensure_raw_snapshot_supported(&vm_state, &args)?;
    if args.memory_dir.is_some() {
        anyhow::ensure!(
            matches!(
                vm_state.config.hypervisor,
                crate::hypervisor::Backend::Firecracker
            ),
            "--memory-dir needs a Firecracker VM"
        );
    }
    if args.copy_ahead {
        anyhow::ensure!(
            matches!(
                vm_state.config.hypervisor,
                crate::hypervisor::Backend::Firecracker
            ),
            "--copy-ahead needs a Firecracker VM"
        );
    }
    if args.gpu_warm {
        anyhow::ensure!(
            matches!(
                vm_state.config.hypervisor,
                crate::hypervisor::Backend::Firecracker
            ),
            "--gpu-warm needs a Firecracker VM: fcvm attaches GPUs only to Firecracker"
        );
    }

    // Block snapshots when VM has read-write extra disks
    let rw_disks: Vec<_> = vm_state
        .config
        .extra_disks
        .iter()
        .filter(|d| !d.read_only)
        .collect();
    if !rw_disks.is_empty() {
        anyhow::bail!(
            "Cannot create snapshot: VM has {} read-write extra disk(s). \
             Use :ro suffix for disks that should be included in snapshots.",
            rw_disks.len()
        );
    }

    let snapshot_name = args.tag.clone().unwrap_or_else(|| {
        vm_state
            .name
            .clone()
            .unwrap_or_else(|| truncate_id(&vm_state.vm_id, 8).to_string())
    });
    crate::storage::validate_new_snapshot_name(&snapshot_name)?;

    // Connect to running VM
    let socket_path = vm_state.vm_runtime_dir().join("firecracker.sock");

    // Check if socket exists
    if !socket_path.exists() {
        anyhow::bail!(
            "VM socket not found - VM may not be running: {}",
            socket_path.display()
        );
    }

    // Check VM disk exists
    let vm_disk_path = vm_state.vm_disk_dir().join("disks/rootfs.raw");
    if !vm_disk_path.exists() {
        anyhow::bail!("VM disk not found at {}", vm_disk_path.display());
    }
    let image_disk = vm_state.config.image_disk_path.as_deref();
    super::common::ensure_the_vms_disks_are_whole(&vm_disk_path, image_disk)?;
    // An overlay is on a snapshot with memory and disks of its own.
    let parent_of = |vm: &VmState| -> (Option<String>, Option<uuid::Uuid>) {
        let config = &vm.config;
        if args.overlay {
            let (name, generation) = config.whole_snapshot().unzip();
            return (name.map(String::from), generation.flatten());
        }
        (config.snapshot_name.clone(), config.snapshot_generation)
    };
    let (parent_name, _) = parent_of(&vm_state);
    // The list beside an overlay's memory is its own, and it has no memory file either.
    if let Some(parent) = &parent_name {
        let memory = paths::snapshot_dir().join(parent).join("memory.bin");
        anyhow::ensure!(
            crate::storage::memory_runs::beside(&memory).is_none(),
            "the VM runs on memory that is not in the snapshot {parent} on this host (--memory-from \
             or --memory-base), and a snapshot of such a VM is not supported"
        );
    }

    // Control clients are created where they are used, on the same socket path: a
    // Firecracker VM's for a disk-only capture's balloon read and for the memory
    // snapshot, Cloud Hypervisor's for its memory snapshot. The disk-only capture
    // itself quiesces the guest over vsock.

    let snapshot_dir = paths::snapshot_dir().join(&snapshot_name);

    // Parse volume configs from VM state (format: HOST:GUEST[:ro])
    let volume_configs: Vec<SnapshotVolumeConfig> = vm_state
        .config
        .volumes
        .iter()
        .enumerate()
        .filter_map(|(idx, spec)| {
            let parts: Vec<&str> = spec.split(':').collect();
            if parts.len() >= 2 {
                Some(SnapshotVolumeConfig {
                    host_path: PathBuf::from(parts[0]),
                    guest_path: parts[1].to_string(),
                    read_only: parts.get(2).map(|s| *s == "ro").unwrap_or(false),
                    vsock_port: VSOCK_VOLUME_PORT_BASE + idx as u32,
                    portable: vm_state.config.portable_volumes,
                })
            } else {
                warn!("Invalid volume spec in VM state: {}", spec);
                None
            }
        })
        .collect();

    let extra_disk_configs = super::common::extra_disks_to_snapshot(&vm_state);

    // The VM's Firecracker process, found through its API socket, so the snapshot
    // records the executable it runs even when the VM's state names none.
    let firecracker_pid = super::common::api_socket_peer_pid(&socket_path).await;

    // Build snapshot config from VmState (single source of truth)
    let mut snapshot_config = super::common::build_snapshot_config(
        &vm_state,
        &snapshot_name,
        SnapshotType::User,
        &snapshot_dir,
        volume_configs,
        extra_disk_configs,
        firecracker_pid,
    )?;
    if args.disk_only {
        snapshot_config.kind = crate::storage::SnapshotKind::DiskOnly;
    }
    if args.moves {
        snapshot_config.metadata.network_config.proxy = vm_state.config.network.proxy.clone();
    }
    if args.gpu_warm {
        snapshot_config.metadata.parked_gpus = vm_state.config.gpus.len();
    }

    // Snapshot generation locks are acquired BEFORE the per-VM lock. The target is held
    // exclusive through its atomic replacement, and a distinct diff parent is held shared
    // through the base copy/merge. Both locks are acquired in canonical path order so two
    // creates with inverse target/parent relationships cannot deadlock.
    crate::paths::ensure_dir_async(paths::snapshot_dir())
        .await
        .context("creating snapshot directory")?;
    let mut expected_parent_name = parent_name;
    let mut lineage_retries = 0;
    let (_generation_locks, _vm_lock, parent_dir, vsock_socket_path, locked_state) = loop {
        if let Some(name) = expected_parent_name.as_deref() {
            validate_snapshot_name(name).context("invalid parent snapshot name in VM state")?;
        }
        let expected_parent_dir = expected_parent_name
            .as_ref()
            .map(|name| paths::snapshot_dir().join(name));
        let generation_locks = super::common::acquire_snapshot_create_generation_locks(
            &snapshot_dir,
            expected_parent_dir.as_deref(),
            match (args.consume_parent, args.memory_dir.is_some()) {
                (true, false) => super::common::ParentLock::Exclusive,
                // A parent that cannot be taken over, such as the shared snapshot that many VMs
                // are made from, is not held from the others.
                (true, true)
                    if expected_parent_dir
                        .as_deref()
                        .is_some_and(memory_is_elsewhere) =>
                {
                    super::common::ParentLock::ExclusiveIfFree
                }
                _ => super::common::ParentLock::Shared,
            },
        )
        .await?;
        failpoint::hit_async("snapshot.create.locked").await;

        // Serialize dirty-bitmap resets, then re-read both the selected VM identity and its
        // lineage. The selector may now resolve to a replacement VM, or a snapshot that won
        // the VM lock first may have advanced snapshot_name while we acquired generation
        // locks. Neither stale observation is safe to use.
        let vm_lock = super::common::acquire_vm_snapshot_lock_for_create(
            &vm_state.vm_runtime_dir(),
            &state_manager,
            &vm_state.vm_id,
            super::common::RESTORE_PUBLICATION_LIMIT,
        )
        .await?;
        let fresh_state = load_snapshot_create_target(&state_manager, &args)
            .await
            .context("re-reading VM state under lock")?;
        super::common::validate_snapshot_vm_identity(&vm_state, &fresh_state)?;
        // The state of the process this create is about to snapshot: nothing below
        // reaches its guest or its VMM unless its restore, if it had one, was acknowledged.
        super::common::ensure_restore_acknowledged(&fresh_state)?;
        let (parent_name, generation) = parent_of(&fresh_state);
        if let Some(name) = parent_name.as_deref() {
            validate_snapshot_name(name).context("invalid parent snapshot name in VM state")?;
        }
        if parent_name != expected_parent_name {
            record_snapshot_lineage_retry(&mut lineage_retries)?;
            info!(
                vm_id = %vm_state.vm_id,
                retry = lineage_retries,
                retry_limit = SNAPSHOT_LINEAGE_RETRY_LIMIT,
                expected_parent = ?expected_parent_name,
                current_parent = ?parent_name,
                "snapshot lineage advanced while acquiring locks; retrying"
            );
            expected_parent_name = parent_name;
            drop(vm_lock);
            drop(generation_locks);
            continue;
        }

        // A raw guest has no vsock and no fc-agent to reach over one.
        let vsock_socket_path = if fresh_state.config.guest.runs_fc_agent() {
            Some(super::common::recorded_vsock_socket_path(&fresh_state)?.to_path_buf())
        } else {
            None
        };
        break (
            generation_locks,
            vm_lock,
            // A disk-only snapshot has no use for a parent.
            expected_parent_dir.filter(|dir| {
                args.disk_only || super::common::parent_generation_matches(dir, generation)
            }),
            vsock_socket_path,
            fresh_state,
        );
    };

    // Before the VM's parent is forgotten below, so that a refusal leaves everything as it was.
    // `Untouched` keeps --stop from stopping a VM that was not saved.
    if args.copy_ahead {
        let client = crate::firecracker::FirecrackerClient::new(socket_path.clone())?;
        super::common::ensure_can_copy_ahead(&client, vm_state.confinement.is_some())
            .await
            .context(super::snapshot_overlay::Untouched)?;
    }

    // --consume-parent: nothing but this VM reads the parent's memory file, and with its
    // generation lock held exclusively nothing else can begin to. What the new snapshot
    // inherits is read now, because it is bound to the file as it is.
    let taken_over = args.consume_parent && args.memory_dir.is_some();
    let (sole_reader_proof, consumed_set) = if taken_over {
        let sole = parent_to_take_over(
            &vm_state,
            parent_dir.as_deref(),
            _generation_locks.parent_is_exclusive(),
        );
        if let Err(error) = &sole {
            info!(
                snapshot = %snapshot_name,
                reason = %format!("{error:#}"),
                "not saving over the parent's memory file; writing a whole new one"
            );
        }
        (sole.ok(), None)
    } else if args.consume_parent {
        let parent = parent_dir
            .as_deref()
            .filter(|parent| *parent != snapshot_dir.as_path())
            .context("--consume-parent: the VM has no parent snapshot of another name")?;
        let pid = vm_state
            .pid
            .context("the VM's state names no fcvm process")?;
        let sole = sole_reader(pid, parent)?;
        let set = args
            .inherit_working_set
            .then(|| open_held_snapshot_working_set(parent));
        (Some(sole), set)
    } else {
        (None, None)
    };

    if args.overlay {
        use super::snapshot_overlay::{ensure_parent, Untouched};
        ensure_parent(&locked_state, parent_dir.as_deref(), &snapshot_dir)
            .await
            .context(Untouched)?;
    }

    // The parent generation's write set, read now, while this create pins that generation:
    // a create into the tag its VM was restored from replaces its parent when it publishes.
    let parent_write_set = parent_dir
        .as_deref()
        .filter(|_| !args.disk_only)
        .and_then(|parent| read_parent_write_set(parent, &snapshot_name));

    // A warm GPU snapshot that was published although the source did not get its GPUs
    // back. Returned only after the snapshot is recorded as the VM's diff parent: the VMM
    // reset its dirty pages against this snapshot, so a later diff on the older parent
    // would miss every page written in between.
    let mut gpu_recovery_failure: Option<anyhow::Error> = None;
    let published_memory = if args.disk_only {
        // Disk-only: no vCPU pause, no memory dump — fsfreeze the guest over the
        // exec vsock, reflink the disk, unfreeze. Cold-boot clones run from it.
        // Cold-boot clones can't re-attach extra disks yet, so a capture WITH them
        // would only produce snapshots that `snapshot run` then rejects — fail at
        // capture time instead, where the user can act on it.
        if !vm_state.config.extra_disks.is_empty() {
            bail!(
                "--disk-only does not support VMs with extra disks yet ({} attached); \
                 cold-boot clones cannot re-attach them",
                vm_state.config.extra_disks.len()
            );
        }
        // A disk-only capture has no pause and no save to read the balloon next to
        // (a memory snapshot reads it inside `create_snapshot_core`). The record its
        // cold-boot clones attach is read here from the VMM, under the per-VM
        // snapshot lock: the target can be changed on the API socket after boot and
        // nothing writes that to the VM's state. Cloud Hypervisor has no call to
        // ask, so its snapshots copy the state.
        if matches!(
            vm_state.config.hypervisor,
            crate::hypervisor::Backend::Firecracker
        ) {
            let device = crate::firecracker::FirecrackerClient::new(socket_path.clone())?
                .balloon_device()
                .await
                .context("reading the VM's balloon device")?;
            snapshot_config.metadata.record_balloon(device);
        }
        super::common::create_disk_only_snapshot_core(
            snapshot_config.clone(),
            &vm_disk_path,
            fc_agent_vsock(&vsock_socket_path)?,
            &socket_path,
            vm_state.config.hypervisor.into(),
            &_vm_lock,
        )
        .await?;
        None
    } else {
        // The VM's own fcvm process holds its volumes' inode tables; without them every inode
        // the guest held at the snapshot answers EBADF or EIO in a clone (#1684). Every
        // backend's creator takes the same hook.
        let has_volumes = !snapshot_config.metadata.volumes.is_empty();
        let table_vsock = vsock_socket_path.clone();
        let fetch_tables = move || -> Result<super::common::ExtraFilesReader> {
            let captured =
                crate::volume::capture_remote_inode_tables(fc_agent_vsock(&table_vsock)?)?;
            Ok(Box::new(move || captured.read()))
        };
        let inode_tables: super::common::SnapshotExtraFiles<'_> = if has_volumes {
            Some(&fetch_tables)
        } else {
            None
        };
        // The save consumes the VM's dirty-page bitmap, so from here on the recorded parent no
        // longer describes what a diff over it would need: a create that fails after the save
        // would leave a parent whose diff misses every page dirtied before it. The parent is
        // cleared before the save, and the create stops if that write fails; the snapshot is
        // recorded as the parent only once it is published. This create's diff base was read
        // above, under the VM lock it still holds.
        // An overlay consumes nothing and is no base of a diff, so it leaves the parent.
        if !args.overlay
            && record_diff_parent(&state_manager, &vm_state.vm_id, None)
                .await
                .context("clearing the VM's diff parent before the snapshot")?
                .is_none()
        {
            warn!(vm_id = %vm_state.vm_id, "VM state file no longer exists; diff parent not cleared");
        }
        let interrupt = args.stop.then(super::interrupt::Interrupt::default);
        // Memory snapshot: drive the VM's actual control plane. Both backends listen on
        // the same `firecracker.sock` path; the client type + snapshot mechanism differ.
        match vm_state.config.hypervisor {
            crate::hypervisor::Backend::Firecracker => {
                use crate::firecracker::FirecrackerClient;
                let vsock_socket_path = fc_agent_vsock(&vsock_socket_path)?;
                let client = FirecrackerClient::new(socket_path.clone())?;
                let departure = match args.moves {
                    true => {
                        let vmm = super::common::api_socket_peer_pid(&socket_path).await;
                        Some(crate::proxy::Departure::prepare(
                            &vm_state.vm_id,
                            vm_state
                                .pid
                                .context("the VM's state names no fcvm process")?,
                            vmm.context("finding the VM's Firecracker")?,
                        )?)
                    }
                    false => None,
                };
                let core = |lent_guard: Option<super::snapshot_guard::SourceGuard>| {
                    super::common::create_snapshot_core(
                        &client,
                        snapshot_config.clone(),
                        &vm_disk_path,
                        vsock_socket_path,
                        parent_memory(parent_dir.as_deref(), &args, sole_reader_proof.is_some()),
                        vm_state.confinement.is_some(),
                        inode_tables,
                        if args.stop {
                            super::common::SnapshotSourceDisposition::LeavePaused
                        } else {
                            super::common::SnapshotSourceDisposition::Resume
                        },
                        args.memory_dir.as_deref(),
                        args.copy_ahead,
                        &_vm_lock,
                        lent_guard,
                        match args.moves {
                            true => super::common::SourceGuest::Moving,
                            false => super::common::SourceGuest::InUse,
                        },
                        departure,
                        interrupt.as_ref(),
                    )
                };
                if args.gpu_warm {
                    let devices =
                        crate::firecracker::api::DevicePassthrough::for_gpus(&vm_state.config.gpus)
                            .unwrap_or_default();
                    anyhow::ensure!(
                        devices.len() <= super::snapshot_guard::MAX_GUARDED_GPUS,
                        "--gpu-warm guards at most {} GPUs; the VM has {}",
                        super::snapshot_guard::MAX_GUARDED_GPUS,
                        devices.len()
                    );
                    // One guard for the whole create, before the park: if this process is
                    // killed with the GPUs parked or detached, its undo gives them back
                    // after the resume and reopen (#1939). A source left paused has
                    // nothing to resume into, so it gets none.
                    // Names this create's park to the guest, so the guard's unpark can
                    // cancel a park that has yet to begin (#2330).
                    let create_token = uuid::Uuid::new_v4().simple().to_string();
                    let guard = if args.stop {
                        None
                    } else {
                        Some(super::snapshot_guard::SourceGuard::spawn(
                            &super::snapshot_guard::GuardTarget {
                                hypervisor: crate::cli::Hypervisor::Firecracker,
                                api_socket: client.socket_path(),
                                vsock_socket: Some(vsock_socket_path),
                                vm_id: &vm_state.vm_id,
                                snapshot: &snapshot_config.name,
                                resume_timeout: std::time::Duration::from_secs(
                                    super::common::snapshot_timeout_secs(
                                        snapshot_config.metadata.memory_mib,
                                    ),
                                ),
                                create_token: Some(&create_token),
                            },
                            &_vm_lock,
                        )?)
                    };
                    let mut steps = FirecrackerWarmGpu {
                        client: &client,
                        vsock_socket: vsock_socket_path,
                        vm_id: &vm_state.vm_id,
                        core: Some(core),
                        guard,
                        create_token: &create_token,
                        timings: Vec::new(),
                    };
                    let warm = crate::gpu::warm_gpu_snapshot(&mut steps, &devices).await;
                    // Every GPU step has run or been given up on: the guard stands down.
                    // The lent guard's core only reported its reopen, so this is the one
                    // check that the guard started: a create it did not guard fails.
                    let guard_result = match steps.guard.take() {
                        Some(guard) => guard.disarm().await,
                        None => Ok(()),
                    };
                    let warm = match (warm, guard_result) {
                        (warm, Ok(())) => warm,
                        // Published and Firecracker's dirty bitmap is reset: keep the
                        // snapshot, so it is recorded as the VM's diff parent, and report
                        // the guard beside the recovery failure afterwards.
                        (Ok(mut warm), Err(guard_error)) => {
                            let guard_failure = format!(
                                "the warm snapshot's source guard did not stand down: {guard_error:#}"
                            );
                            warm.recovery = Some(match warm.recovery.take() {
                                Some(recovery) => recovery.context(guard_failure),
                                None => anyhow::anyhow!(guard_failure),
                            });
                            Ok(warm)
                        }
                        (Err(error), Err(guard_error)) => Err(error.context(format!(
                            "and the warm snapshot's source guard did not stand down: {guard_error:#}"
                        ))),
                    };
                    info!(
                        snapshot = %snapshot_name,
                        gpus = devices.len(),
                        steps = %steps.timings.join(" "),
                        ok = matches!(&warm, Ok(w) if w.recovery.is_none()),
                        "warm GPU snapshot"
                    );
                    let warm = warm?;
                    // Published: record it as the VM's diff parent below, then report.
                    gpu_recovery_failure = warm.recovery;
                    warm.snapshot
                } else {
                    let created = core(None).await;
                    // Firecracker takes back what the copy had taken, so that the next snapshot
                    // is as if this one had never been.
                    if args.copy_ahead && created.is_err() {
                        if let Err(error) = client.cancel_copy_ahead().await {
                            warn!(snapshot = %snapshot_name, error = %format!("{error:#}"),
                                "could not cancel the copy of the VM's memory; the next create does");
                        }
                    }
                    match interrupt.as_ref().and_then(|interrupt| interrupt.came()) {
                        Some(signal) if created.is_err() => {
                            return Err(super::common::run_on_after_interrupt(
                                signal,
                                &vm_state.vm_id,
                                client.socket_path(),
                                client.patch_vm_state(crate::firecracker::api::VmState {
                                    state: "Resumed".to_string(),
                                }),
                                super::common::ChSnapshotGuest::FcAgent {
                                    vsock_socket_path,
                                    source: super::common::SourceGuest::InUse,
                                },
                            )
                            .await)
                        }
                        _ => created?,
                    }
                }
            }
            crate::hypervisor::Backend::CloudHypervisor => {
                let client =
                    crate::hypervisor::cloud_hypervisor::api::ChClient::new(socket_path.clone());
                let guest =
                    super::common::ChSnapshotGuest::of(&vm_state, vsock_socket_path.as_deref())?;
                let created = super::common::create_snapshot_ch(
                    &client,
                    snapshot_config.clone(),
                    &vm_disk_path,
                    guest,
                    inode_tables,
                    if args.stop {
                        super::common::SnapshotSourceDisposition::LeavePaused
                    } else {
                        super::common::SnapshotSourceDisposition::Resume
                    },
                    &_vm_lock,
                    interrupt.as_ref(),
                )
                .await;
                match interrupt.as_ref().and_then(|interrupt| interrupt.came()) {
                    Some(signal) if created.is_err() => {
                        return Err(super::common::run_on_after_interrupt(
                            signal,
                            &vm_state.vm_id,
                            client.socket_path(),
                            client.resume_vm(),
                            guest,
                        )
                        .await)
                    }
                    _ => created?,
                }
                None
            }
        }
    };

    // Track this snapshot as the latest base for future diff snapshots.
    // Use a locked read-modify-write so we only change snapshot_name — this
    // process's copy of the state is minutes old by now, and a whole-state save
    // would clobber fields the VM owner wrote in the meantime (health status,
    // exit code, its own startup-snapshot key).
    // A disk-only tag has no memory image — recording it as snapshot_name would
    // poison the diff lineage (the next `snapshot create` would silently take a
    // full snapshot instead of a diff against the still-valid memory parent).
    let recorded = if args.disk_only || args.overlay {
        Ok(Some(()))
    } else {
        let parent = (snapshot_name.clone(), snapshot_config.generation_id);
        record_diff_parent(&state_manager, &vm_state.vm_id, Some(parent)).await
    }
    .context("saving snapshot name to VM state")?;
    if recorded.is_none() {
        warn!(
            vm_id = %vm_state.vm_id,
            "VM state file no longer exists; snapshot base not recorded"
        );
    }

    // --inherit-working-set reads the parent's set while this create still pins the
    // parent's generation, so the set describes the image the diff was written over. A parent
    // that is the target itself is held exclusive by this create, and its set described the
    // image just replaced.
    let inherit_from = if !args.inherit_working_set {
        None
    } else if published_memory.is_none() {
        warn!("--inherit-working-set applies to Firecracker memory snapshots; nothing inherited");
        None
    } else {
        match parent_dir.as_deref() {
            None => {
                warn!("--inherit-working-set: the VM has no parent snapshot; nothing inherited");
                None
            }
            Some(parent) if parent == snapshot_dir.as_path() => {
                warn!(
                    "--inherit-working-set: the snapshot replaced its own parent; nothing inherited"
                );
                None
            }
            Some(parent) => match consumed_set.unwrap_or_else(|| open_snapshot_working_set(parent))
            {
                Ok(store) => Some(store),
                Err(error) => {
                    warn!(
                        error = %format!("{error:#}"),
                        "--inherit-working-set: could not read the parent's working set"
                    );
                    None
                }
            },
        }
    };

    // The snapshot is published and recorded as the VM's diff base, so the VM lock goes back
    // now: the inheritance below needs only the new snapshot's generation lock.
    drop(_vm_lock);

    // Write the inherited set while this create still holds the new snapshot's generation
    // lock exclusively. A serve loads a snapshot's working set when it starts and reads it
    // again only after a clone exits, so a serve waiting on that lock would otherwise start
    // without the set, and its first clones would replay nothing.
    if let Some((parent, parent_len)) = inherit_from {
        match inherit_working_set(&parent, parent_len, &snapshot_dir) {
            Ok((0, _)) => info!(
                snapshot = %snapshot_name,
                "--inherit-working-set: the parent has no recorded working set"
            ),
            Ok((pages, bytes)) => info!(
                snapshot = %snapshot_name,
                pages,
                mib = bytes / (1024 * 1024),
                "inherited the parent's restore working set"
            ),
            Err(error) => warn!(
                snapshot = %snapshot_name,
                error = %format!("{error:#}"),
                "--inherit-working-set: the new snapshot has no working set"
            ),
        }
    }

    let inherited = published_memory.is_some()
        && give_parent_write_set(
            parent_write_set.as_ref(),
            &snapshot_dir,
            &snapshot_config.memory_path,
            &snapshot_name,
        );

    // The parent's file may be the new snapshot's now, and its probe below marks it in use.
    drop(sole_reader_proof);
    // Give the generation lock back before the memory file is measured, so no clone, create
    // or balloon change waits on the walk.
    drop(_generation_locks);

    // Print user-friendly output
    let vm_name = vm_state
        .name
        .as_deref()
        .unwrap_or(truncate_id(&vm_state.vm_id, 8));
    if args.disk_only {
        println!(
            "✓ Disk-only snapshot '{}' created from VM '{}'",
            snapshot_name, vm_name
        );
        println!("  Kind: disk-only (no memory image)");
        println!("  Files:");
        println!("    {}", snapshot_config.disk_path.display());
        println!(
            "\nOriginal VM '{}' is still running (was briefly frozen for disk copy).",
            vm_name
        );
    } else {
        println!(
            "✓ Snapshot '{}' created from VM '{}'",
            snapshot_name, vm_name
        );
        println!("  Memory: {} MB", snapshot_config.metadata.memory_mib);
        println!("  Files:");
        // Cloud Hypervisor writes its own snapshot (config.json/state.json/memory ranges)
        // into the `ch/` subdir; Firecracker writes memory.bin alongside.
        if vm_state.config.hypervisor == crate::hypervisor::Backend::CloudHypervisor {
            println!(
                "    {}/",
                snapshot_dir
                    .join(super::common::CH_SNAPSHOT_SUBDIR)
                    .display()
            );
        } else if !args.overlay {
            println!("    {}", snapshot_config.memory_path.display());
        }
        if args.overlay {
            println!("    {}/", snapshot_dir.display());
        } else {
            println!("    {}", snapshot_config.disk_path.display());
        }
        if args.stop {
            println!(
                "\nOriginal VM '{}' was left paused and is being stopped.",
                vm_name
            );
        } else {
            println!(
                "\nOriginal VM '{}' has been resumed and is still running.",
                vm_name
            );
        }
    }

    let memory_published = published_memory.is_some();
    if let Some(published_memory) = published_memory {
        let measured = published_memory.log_data_runs();
        // With --stop the VM is paused with its CPU and memory held until this returns, so the
        // walk runs beside the stop. The runtime waits for it before the process exits.
        if !args.stop {
            if let Err(error) = measured.await {
                warn!(%error, "the memory file's measurement panicked");
            }
        }
    }

    // After the generation lock is back: the probe is a restore of this generation.
    if create_records_write_set(
        memory_published,
        inherited,
        snapshot_config.metadata.hugepages,
        snapshot_config.metadata.tty,
        args.gpu_warm,
        gpu_recovery_failure.is_some(),
        // A probe of a `--move` snapshot would be a copy of a VM whose connections are live.
        args.no_probe || args.moves,
    ) {
        record_write_set_by_probe(
            &snapshot_name,
            &snapshot_dir,
            &snapshot_config.memory_path,
            vm_state.confinement.is_some(),
            vm_state.config.host_loopback_ports.is_some(),
        )
        .await;
    }

    match gpu_recovery_failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// The vsock socket of a VM's fc-agent, for the snapshot steps only fc-agent can do. A raw
/// guest has none (`snapshot create` records `None` for it).
fn fc_agent_vsock(vsock_socket_path: &Option<PathBuf>) -> Result<&Path> {
    vsock_socket_path
        .as_deref()
        .context("a raw VM runs no fc-agent")
}

/// `--consume-parent`: proof that only the VM of the fcvm process `pid` reads the memory file of
/// the snapshot in `parent`. The caller holds its generation lock exclusively.
fn sole_reader(pid: u32, parent: &Path) -> Result<crate::storage::consume::SoleReader> {
    crate::storage::consume::SoleReader::of(
        pid,
        &parent.join(crate::storage::snapshot::SNAPSHOT_MEMORY_FILE),
    )
    .with_context(|| format!("--consume-parent: {} is kept", parent.display()))
}

/// `--consume-parent` with `--memory-dir`: proof that only `vm` reads the memory file of its parent
/// snapshot in `parent`, whose generation lock the caller holds, exclusively or not. An error is
/// why a whole new file is written instead; the parent is then as it was.
fn parent_to_take_over(
    vm: &VmState,
    parent: Option<&Path>,
    exclusive: bool,
) -> Result<crate::storage::consume::SoleReader> {
    let parent = parent.context("the VM was made from no snapshot that is still there")?;
    anyhow::ensure!(
        vm.config.serve_pid.is_none(),
        "the VM is a clone of a separate `snapshot serve`"
    );
    anyhow::ensure!(
        memory_is_elsewhere(parent),
        "the memory file of {} is not in --memory-dir",
        parent.display()
    );
    anyhow::ensure!(
        exclusive,
        "another command is using the snapshot in {}",
        parent.display()
    );
    let pid = vm.pid.context("the VM's state names no fcvm process")?;
    crate::storage::consume::SoleReader::of(
        pid,
        &parent.join(crate::storage::snapshot::SNAPSHOT_MEMORY_FILE),
    )
}

/// Whether `--memory-dir` put the memory file of the snapshot in `dir` outside it.
fn memory_is_elsewhere(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(crate::storage::snapshot::SNAPSHOT_MEMORY_FILE))
        .is_ok_and(|meta| meta.file_type().is_symlink())
}

/// `--consume-parent` of a clone of a separate `snapshot serve` (`serve_pid`): the serve reads
/// the parent's memory file and holds its generation lock shared for as long as it runs, so
/// [`ensure_sole_reader`] would wait for that lock without a bound (#2723). Refused before it,
/// and before the VM is stopped.
fn refuse_a_clone_of_a_separate_serve(serve_pid: Option<u32>, parent: &str) -> Result<()> {
    match serve_pid {
        None => Ok(()),
        Some(serve) => anyhow::bail!(
            "--consume-parent: the VM is a clone of the separate `snapshot serve` (PID {serve}), \
             which reads the memory file of '{parent}' for as long as it runs; nothing was given \
             back and the VM was not stopped. {}",
            super::common::CONSUMABLE_RESTORE
        ),
    }
}

/// Whether the memory file of the VM can be completed from its parent's in `dir`, asked of its
/// Firecracker, which changes nothing (#2722). A VM of another backend is not asked here: its
/// create decides as before.
async fn ensure_vm_parent_can_be_consumed(vm_state: &VmState, dir: &Path) -> Result<()> {
    if !matches!(
        vm_state.config.hypervisor,
        crate::hypervisor::Backend::Firecracker
    ) {
        return Ok(());
    }
    let client = crate::firecracker::FirecrackerClient::new(
        vm_state.vm_runtime_dir().join("firecracker.sock"),
    )?;
    super::common::ensure_parent_can_be_consumed(
        &client,
        dir,
        vm_state.confinement.is_some(),
        u64::from(vm_state.config.memory_mib) << 20,
    )
    .await
}

/// Whether [`sole_reader`] would have its proof now. The answer waits for whoever holds the
/// parent's generation lock, because two creates may ask for one parent at the same time.
async fn ensure_sole_reader(pid: u32, parent: &Path) -> Result<()> {
    let _generation = super::common::acquire_snapshot_dir_lock(parent, true).await?;
    sole_reader(pid, parent).map(drop)
}

/// What a create does with the memory file of the VM's parent snapshot: a memory file in
/// `--memory-dir` has no parent file to share, and `--full` asks for a file of its own.
/// `sole_reader`: the create holds the proof that only the VM reads it.
fn parent_memory<'a>(
    parent: Option<&'a Path>,
    args: &SnapshotCreateArgs,
    sole_reader: bool,
) -> super::common::ParentMemory<'a> {
    use super::common::ParentMemory;
    match parent {
        Some(base) if args.overlay => ParentMemory::Overlay {
            base,
            sync: !args.no_sync,
        },
        Some(parent) if args.consume_parent && args.memory_dir.is_some() => match sole_reader {
            true => ParentMemory::TakenOver(parent),
            false => ParentMemory::Unused,
        },
        Some(parent) if args.consume_parent => ParentMemory::Consumed(parent),
        Some(parent) if args.memory_dir.is_none() && args.full => ParentMemory::Source(parent),
        Some(parent) if args.memory_dir.is_none() => ParentMemory::DiffBase(parent),
        _ => ParentMemory::Unused,
    }
}

/// What `snapshot create` can do with a raw VM (no fc-agent): a Cloud Hypervisor memory
/// snapshot, pause, save and resume, or with `--stop` pause, save and stop. A disk-only
/// capture freezes the guest's filesystems through fc-agent, `--gpu-warm` checkpoints CUDA
/// through it, and `--inherit-working-set` and `--memory-dir` are for Firecracker snapshots.
fn ensure_raw_snapshot_supported(vm_state: &VmState, args: &SnapshotCreateArgs) -> Result<()> {
    if vm_state.config.guest.runs_fc_agent() {
        return Ok(());
    }
    anyhow::ensure!(
        vm_state.config.hypervisor == crate::hypervisor::Backend::CloudHypervisor,
        "VM {} is a raw VM on {}; raw VMs run on Cloud Hypervisor",
        vm_state.vm_id,
        vm_state.config.hypervisor
    );
    for (set, flag) in [
        (args.disk_only, "--disk-only"),
        (args.gpu_warm, "--gpu-warm"),
        (args.inherit_working_set, "--inherit-working-set"),
        (args.memory_dir.is_some(), "--memory-dir"),
    ] {
        anyhow::ensure!(
            !set,
            "{flag} is not supported for a raw VM: it runs no fc-agent"
        );
    }
    Ok(())
}

/// How long serve shutdown waits for clones to exit after SIGTERM before escalating to SIGKILL.
const CLONE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// Reject a disk-only snapshot in the memory-restore (UFFD) paths — `snapshot
/// serve` and `snapshot run --pid/--snapshot` operate on a memory image, which a
/// disk-only snapshot does not have. Clones of a disk-only tag must cold-boot
/// (the P4 `snapshot run --tag` dispatcher), not resume. Guarding here keeps the
/// old paths from panicking on a missing memory.bin.
fn ensure_not_disk_only(kind: crate::storage::SnapshotKind, command: &str) -> Result<()> {
    if kind == crate::storage::SnapshotKind::DiskOnly {
        anyhow::bail!(
            "snapshot is disk-only (no memory image); `{command}` needs a full \
             snapshot. Disk-only snapshots are cold-booted, not resumed (cold-boot \
             support is in progress)."
        );
    }
    Ok(())
}

/// The spec that makes a clone publish nothing (`snapshot run --publish none`).
pub(crate) const PUBLISH_NONE: &str = "none";

/// The port mappings a clone publishes.
///
/// Without `--publish` they are the snapshot's. `--publish none` is none of them, so a
/// clone of a snapshot that publishes a fixed host address can run beside another
/// (#1024); it cannot be combined with another spec. Otherwise they are exactly the
/// requested ones, and a clone chooses the host side of each, its address and port.
///
/// A TCP guest port must be one the snapshot's guest set up to publish
/// (`SnapshotMetadata::guest_ports`): a guest restored from memory set those up when it
/// booted (fc-agent's DNAT to loopback, the --forward-localhost collision check) and the
/// restore does not run that again. Two cases need no such setup, and add a guest port
/// freely: a UDP mapping, which has no guest-side setup, and a clone of a disk-only
/// snapshot (`cold_boot`), which boots and sets up the ports of its own list.
fn clone_port_mappings(
    meta: &crate::storage::SnapshotMetadata,
    requested: &[String],
    cold_boot: bool,
) -> Result<Vec<crate::network::PortMapping>> {
    let snapshot = &meta.port_mappings;
    if requested.is_empty() {
        crate::network::PortMapping::require_bindable(snapshot, meta.network_mode)?;
        return Ok(snapshot.to_vec());
    }
    if requested.iter().any(|spec| spec == PUBLISH_NONE) {
        if requested.len() > 1 {
            bail!(
                "--publish {}: --publish none publishes nothing, so it cannot be combined \
                 with another spec",
                requested.join(",")
            );
        }
        return Ok(Vec::new());
    }
    let guest_ports = meta.guest_ports();
    let mut mappings = Vec::with_capacity(requested.len());
    for spec in requested {
        let mapping = crate::network::PortMapping::parse(spec)?;
        let guest_port = crate::network::GuestPort {
            port: mapping.guest_port,
            proto: mapping.proto,
            loopback_client: mapping.loopback_client,
        };
        let needs_no_setup = cold_boot || mapping.proto == crate::network::Protocol::Udp;
        if !needs_no_setup && !guest_ports.contains(&guest_port) {
            let published = if guest_ports.is_empty() {
                "it published no ports".to_string()
            } else {
                let ports: Vec<String> = guest_ports.iter().map(ToString::to_string).collect();
                format!("it published {}", ports.join(", "))
            };
            bail!(
                "--publish {spec}: the snapshot did not publish guest port {guest_port} \
                 ({published}). --publish moves where a TCP port the snapshot published \
                 listens on the host. It cannot add one to a clone restored from memory."
            );
        }
        mappings.push(mapping);
    }
    crate::network::PortMapping::require_bindable(&mappings, meta.network_mode)?;
    Ok(mappings)
}

/// A passthrough device's state lives on the device, outside the memory image, so a
/// VM with one is memory-snapshotted only with `--gpu-warm`, which takes the GPUs out
/// first. A disk-only capture takes no memory image.
fn ensure_gpu_snapshot_mode(gpus: &[String], disk_only: bool, gpu_warm: bool) -> Result<()> {
    if gpu_warm && gpus.is_empty() {
        bail!("--gpu-warm parks the VM's GPUs, and this VM has none attached");
    }
    if !disk_only && !gpu_warm && !gpus.is_empty() {
        bail!(
            "Cannot create snapshot: VM has passthrough GPU(s) {} attached. Use --gpu-warm to \
             snapshot it with its GPU state, snapshot the VM it was restored from (fcvm \
             attaches GPUs to a restore of a snapshot taken without them), or use --disk-only",
            gpus.join(", ")
        );
    }
    Ok(())
}

/// The directories a clone serves to the guest's mounts.
///
/// Without `--map` they are the snapshot's. With it, each requested `HOST:GUEST:ro`
/// replaces the host side of the snapshot's mapping of GUEST, which must be a read-only
/// map: the guest mounted every mapping when it booted, the restore keeps those mounts, and
/// a clone cannot add or drop one. The vsock port stays the snapshot's. A volume's inode
/// table names files by their path under the mount, so the guest's open files are found
/// again in the new directory when it holds the same tree; a restore refuses a directory
/// that lacks one (`moved_volumes_missing_paths`).
fn clone_volumes(
    snapshot: &[crate::storage::snapshot::SnapshotVolumeConfig],
    requested: &[String],
) -> Result<Vec<crate::storage::snapshot::SnapshotVolumeConfig>> {
    let mut volumes = snapshot.to_vec();
    let mut replaced = std::collections::BTreeSet::new();
    for spec in requested {
        let mapping = super::podman::VolumeMapping::parse(spec)?;
        if !replaced.insert(mapping.guest_path.clone()) {
            bail!("--map {spec}: {} is given twice", mapping.guest_path);
        }
        let Some(volume) = volumes
            .iter_mut()
            .find(|v| v.guest_path == mapping.guest_path)
        else {
            let mapped: Vec<&str> = snapshot.iter().map(|v| v.guest_path.as_str()).collect();
            bail!(
                "--map {spec}: the snapshot did not map {} ({}). --map moves where a directory \
                 the snapshot mapped is served from on the host. It cannot add a mount.",
                mapping.guest_path,
                if mapped.is_empty() {
                    "it mapped none".to_string()
                } else {
                    format!("it mapped {}", mapped.join(", "))
                }
            );
        };
        if !volume.read_only {
            bail!(
                "--map {spec}: only a read-only map can be moved. The guest keeps a read-write \
                 map's file sizes, modification times and cached pages as its own (the writeback \
                 cache), so it would go on serving what it cached from {} over the new directory.",
                volume.host_path.display()
            );
        }
        if !mapping.read_only {
            bail!(
                "--map {spec}: the snapshot mapped {} read-only; give :ro",
                volume.guest_path
            );
        }
        volume.host_path = mapping.host_path;
    }
    Ok(volumes)
}

/// The files a moved read-only volume's guest holds that its new host directory lacks, as
/// (guest path, path under the mount). `requested` are `--map HOST:GUEST:ro` specs that
/// `clone_volumes` accepted; `snap_dir` holds the snapshot's inode tables
/// (`volume::inode_table_file_name`). A restore looks each table path up in the directory it
/// serves, and one it cannot find leaves an inode the guest holds answering EIO.
pub(crate) fn moved_volumes_missing_paths(
    snapshot: &[crate::storage::snapshot::SnapshotVolumeConfig],
    requested: &[String],
    snap_dir: &Path,
) -> Vec<(String, String)> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut missing = Vec::new();
    for spec in requested {
        let Ok(mapping) = super::podman::VolumeMapping::parse(spec) else {
            continue;
        };
        let Some(volume) = snapshot.iter().find(|v| v.guest_path == mapping.guest_path) else {
            continue;
        };
        // Served from the directory the snapshot recorded, the volume is not moved.
        if volume.host_path == mapping.host_path {
            continue;
        }
        let table = snap_dir.join(crate::volume::inode_table_file_name(volume.vsock_port));
        // Without a table the guest's inodes answer an error in any clone, moved or not.
        let Ok(json) = std::fs::read_to_string(&table) else {
            continue;
        };
        for path in fuse_pipe::inode_table_paths(&json) {
            let on_host = mapping.host_path.join(std::ffi::OsStr::from_bytes(&path));
            if std::fs::symlink_metadata(&on_host).is_err() {
                missing.push((
                    volume.guest_path.clone(),
                    String::from_utf8_lossy(&path).into_owned(),
                ));
            }
        }
    }
    missing
}

/// A warm GPU snapshot's CUDA processes wait, checkpointed, for as many GPUs as the
/// source parked; a restore with another count would leave them stuck, so it is refused
/// before any side effect.
fn check_parked_gpus(parked: usize, gpus: &[String]) -> Result<()> {
    if parked != 0 && gpus.len() != parked {
        bail!(
            "this is a warm GPU snapshot: its source parked {parked} GPU(s) and its CUDA \
             processes are waiting to be restored onto them. Restore it with {parked} --gpu \
             address(es); {} given",
            gpus.len()
        );
    }
    Ok(())
}

/// [`crate::gpu::WarmGpuSteps`] for a Firecracker VM: the guest steps are fc-agent
/// one-shots over the exec channel, the device steps are the VMM's passthrough API,
/// and the snapshot is `create_snapshot_core`.
struct FirecrackerWarmGpu<'a, F> {
    client: &'a crate::firecracker::FirecrackerClient,
    vsock_socket: &'a Path,
    vm_id: &'a str,
    core: Option<F>,
    /// The create's source guard, told each GPU step (None for a source left paused).
    guard: Option<super::snapshot_guard::SourceGuard>,
    /// Passed to `--gpu-park` and `--gpu-unpark`, as the guard passes it to its unpark.
    create_token: &'a str,
    /// `step=ms` for each step taken, for the log line.
    timings: Vec<String>,
}

impl<F> FirecrackerWarmGpu<'_, F> {
    /// Tell the create's source guard one GPU step. A guard that cannot be told is gone.
    async fn tell_guard(&self, byte: u8) -> Result<()> {
        match &self.guard {
            Some(guard) => guard.mark(byte).await,
            None => Ok(()),
        }
    }

    /// The guard's index for a device id made by `DevicePassthrough::for_gpus`.
    fn index_of(id: &str) -> Result<u8> {
        id.strip_prefix("gpu")
            .and_then(|i| i.parse::<u8>().ok())
            .filter(|i| (*i as usize) < super::snapshot_guard::MAX_GUARDED_GPUS)
            .with_context(|| format!("device id {id} is not one the source guard tracks"))
    }
}

impl<F, Fut> crate::gpu::WarmGpuSteps for FirecrackerWarmGpu<'_, F>
where
    F: FnOnce(Option<super::snapshot_guard::SourceGuard>) -> Fut,
    Fut: std::future::Future<Output = Result<Option<super::common::PublishedMemoryFile>>>,
{
    type Snapshot = Option<super::common::PublishedMemoryFile>;

    async fn park(&mut self) -> Result<()> {
        let started = std::time::Instant::now();
        // Before the exec, so a create killed while it runs has its guest unparked. A guard
        // that cannot be told is gone: nothing would undo a park, so none is started.
        self.tell_guard(super::snapshot_guard::GPU_PARKING)
            .await
            .context("the snapshot source guard is gone; the GPUs were not parked")?;
        let mut result = super::common::run_fc_agent_one_shot(
            self.vsock_socket,
            self.vm_id,
            &["--gpu-park", self.create_token],
        )
        .await;
        if result.is_ok() {
            if let Err(error) = self.tell_guard(super::snapshot_guard::GPU_PARKED).await {
                // Nothing would give the GPUs back if this create died now: do not go on.
                let unparked = crate::gpu::GpuRecoverySteps::unpark(self).await;
                result = Err(error.context(format!(
                    "the snapshot source guard is gone; unparked the GPUs again: {unparked:?}"
                )));
            }
        }
        self.timings
            .push(format!("park_ms={}", started.elapsed().as_millis()));
        result
    }

    async fn detach(&mut self, id: &str) -> Result<()> {
        let started = std::time::Instant::now();
        let index = Self::index_of(id)?;
        // Told before the call: the VMM carries a request out whether or not this process
        // is still there to hear the answer.
        self.tell_guard(super::snapshot_guard::GPU_DETACHING | index)
            .await?;
        let result = self.client.detach_passthrough(id).await;
        if result.is_err() {
            // Still attached as far as this create knows: the guard has nothing to attach.
            let _ = self
                .tell_guard(super::snapshot_guard::GPU_ATTACHED | index)
                .await;
        }
        self.timings
            .push(format!("detach_{id}_ms={}", started.elapsed().as_millis()));
        result
    }

    async fn snapshot(&mut self) -> Result<Option<super::common::PublishedMemoryFile>> {
        let core = self.core.take().context("the snapshot step runs once")?;
        let started = std::time::Instant::now();
        let result = core(self.guard.as_ref().map(|guard| guard.lend())).await;
        self.timings
            .push(format!("snapshot_ms={}", started.elapsed().as_millis()));
        result
    }
}

impl<F, Fut> crate::gpu::GpuRecoverySteps for FirecrackerWarmGpu<'_, F>
where
    F: FnOnce(Option<super::snapshot_guard::SourceGuard>) -> Fut,
    Fut: std::future::Future<Output = Result<Option<super::common::PublishedMemoryFile>>>,
{
    async fn attach(&mut self, device: &crate::firecracker::api::DevicePassthrough) -> Result<()> {
        let started = std::time::Instant::now();
        let result = self.client.attach_passthrough(device).await;
        if result.is_ok() {
            // A guard that is gone sees this create as stopped and has its own record.
            if let Err(error) = self
                .tell_guard(super::snapshot_guard::GPU_ATTACHED | Self::index_of(&device.id)?)
                .await
            {
                warn!(error = %format!("{error:#}"), device = %device.id, "telling the source guard of the attach");
            }
        }
        self.timings.push(format!(
            "attach_{}_ms={}",
            device.id,
            started.elapsed().as_millis()
        ));
        result
    }

    async fn unpark(&mut self) -> Result<()> {
        let started = std::time::Instant::now();
        let result = super::common::run_fc_agent_one_shot(
            self.vsock_socket,
            self.vm_id,
            &["--gpu-unpark", self.create_token],
        )
        .await;
        if result.is_ok() {
            if let Err(error) = self.tell_guard(super::snapshot_guard::GPU_UNPARKED).await {
                warn!(error = %format!("{error:#}"), "telling the source guard of the unpark");
            }
        }
        self.timings
            .push(format!("unpark_ms={}", started.elapsed().as_millis()));
        result
    }
}

/// What `--take-cached-disk` needs, when it is `wanted`, while the restore holds `lock` shared.
fn cached_disk_of(
    wanted: bool,
    lock: &std::fs::File,
    snapshot_dir: &Path,
) -> Option<std::sync::Arc<crate::storage::cached_disk::CachedDisk>> {
    if !wanted {
        return None;
    }
    crate::storage::cached_disk::CachedDisk::new(lock, snapshot_dir)
        .inspect_err(|error| warn!(error = %format!("{error:#}"), "--take-cached-disk is not used"))
        .ok()
        .map(std::sync::Arc::new)
}

/// Refuse the `snapshot run` flags a disk-only clone cannot honour, so the cold-boot
/// path fails loud instead of silently dropping them.
fn ensure_disk_only_run_supports(args: &SnapshotRunArgs) -> Result<()> {
    if args.exec.is_some() {
        bail!("--exec is not supported for disk-only clones yet (cold boot has no one-shot exec mode)");
    }
    if args.firecracker_bin.is_some() {
        bail!(
            "--firecracker-bin does not apply to disk-only snapshots: they cold-boot on the \
             kernel profile's Firecracker"
        );
    }
    if args.take_cached_disk {
        bail!("--take-cached-disk is not supported for disk-only clones: only a restore of a memory snapshot takes the disk");
    }
    if !args.gpu.is_empty() {
        bail!(
            "--gpu is not supported for disk-only clones: fcvm attaches GPUs only while it \
             restores a memory snapshot"
        );
    }
    if args.hold_wall_clock {
        bail!(
            "--hold-wall-clock needs a snapshot with memory: a clone of a disk-only snapshot \
             boots, and a boot sets the clock to the host's"
        );
    }
    Ok(())
}

/// Before a memory server starts reading `serving`, release from the page cache the memory
/// files of the snapshots nothing is reading (#1066, `uffd::release`).
///
/// In use is a lock on the memory file that its reader holds, so this asks fcvm's state
/// directory nothing. The pass runs on a detached thread, like the page cache warm-up:
/// nothing waits for it, so a slow filesystem cannot hold up the server. A pass that cannot
/// start is logged and the restore goes on as it would have without it.
fn release_idle_snapshot_memory(serving: &str) {
    let (snapshot_dir, serving) = (paths::snapshot_dir(), serving.to_string());
    let spawned = std::thread::Builder::new()
        .name("fcvm-ws-release".to_string())
        .spawn(move || {
            crate::uffd::release_idle_snapshots(&snapshot_dir, &serving);
        });
    if let Err(error) = spawned {
        warn!(
            error = %error,
            "could not start the thread that releases idle snapshots from the page cache"
        );
    }
}

/// Serve snapshot memory (foreground)
async fn cmd_snapshot_serve(args: SnapshotServeArgs) -> Result<()> {
    crate::cgroup::require_swap_disabled(args.no_swap)?;
    validate_snapshot_name(&args.snapshot_name)?;
    info!(
        "Starting memory server for snapshot: {}",
        args.snapshot_name
    );

    // Hold this generation for the server's whole lifetime.  A UFFD server keeps
    // serving the memory inode it opened at startup; allowing the tag to be
    // deleted/recreated underneath it would make its public snapshot name point
    // at a different disk/memory generation than the bytes it actually serves.
    crate::paths::ensure_dir_async(paths::snapshot_dir())
        .await
        .context("creating snapshot directory")?;
    let _snapshot_generation_lock = super::common::acquire_snapshot_dir_lock(
        &paths::snapshot_dir().join(&args.snapshot_name),
        false,
    )
    .await?;

    // Load snapshot configuration while holding the generation lock.
    let snapshot_manager = SnapshotManager::new(paths::snapshot_dir());
    let (snapshot_config, _) = snapshot_manager
        .load_snapshot_for_restore(&args.snapshot_name)
        .await
        .context("loading snapshot configuration")?;
    ensure_not_disk_only(snapshot_config.kind, "snapshot serve")?;
    crate::storage::disk::ensure_memory_file_present(
        &snapshot_config.memory_path,
        &args.snapshot_name,
    )?;

    info!(
        snapshot = %args.snapshot_name,
        mem_file = %snapshot_config.memory_path.display(),
        mem_size_mb = snapshot_config.metadata.memory_mib,
        "loaded snapshot configuration"
    );

    let my_pid = std::process::id();

    // How pages reach the clones: private per-clone UFFDIO_COPY (default) or one shared
    // memfd resolved with UFFDIO_CONTINUE (--uffd-mode minor / FCVM_UFFD_MODE=minor).
    // An NV2 snapshot is always served in copy mode.
    let hugepages = snapshot_config.metadata.hugepages;
    let requested = match args.uffd_mode.as_deref() {
        Some(mode) => UffdBacking::parse_mode(mode, hugepages)?,
        None => UffdBacking::Copy,
    };
    let (backing, nv2) = serve_uffd_backing(
        requested,
        snapshot_config.metadata.kernel_profile.as_deref(),
        crate::setup::get_kernel_profile,
    )?;
    if backing != requested {
        warn!(
            requested = requested.name(),
            "--uffd-mode does not apply to an NV2 snapshot; serving in copy mode"
        );
    }
    // Every clone of a minor-mode serve splits its guest memory on each free page report,
    // so refuse the serve here rather than each clone at its restore.
    if matches!(backing, UffdBacking::Minor { .. }) {
        let shortfall = restore_map_count_shortfall(
            &snapshot_config.metadata,
            snapshot_config.metadata.memory_mib,
        )?;
        ensure_minor_within_map_count(backing, shortfall, "serve it in copy mode")?;
    }

    // Whether clones replay the snapshot's recorded working set instead of faulting it in
    // one page at a time (--uffd-prefetch / FCVM_UFFD_PREFETCH).
    let prefetch = match args.uffd_prefetch.as_deref() {
        Some(value) => Prefetch::parse(value)?,
        None => Prefetch::On,
    };

    // How long after its handshake each clone's faults keep being recorded into that set
    // (--uffd-prefetch-record-window / FCVM_UFFD_PREFETCH_RECORD_WINDOW).
    let record_window = args
        .uffd_prefetch_record_window
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_PREFETCH_RECORD_WINDOW);

    // Copy mode only: how much of the snapshot each demand fault materialises around the
    // page that faulted (--uffd-fault-around / FCVM_UFFD_FAULT_AROUND). Off unless asked for.
    let fault_around = FaultAround::new(args.uffd_fault_around.unwrap_or(0))?;
    let replay_threads = match args.uffd_replay_threads {
        Some(count) => ReplayThreads::new(count)?,
        None => ReplayThreads::serve_default(),
    };
    // The most of the recorded set one clone replays (--uffd-prefetch-max-mib /
    // FCVM_UFFD_PREFETCH_MAX_MIB). Unbounded unless asked for.
    let replay_limit = args
        .uffd_prefetch_max_mib
        .map_or(ReplayLimit::NONE, ReplayLimit::mib);
    // Which workload's working set this serve's clones record and replay
    // (--working-set-key / FCVM_UFFD_WORKING_SET_KEY). The shared set unless asked for.
    let working_set_key = WorkingSetKey::from_arg(args.working_set_key.as_deref())?;

    release_idle_snapshot_memory(&args.snapshot_name);

    // The server names its own socket after this process's (pid, start_time), so no two
    // live servers can collide on it. Clones rebuild the same name from the serve state
    // file (see `cmd_snapshot_run`).
    let server = UffdServer::new(
        args.snapshot_name.clone(),
        &snapshot_config.memory_path,
        &paths::snapshot_dir()
            .join(&args.snapshot_name)
            .join("config.json"),
        &super::common::snapshot_sibling(&paths::snapshot_dir().join(&args.snapshot_name), "lock"),
        crate::uffd::SocketAt::Shared(&paths::data_dir()),
        ServeShape {
            backing,
            prefetch,
            record_window,
            fault_around,
            replay_threads,
            replay_limit,
            working_set_key,
            nv2,
            track_writes: None,
        },
    )
    .await
    .context("creating UFFD server")?;
    let socket_path = server.socket_path().to_path_buf();
    // Registered before the bind so a signal that arrives once the socket exists is caught.
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    // Bind before anything names the socket: the ready record below promises it exists.
    server.bind().context("binding the memory server socket")?;

    // Save serve state for tracking
    let serve_id = generate_vm_id();
    let mut serve_state = VmState::new(serve_id.clone(), "".to_string(), 0, 0);
    serve_state.pid = Some(my_pid);
    serve_state.config.snapshot_name = Some(args.snapshot_name.clone());
    serve_state.config.process_type = Some(crate::state::ProcessType::Serve);
    // Clones read this back to pick the matching Firecracker memory backend.
    serve_state.config.uffd_mode = Some(backing.name().to_string());
    serve_state.config.hugepages = hugepages;
    serve_state.status = VmStatus::Running;

    let state_manager = Arc::new(StateManager::new(paths::state_dir()));
    state_manager.init().await?;
    state_manager
        .save_state(&serve_state)
        .await
        .context("saving serve state")?;

    info!(
        serve_id = %serve_id,
        pid = my_pid,
        "serve state saved"
    );

    println!("Serving snapshot: {}", args.snapshot_name);
    println!("  Serve PID: {}", my_pid);
    println!("  Socket: {}", socket_path.display());
    println!("  UFFD mode: {}", backing.name());
    if matches!(backing, UffdBacking::Copy) {
        println!("  Replay threads: {}", replay_threads.count());
    }
    if fault_around != FaultAround::OFF {
        println!("  Fault-around: {} bytes", fault_around.bytes());
    }
    println!("  Memory: {} MB", snapshot_config.metadata.memory_mib);
    println!("  Waiting for VMs to connect...");
    println!();
    println!("Clone VMs with: fcvm snapshot run --pid {}", my_pid);
    println!("Press Ctrl-C to stop");
    println!();
    // One machine-readable ready line, the same contract `podman prepare`
    // gives scripts. The prose above may change shape; this line only gains
    // fields. It is truthful at this point: the socket is bound (connects
    // queue in the backlog until the accept loop below runs) and the state
    // file exists, so a consumer can clone by pid or find the serve in
    // `fcvm ls --json` the moment it reads this.
    let written = crate::utils::write_whole_line(
        &mut std::io::stdout(),
        &serve_ready_record(
            &args.snapshot_name,
            my_pid,
            &socket_path,
            backing.name(),
            matches!(prefetch, Prefetch::On),
            server.recorded_working_set(),
        )
        .to_string(),
    );
    if let Err(error) = written {
        // A caller that waits for this line would otherwise wait with nothing saying why.
        warn!(%error, "could not write the serve ready record to stdout");
    }

    // Run server in background task with cancellation token
    let server_cancel = tokio_util::sync::CancellationToken::new();
    let server_cancel_clone = server_cancel.clone();
    let mut server_handle = tokio::spawn(async move { server.run(server_cancel_clone).await });

    // Clone state_manager for signal handler use
    let state_manager_for_signal = state_manager.clone();

    // Wait for signal or server exit
    // First Ctrl-C warns about clones, second one shuts down
    //
    // Shutdown ordering matters: clones are stopped BEFORE the UFFD server is cancelled
    // (see the cleanup below). Cancelling the server first would close the clones'
    // userfaultfds while they are still running, and the kernel would then resolve their
    // page faults with zero pages instead of snapshot contents — silent memory corruption.
    let mut shutdown_requested = false;
    let mut confirm_deadline: Option<tokio::time::Instant> = None;
    let mut server_exited = false;
    loop {
        let timeout = if let Some(deadline) = confirm_deadline {
            tokio::time::sleep_until(deadline)
        } else {
            // Far future - effectively disabled
            tokio::time::sleep(std::time::Duration::from_secs(86400))
        };

        tokio::select! {
            biased;

            _ = sigterm.recv() => {
                info!("received SIGTERM");
                break;
            }
            _ = sigint.recv() => {
                info!("received SIGINT");
                if shutdown_requested {
                    // Second Ctrl-C - force shutdown
                    info!("received second SIGINT, forcing shutdown");
                    println!("\nForcing shutdown...");
                    break;
                }

                // First Ctrl-C - check for running clones
                let all_vms: Vec<crate::state::VmState> = state_manager_for_signal.list_vms().await?;
                let running_clones: Vec<crate::state::VmState> = all_vms
                    .into_iter()
                    .filter(|vm| vm.config.serve_pid == Some(my_pid))
                    .filter(|vm| vm.pid.map(crate::utils::is_process_alive).unwrap_or(false))
                    .collect();

                if running_clones.is_empty() {
                    println!("\nNo running clones, shutting down...");
                    break;
                } else {
                    println!("\n⚠️  {} clone(s) still running!", running_clones.len());
                    for clone in &running_clones {
                        if let Some(pid) = clone.pid {
                            let name = clone.name.as_deref().unwrap_or(&clone.vm_id);
                            println!("   - {} (PID {})", name, pid);
                        }
                    }
                    println!("\nPress Ctrl-C again within 3 seconds to kill clones and shut down...");
                    shutdown_requested = true;
                    confirm_deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(3));
                }
            }
            _ = timeout, if shutdown_requested => {
                println!("Timeout expired, continuing to serve...");
                shutdown_requested = false;
                confirm_deadline = None;
            }
            result = &mut server_handle => {
                info!("server exited: {:?}", result);
                server_exited = true;
                break;
            }
        }
    }

    println!("\nShutting down memory server...");

    // Cleanup ordering: stop clones FIRST, then the UFFD server.
    //
    // A clone whose server is gone freezes at its next fault, and its fcvm, which watches the
    // server, then kills it (`serve_watch`). That also ends a clone that this listing misses.
    // Stopping them first lets them end in order: signal the clones, wait for them to exit
    // (SIGKILL stragglers after a bounded timeout), and only then cancel the server and remove
    // the socket/state.
    info!("cleaning up clones connected to serve PID {}", my_pid);
    let my_clones: Vec<crate::state::VmState> = match state_manager.list_vms().await {
        Ok(all_vms) => all_vms
            .into_iter()
            .filter(|vm| vm.config.serve_pid == Some(my_pid))
            .collect(),
        Err(e) => {
            warn!("failed to list VMs during serve shutdown: {}", e);
            Vec::new()
        }
    };

    // Each listed clone is signalled only if its state, read again under its lock, still names
    // this server (`stop_clone_if_still_served`): a clone whose guest rebooted clears
    // `serve_pid` under that lock before it relaunches from its own disk, and then no longer
    // belongs to this server (#1078).
    let mut clone_pids: Vec<u32> = Vec::new();
    for clone in &my_clones {
        match stop_clone_if_still_served(
            &state_manager,
            &clone.vm_id,
            my_pid,
            crate::utils::is_same_process_name,
            |pid| {
                nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGTERM,
                )
                .map_err(anyhow::Error::from)
            },
        )
        .await
        {
            Ok(Some(pid)) => clone_pids.push(pid),
            Ok(None) => {}
            Err(e) => warn!(
                "could not stop clone {}: {:#}",
                truncate_id(&clone.vm_id, 8),
                e
            ),
        }
    }

    if !clone_pids.is_empty() {
        println!("Stopping {} clone(s)...", clone_pids.len());

        // Wait for the clones to exit; escalate to SIGKILL after the timeout.
        let term_deadline = tokio::time::Instant::now() + CLONE_SHUTDOWN_TIMEOUT;
        while clone_pids
            .iter()
            .any(|&pid| crate::utils::is_process_alive(pid))
        {
            if tokio::time::Instant::now() >= term_deadline {
                for &pid in &clone_pids {
                    if crate::utils::is_process_alive(pid) {
                        warn!(
                            "clone PID {} did not exit within {:?}, sending SIGKILL",
                            pid, CLONE_SHUTDOWN_TIMEOUT
                        );
                        let _ = nix::sys::signal::kill(
                            nix::unistd::Pid::from_raw(pid as i32),
                            nix::sys::signal::Signal::SIGKILL,
                        );
                    }
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Give SIGKILL'd clones a moment to be reaped so their uffds are closed before the
        // server's handlers go away.
        let kill_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < kill_deadline {
            if clone_pids
                .iter()
                .all(|&pid| !crate::utils::is_process_alive(pid))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let stragglers: Vec<u32> = clone_pids
            .iter()
            .copied()
            .filter(|&pid| crate::utils::is_process_alive(pid))
            .collect();
        if !stragglers.is_empty() {
            warn!("clone PIDs {:?} still running after SIGKILL", stragglers);
        }
    }

    // All clones are gone — now it is safe to stop the UFFD server.
    if !server_exited {
        server_cancel.cancel();
        match tokio::time::timeout(Duration::from_secs(10), &mut server_handle).await {
            Ok(Ok(Ok(()))) => info!("UFFD server stopped"),
            Ok(Ok(Err(e))) => warn!("UFFD server exited with error: {}", e),
            Ok(Err(e)) => warn!("UFFD server task join error: {}", e),
            Err(_) => warn!("UFFD server did not stop within 10s, continuing cleanup"),
        }
    }

    // Clean up socket file
    if let Err(e) = remove_serve_socket(&socket_path) {
        warn!(
            "failed to remove socket file {}: {}",
            socket_path.display(),
            e
        );
    } else {
        info!("socket file gone: {}", socket_path.display());
    }

    // Delete serve state
    if let Err(e) = state_manager.delete_state(&serve_id).await {
        warn!("failed to delete serve state {}: {}", serve_id, e);
    } else {
        info!("deleted serve state");
    }

    println!("Memory server stopped");

    Ok(())
}

/// The serve shutdown's step for one clone it listed: read the clone's state again under its
/// lock, and SIGTERM the clone's process from inside that lock if the state still names this
/// server and the process is alive and still an fcvm process (`is_clone_process`; state
/// files outlive crashed clones, so a recorded PID may belong to an unrelated process now).
/// Returns the PID it signalled.
///
/// The lock is what makes the check hold: a clone whose guest rebooted clears `serve_pid`
/// under the same lock before it relaunches from its own disk, so either this step signals
/// it first, while it still is this server's clone, or it reads the cleared state and leaves
/// it alone (#1078).
async fn stop_clone_if_still_served(
    state_manager: &crate::state::StateManager,
    vm_id: &str,
    serve_pid: u32,
    is_clone_process: impl FnOnce(u32) -> bool,
    signal: impl FnOnce(u32) -> Result<()>,
) -> Result<Option<u32>> {
    let clone_id = truncate_id(vm_id, 8).to_string();
    let decision = state_manager
        .with_locked_state(vm_id, |state| -> Result<Option<u32>> {
            if state.config.serve_pid != Some(serve_pid) {
                info!(
                    "clone {} no longer depends on this server (its guest rebooted); not stopping it",
                    clone_id
                );
                return Ok(None);
            }
            let Some(pid) = state.pid else {
                return Ok(None);
            };
            if !crate::utils::is_process_alive(pid) {
                debug!("clone {} (PID {}) already exited", clone_id, pid);
                return Ok(None);
            }
            if !is_clone_process(pid) {
                warn!(
                    "PID {} recorded for clone {} no longer belongs to an fcvm process (PID reuse), not signalling it",
                    pid, clone_id
                );
                return Ok(None);
            }
            info!("stopping clone {} (PID {})", clone_id, pid);
            signal(pid).with_context(|| format!("sending SIGTERM to clone PID {pid}"))?;
            Ok(Some(pid))
        })
        .await?;
    decision.unwrap_or(Ok(None))
}

/// Rebuild `HOST:GUEST[:ro]` volume specs and the portable flag from snapshot volume metadata.
///
/// Clones never go through the `podman run` path that populates `config.volumes` and
/// `config.portable_volumes`, but `snapshot create` builds a snapshot's volume metadata from
/// exactly those fields. Reconstructing them here ensures a snapshot taken from a clone
/// preserves the baseline's volume configuration.
fn volume_state_from_snapshot(
    volumes: &[crate::storage::snapshot::SnapshotVolumeConfig],
) -> (Vec<String>, bool) {
    let specs = volumes
        .iter()
        .map(|vol| {
            if vol.read_only {
                format!("{}:{}:ro", vol.host_path.display(), vol.guest_path)
            } else {
                format!("{}:{}", vol.host_path.display(), vol.guest_path)
            }
        })
        .collect();
    let portable = volumes.iter().any(|vol| vol.portable);
    (specs, portable)
}

/// Whether the guest's restore telemetry says its NFS identity renewal failed.
fn guest_nfs_renew_failed(guest_phases: Option<&str>) -> bool {
    guest_phases
        .and_then(|phases| serde_json::from_str::<serde_json::Value>(phases).ok())
        .and_then(|phases| phases.get("nfs_renew_failed").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

/// Run clone from snapshot
///
/// Two modes:
/// - `--pid <serve_pid>`: Clone via the UFFD serve process (lazy on-demand paging,
///   for multiple concurrent clones)
/// - `--snapshot <name>`: Clone directly from snapshot files (simpler, no serve process needed)
///
/// This is public so podman.rs can call it directly for cache hits.
pub async fn cmd_snapshot_run(mut args: SnapshotRunArgs) -> Result<()> {
    crate::cgroup::require_swap_disabled(args.no_swap)?;
    let Some(from) = args.from.take() else {
        return cmd_snapshot_run_attempt(args).await.result;
    };
    let fetched = super::snapshot_remote::fetch(&from, args.fetch_connections, true).await?;
    args.snapshot = Some(fetched.tag());
    args.memory_from = Some(fetched.socket());
    let ran = cmd_snapshot_run_attempt(args).await.result;
    fetched.end(ran).await
}

/// Result of a restore together with the identity of the exact snapshot
/// generation it loaded.  Podman cache invalidation needs this identity after
/// the shared generation lease is released so it cannot delete a replacement
/// installed under the same tag.
pub(crate) struct SnapshotRunAttempt {
    pub(crate) result: Result<()>,
    pub(crate) generation: Option<SnapshotGeneration>,
    /// What a restore for `podman prepare` (`SnapshotRunArgs::prepare`) installed.
    pub(crate) prepared: Option<super::podman::PreparedSnapshot>,
}

pub(crate) async fn cmd_snapshot_run_attempt(args: SnapshotRunArgs) -> SnapshotRunAttempt {
    let mut generation = None;
    let mut prepared = None;
    let result = cmd_snapshot_run_inner(
        args,
        &mut generation,
        &mut prepared,
        PortListeners::default(),
    )
    .await;
    SnapshotRunAttempt {
        result,
        generation,
        prepared,
    }
}

/// [`cmd_snapshot_run`] for a VM this process has just torn down to restore it:
/// `listeners` are the torn-down VM's published host listeners
/// (`NetworkManager::take_port_listeners`), which a routed clone listens on instead of
/// binding their addresses again, so those ports are never closed in between (#1025).
pub(crate) async fn cmd_snapshot_run_with_listeners(
    args: SnapshotRunArgs,
    listeners: PortListeners,
) -> Result<()> {
    crate::cgroup::require_swap_disabled(args.no_swap)?;
    let mut generation = None;
    let mut prepared = None;
    cmd_snapshot_run_inner(args, &mut generation, &mut prepared, listeners).await
}

/// The routed network a clone restores into, before its preflight and loopback
/// allocation: in restore mode, with this host's IPv6 resolver (`restore_resolvers`),
/// the snapshot's forwarded localhost ports, and the prefix this run was given.
fn routed_network_for_restore(
    vm_id: String,
    tap_device: String,
    port_mappings: Vec<crate::network::PortMapping>,
    meta: &crate::storage::SnapshotMetadata,
    ipv6_dns: Option<String>,
    restore_prefix: Option<String>,
    ipv6_address: Option<std::net::Ipv6Addr>,
) -> RoutedNetwork {
    let mut net = RoutedNetwork::new(vm_id, tap_device, port_mappings)
        .with_restore_mode()
        .with_ipv6_address(ipv6_address)
        .with_ipv6_dns(ipv6_dns)
        .with_forward_localhost(meta.forward_localhost.clone());
    if let Some(prefix) = restore_prefix {
        net = net.with_ipv6_prefix(prefix);
    }
    net
}

/// The resolvers a restore on this host gives its guest, chosen as a boot on this
/// host chooses them (`podman run`'s network setup and `build_runtime_boot_args`).
struct RestoreResolvers {
    /// The network mode's resolver: the source's --dns, else bridged mode's first
    /// host resolver, or routed mode's first IPv6 one or the AWS VPC resolver; rootless
    /// makes no choice.
    mode_server: Option<String>,
    /// This host's resolv.conf, narrowed for the mode (`GuestBootInputs::for_launch`).
    inputs: super::podman::GuestBootInputs,
}

/// `inputs` is this host's `GuestBootInputs`, resolved with the source's --dns and
/// narrowed for `mode`.
fn restore_resolvers(
    mode: FcNetworkMode,
    dns_override: Option<&str>,
    inputs: super::podman::GuestBootInputs,
) -> RestoreResolvers {
    let chosen = match mode {
        FcNetworkMode::Bridged => inputs.host_dns().into_iter().next(),
        // A host that names no IPv6 server and is in a VPC (`for_launch` left its one VPC
        // zone) has the resolver a boot's probe finds there, given without the probe.
        FcNetworkMode::Routed => crate::network::first_ipv6_nameserver(&inputs.dns).or_else(|| {
            (!inputs.dns_search().is_empty())
                .then(|| crate::network::AWS_VPC_IPV6_RESOLVER.to_string())
        }),
        FcNetworkMode::Rootless => None,
    };
    RestoreResolvers {
        mode_server: dns_override.map(str::to_string).or(chosen),
        inputs,
    }
}

impl RestoreResolvers {
    /// The resolvers the restore document gives the guest, or None to leave its
    /// resolv.conf as it is. None when a bridged or routed host has no resolver
    /// for the mode: a bridged boot would refuse to start, and a routed boot
    /// would probe the AWS VPC resolver, a 2 s timeout a restore does not pay.
    /// The pre-start key keeps such a host's resolvers
    /// (`FirecrackerConfig::restore_sets_resolvers`).
    fn guest_dns(&self, mode: FcNetworkMode) -> Option<super::podman::GuestDns> {
        if !matches!(mode, FcNetworkMode::Rootless) && self.mode_server.is_none() {
            return None;
        }
        Some(super::podman::guest_dns(
            self.mode_server.as_deref(),
            &self.inputs.host_dns(),
            &self.inputs.dns_search(),
        ))
    }
}

/// A restore's resolvers while the host's name servers are being asked which of them answer.
enum AskedResolvers {
    Known(RestoreResolvers),
    /// A rootless restore: its network takes the source's --dns or none, and only its
    /// document, which the guest reads once it runs, waits for the answers.
    Asked {
        dns_override: Option<String>,
        inputs: super::podman::AskedBootInputs,
    },
}

impl AskedResolvers {
    /// Waits for the answers when the network needs them: a bridged or routed one is given
    /// the first server that answers, and `checked` says that the servers are held against
    /// `--host-loopback-ports` before the network is made.
    async fn of(
        mode: FcNetworkMode,
        dns_override: Option<&str>,
        inputs: super::podman::AskedBootInputs,
        checked: bool,
    ) -> Self {
        if matches!(mode, FcNetworkMode::Rootless) && !checked {
            return Self::Asked {
                dns_override: dns_override.map(str::to_string),
                inputs,
            };
        }
        let given = inputs.answered().await.answering().for_launch(mode, &[]);
        Self::Known(restore_resolvers(mode, dns_override, given))
    }

    /// `RestoreResolvers::mode_server`, which the answers do not change in rootless mode.
    fn mode_server(&self) -> Option<&str> {
        match self {
            Self::Known(known) => known.mode_server.as_deref(),
            Self::Asked { dns_override, .. } => dns_override.as_deref(),
        }
    }

    fn known(&self) -> Option<&RestoreResolvers> {
        match self {
            Self::Known(known) => Some(known),
            Self::Asked { .. } => None,
        }
    }

    /// The resolvers of the restore document, or what gives them once the servers have
    /// answered (`restore_document_dns`).
    fn for_document(
        self,
        meta: &crate::storage::SnapshotMetadata,
        mode: FcNetworkMode,
    ) -> (
        Option<super::podman::GuestDns>,
        Option<super::common::LateGuestDns>,
    ) {
        use futures_util::FutureExt;
        match self {
            Self::Known(known) => (restore_document_dns(meta, &known, mode), None),
            Self::Asked { .. } if meta.known_dns_override().is_none() => (None, None),
            Self::Asked {
                dns_override,
                inputs,
            } => {
                let late = async move {
                    let given = inputs.answered().await.answering().for_launch(mode, &[]);
                    restore_resolvers(mode, dns_override.as_deref(), given).guest_dns(mode)
                };
                (None, Some(late.boxed().shared()))
            }
        }
    }
}

/// The resolvers the restore document gives the guest.
///
/// A snapshot that cannot say what its source's --dns was (a bridged or routed one
/// made before `dns_override` was recorded) gives none, which leaves the guest's
/// resolv.conf as it is, as every restore did when it was made: its recorded
/// resolver may be the source's --dns or the one its host chose, and rewriting
/// resolv.conf from it as an override would drop the search domains the guest
/// booted with.
fn restore_document_dns(
    meta: &crate::storage::SnapshotMetadata,
    resolvers: &RestoreResolvers,
    mode: FcNetworkMode,
) -> Option<super::podman::GuestDns> {
    meta.known_dns_override()?;
    resolvers.guest_dns(mode)
}

/// The health check a restored clone monitors: the one the restoring `podman` invocation
/// handed over, else the one the snapshot recorded.
pub(crate) fn restore_health_check(
    given: Option<&crate::cli::RestoreHealthCheck>,
    recorded_url: Option<&str>,
    recorded_timeout_secs: u64,
) -> crate::cli::RestoreHealthCheck {
    given
        .cloned()
        .unwrap_or_else(|| crate::cli::RestoreHealthCheck {
            url: recorded_url.map(str::to_string),
            timeout_secs: recorded_timeout_secs,
        })
}

/// The prefix a routed clone's address is derived from: the one this run was given
/// (`--ipv6-prefix` or FCVM_IPV6_PREFIX). Without one, routed networking detects the
/// host's own /64, as a fresh `podman run` does. The prefix belongs to the host that runs
/// the clone, so the one the snapshot was created under is never used (#1079). Other
/// network modes have none.
fn restore_ipv6_prefix(network_mode: FcNetworkMode, given: Option<&String>) -> Option<String> {
    match network_mode {
        FcNetworkMode::Routed => given.cloned(),
        FcNetworkMode::Bridged | FcNetworkMode::Rootless => None,
    }
}

/// Whether a clone takes the claim to record its generation's write set. One that cannot
/// record must not: the claimer is restored without a set, and a clone that never records
/// would leave every later restore of the generation on the provisional set. An `--exec`
/// clone returns before the recording, and under FCVM_STRACE_FC the VMM's PID is strace's.
fn clone_records_write_set(exec: bool, strace_fc: bool) -> bool {
    !exec && !strace_fc
}

/// The command a recording clone runs in its container for its write set: none unless it is
/// `serve`'s own (`--record-write-set`). A sandbox is made to run commands, and without one the
/// set lacks the pages that the first command of each sandbox writes, which then cost it a
/// copy-on-write fault each (#3176). Any other clone belongs to whoever started it, and nothing
/// is run in its container.
fn recorded_command(record_write_set: bool) -> Option<Vec<String>> {
    record_write_set.then(|| ["sh", "-c", "echo"].map(str::to_string).to_vec())
}

/// Runs [`recorded_command`] the way `serve` runs a client's, and says whether it succeeded.
async fn run_recorded_command(command: &[String], vsock_socket: &Path, vm_id: &str) -> bool {
    let ran = super::exec::run_exec_in_vm_captured_by(
        vsock_socket,
        command,
        true,
        vm_id,
        crate::storage::write_set::RECORD_AFTER,
    )
    .await;
    match ran {
        Ok(output) => {
            info!(
                exit_code = output.exit_code,
                "ran a command for the write set"
            );
            output.exit_code == 0
        }
        Err(error) => {
            info!(error = %format!("{error:#}"), "the command for the write set did not run");
            false
        }
    }
}

/// Reads a clone's write set from `source`, `after` from now. With a `command`, runs it then and
/// reads the set again, which adds what the command wrote. The first reading stands when the
/// command does not succeed within another `after`: in an image without a shell the guest falls
/// back to podman, whose pages (24 MiB) no other sandbox writes unless a client's command fails
/// there too. None once `cancel` is before the first reading.
async fn read_write_set<S: Send + 'static, T: Send + 'static>(
    source: S,
    read: fn(&mut S) -> Result<T>,
    after: Duration,
    cancel: &tokio_util::sync::CancellationToken,
    command: Option<impl std::future::Future<Output = bool>>,
) -> Option<Result<(S, T)>> {
    let read_now = |mut source: S| async move {
        tokio::task::spawn_blocking(move || {
            let set = read(&mut source);
            (source, set)
        })
        .await
        .context("reading the write set")
    };
    tokio::select! {
        _ = cancel.cancelled() => return None,
        _ = tokio::time::sleep(after) => {}
    }
    let (source, first) = match read_now(source).await {
        Ok((source, Ok(first))) => (source, first),
        Ok((_, Err(error))) | Err(error) => return Some(Err(error)),
    };
    let Some(command) = command else {
        return Some(Ok((source, first)));
    };
    let succeeded = tokio::select! {
        _ = cancel.cancelled() => false,
        ran = tokio::time::timeout(after, command) => ran.unwrap_or(false),
    };
    if !succeeded {
        info!("the write set is the one read before the command");
        return Some(Ok((source, first)));
    }
    Some(
        read_now(source)
            .await
            .map(|(source, second)| (source, second.unwrap_or(first))),
    )
}

/// The write set of the snapshot generation in `snapshot_dir`, whose memory image is
/// `memory`, for a File-backend restore on a Firecracker of version `firecracker`: None when
/// that build does not take `write_set_path` (or its version cannot be read), so the clone
/// neither records a set nor sends one.
fn write_set_for_restore(
    firecracker: Option<super::common::FirecrackerVersion>,
    snapshot_dir: &Path,
    memory: &Path,
) -> Option<crate::storage::write_set::Target> {
    if !firecracker.is_some_and(|version| version.write_set) {
        return None;
    }
    crate::storage::write_set::Target::at_restore(
        snapshot_dir,
        memory,
        &snapshot_dir.join("config.json"),
    )
    .map_err(|error| warn!(error = %format!("{error:#}"), "no write set for this restore"))
    .ok()
}

async fn cmd_snapshot_run_inner(
    mut args: SnapshotRunArgs,
    attempted_generation: &mut Option<SnapshotGeneration>,
    prepared_out: &mut Option<super::podman::PreparedSnapshot>,
    port_listeners: PortListeners,
) -> Result<()> {
    // Determine mode and get snapshot name
    let (snapshot_name, serve_pid, uffd_socket, serve_uffd_mode) = match (&args.pid, &args.snapshot)
    {
        (Some(pid), None) => {
            // UFFD mode: verify serve process is alive
            if !crate::utils::is_process_alive(*pid) {
                anyhow::bail!(
                    "serve process (PID {}) is not running - start with 'fcvm snapshot serve'",
                    pid
                );
            }

            // Load serve state by PID to get snapshot name
            let state_manager = StateManager::new(paths::state_dir());
            let serve_state = state_manager
                .load_state_by_pid(*pid)
                .await
                .context("loading serve process state - is serve running?")?;

            // The serve process decides how pages are materialised; the clone must ask
            // Firecracker for the matching backend or the handshake deadlocks (MINOR mode
            // sends the backing fd first, COPY mode does not).
            let mode = serve_state.config.uffd_mode.clone();

            // The serve socket is named after the serve process's (pid, start_time) — the
            // same identity `load_state_by_pid` just verified — so this rebuilds exactly
            // the path that server bound, and can never name a DIFFERENT server that
            // happens to have inherited the PID.
            let serve_start_time = serve_state.pid_start_time.ok_or_else(|| {
                anyhow::anyhow!("serve process state (PID {pid}) has no pid_start_time")
            })?;

            let name = serve_state
                .config
                .snapshot_name
                .ok_or_else(|| anyhow::anyhow!("serve process has no snapshot_name"))?;

            let socket = crate::uffd::UffdServer::socket_path_for(
                &paths::data_dir(),
                &name,
                *pid,
                serve_start_time,
            );

            info!("Cloning VM from serve PID {} (snapshot: {})", pid, name);
            (name, Some(*pid), Some(socket), mode)
        }
        (None, Some(name)) => {
            // Direct file mode: no serve process needed
            info!("Cloning VM directly from snapshot: {}", name);
            (name.clone(), None, None, None)
        }
        (None, None) => {
            anyhow::bail!("Either --pid or --snapshot must be specified");
        }
        (Some(_), Some(_)) => {
            // clap's conflicts_with should prevent this, but just in case
            anyhow::bail!("Cannot specify both --pid and --snapshot");
        }
    };
    validate_snapshot_name(&snapshot_name)?;
    let use_uffd = uffd_socket.is_some();

    let state_manager = StateManager::new(paths::state_dir());

    // Hold the per-snapshot lock SHARED from reading config.json until the restore has
    // opened memory.bin/vmstate.bin and reflinked disk.raw (released after
    // restore_from_snapshot below). Snapshot creators take the same lock exclusively
    // while atomically replacing the directory, so a concurrent re-create of this tag
    // can never swap generations under us mid-restore (mixed disk/memory) or remove
    // the directory between our reads.
    crate::paths::ensure_dir_async(paths::snapshot_dir())
        .await
        .context("creating snapshot directory")?;
    let (snapshot_shared_lock, overlay_base_lock) =
        super::snapshot_overlay::lock_for_run(&paths::snapshot_dir().join(&snapshot_name)).await?;
    failpoint::hit_async("restore.locked").await;

    // Load snapshot configuration
    let snapshot_manager = SnapshotManager::new(paths::snapshot_dir());
    let (mut snapshot_config, snapshot_generation) = snapshot_manager
        .load_snapshot_for_restore(&snapshot_name)
        .await
        .context("loading snapshot configuration")?;
    *attempted_generation = Some(snapshot_generation);
    if snapshot_config.kind != crate::storage::SnapshotKind::DiskOnly {
        snapshot_config.metadata.check_host_kernel(
            &snapshot_name,
            &crate::setup::rootfs::host_kernel_release()?,
        )?;
        snapshot_config
            .metadata
            .check_host_cpu(&snapshot_name, crate::utils::amd_host_cpu().as_ref())?;
    }

    // Which host directories this clone serves, settled before anything is allocated and
    // applied to the config every later step reads: the volume servers, the clone's own
    // state (so a snapshot of the clone records them), and a reboot plan.
    // Before anything is set up: a memory restore of an fc-agent that ignores the mode.
    if snapshot_config.kind != crate::storage::SnapshotKind::DiskOnly {
        restorable_thp_mode(
            &per_restore_setting(
                args.guest_thp.as_deref(),
                args.inherit_recorded_hook,
                snapshot_config.metadata.guest_thp.as_deref(),
            ),
            snapshot_config.metadata.guest_thp_restore,
            &snapshot_name,
        )?;
        holdable_clock(
            args.hold_wall_clock,
            snapshot_config.metadata.clock_hold_restore,
            &snapshot_name,
        )?;
    }
    crate::commands::proxy::apply_to_restore(&mut args, &mut snapshot_config.metadata)
        .with_context(|| format!("restoring snapshot '{snapshot_name}'"))?;
    // The clone's own limit from here on, for every path below that reads the arguments.
    args.host_loopback_ports = clone_host_loopback_ports(&args, &snapshot_config.metadata)?;
    let recorded_volumes = snapshot_config.metadata.volumes.clone();
    snapshot_config.metadata.volumes = clone_volumes(&recorded_volumes, &args.map)?;
    // A moved directory must hold every file the snapshot's guest holds in that volume: a
    // restore answers EIO for one it cannot find (#2239).
    if let Some(generation) = snapshot_config.memory_path.parent() {
        let missing = moved_volumes_missing_paths(&recorded_volumes, &args.map, generation);
        if !missing.is_empty() {
            let named: Vec<String> = missing
                .iter()
                .map(|(volume, path)| format!("{volume}/{path}"))
                .collect();
            bail!(
                "--map: the snapshot's guest holds {}, which the directory given for {} lacks. \
                 A moved read-only map must hold every file the guest held at the snapshot",
                named.join(", "),
                missing[0].0
            );
        }
    }

    // Where this clone publishes its ports, settled before anything is allocated: a
    // --publish the snapshot cannot serve fails here with nothing to clean up.
    let port_mappings = clone_port_mappings(
        &snapshot_config.metadata,
        &args.publish,
        snapshot_config.kind == crate::storage::SnapshotKind::DiskOnly,
    )?;
    if !args.proxy.is_empty() {
        crate::commands::proxy::require_publishable(&crate::network::GuestPort::of(
            &port_mappings,
        ))?;
    }
    crate::network::require_routed_for_address(
        snapshot_config.metadata.network_mode,
        args.ipv6_address,
    )?;

    // Construct signal streams synchronously before either restore path can
    // allocate clone state.  Installing them inside a spawned task leaves the
    // process's default SIGTERM disposition live until that task first polls.
    //
    // The gate is created cancelled when this process was already asked to shut
    // down: `podman run` takes a cache hit through here, and a signal its own
    // handler received before this point would otherwise reach no gate this
    // restore checks (`common::ShutdownRegistry`, issue 1162).
    let lifecycle_gate = super::common::LifecycleReadyGate::new();
    let cancel = lifecycle_gate.cancellation_token();
    let mut sigterm = signal(SignalKind::terminate()).context("installing SIGTERM handler")?;
    let mut sigint = signal(SignalKind::interrupt()).context("installing SIGINT handler")?;
    tokio::spawn(async move {
        let signal_name = tokio::select! {
            _ = sigterm.recv() => "SIGTERM",
            _ = sigint.recv() => "SIGINT",
        };
        super::common::request_process_shutdown();
        info!("received {signal_name}, shutting down VM");
    });
    if cancel.is_cancelled() {
        info!(snapshot = %snapshot_name, "shutdown requested before the restore began");
        bail!("interrupted by signal before snapshot restore");
    }
    refuse_write_set_probe(
        args.write_set_probe,
        snapshot_config.kind,
        snapshot_config.metadata.guest.runs_fc_agent(),
        &snapshot_name,
    )?;
    let arriving_memory = match (&args.memory_from, &args.memory_base) {
        (Some(from), _) => Some((
            from.clone(),
            arriving_memory_runs(&snapshot_config, &snapshot_name, "--memory-from")?,
        )),
        (None, Some(_)) => {
            check_memory_base(&snapshot_config, &snapshot_name)?;
            None
        }
        (None, None) => {
            crate::storage::disk::ensure_memory_file_present(
                &snapshot_config.memory_path,
                &snapshot_name,
            )?;
            None
        }
    };
    anyhow::ensure!(
        snapshot_config.overlay_of.is_none() || !args.take_cached_disk,
        "--take-cached-disk: the disk of {snapshot_name} is that of the snapshot it was made from, \
         and what changed is only on the VM's copy"
    );
    super::snapshot_overlay::ensure_base(&snapshot_config, &snapshot_name)?;
    // The --pid (UFFD) and --snapshot (direct memory restore) paths both resume
    // from a memory image; a disk-only tag has none — it cold-boots a fresh VM
    // from the captured disk instead. Dispatch to that path before any
    // memory-restore setup runs (and hand off the dir lock so the reflink is
    // protected against a concurrent re-create of the tag).
    if snapshot_config.kind == crate::storage::SnapshotKind::DiskOnly {
        anyhow::ensure!(
            args.record_disk_reads.is_none(),
            "--record-disk-reads needs a snapshot with memory, and '{snapshot_name}' has only a disk"
        );
        return cmd_snapshot_run_disk_only(
            snapshot_name,
            snapshot_config,
            args,
            port_mappings,
            snapshot_shared_lock,
            lifecycle_gate,
        )
        .await;
    }
    // A raw guest (no fc-agent) has none of the listeners and handshakes below: it
    // restores, resumes, and is published when its RDP stack answers.
    if !snapshot_config.metadata.guest.runs_fc_agent() {
        return cmd_snapshot_run_raw(
            snapshot_name,
            snapshot_config,
            args,
            port_mappings,
            snapshot_shared_lock,
            lifecycle_gate,
        )
        .await;
    }

    info!(
        snapshot = %snapshot_name,
        image = %snapshot_config.metadata.image,
        vcpu = snapshot_config.metadata.vcpu,
        mem_mib = snapshot_config.metadata.memory_mib,
        "loaded snapshot configuration"
    );

    let (mut runtime_config, firecracker_choice) = snapshot_restore_runtime_config(
        &args,
        snapshot_config.metadata.kernel_profile.as_deref(),
        snapshot_config.metadata.firecracker_bin.as_deref(),
    )
    .await?;
    // Before any host state changes (reclaim, the clone's owner record, a GPU prefill): a
    // restore that must be confined and cannot be is refused here. The Firecracker
    // arguments are the ones the restore will launch with, a kernel profile's included.
    let decision = crate::confine::resolve(&crate::confine::Request {
        flag: args.confine,
        backend: snapshot_config.metadata.hypervisor,
        network: snapshot_config.metadata.network_mode.into(),
        firecracker_args: runtime_config.effective_firecracker_args().as_deref(),
        unsupported: None,
        kernel_profile: snapshot_config.metadata.kernel_profile.as_deref(),
        passthrough_devices: args.gpu.len(),
    })?;
    crate::commands::common::require_confined_filter(&decision, &runtime_config)?;

    // The resolvers a boot on this host would give the guest. A silent one costs 100 ms, so
    // they are asked here, beside the restore, which takes the answers in `resolvers` below.
    let asked = super::podman::GuestBootInputs::ask(
        snapshot_config.metadata.source_dns_override(),
        &runtime_config,
        snapshot_config.metadata.network_mode,
    );

    // Generate VM ID and name. Restored VMs always get a FRESH vm_id and a
    // fresh state file (vsock_epoch starts at 0) — including the podman-run
    // snapshot-miss path, which tears its throwaway VM down (deleting its
    // state) and relaunches through here. No pre-restore exec session can
    // reference this state file, so restore needs no vsock-epoch bump.
    //
    // What VMs of processes killed without teardown left on the host goes first. The
    // clone's data directory is recorded before anything creates it, so a SIGKILLed
    // clone leaves it to the next sweep to reclaim (crate::reclaim).
    crate::reclaim::reclaim_abandoned_if_due().await;
    let vm_id = generate_vm_id();
    let reclaim_owner = crate::reclaim::Owner::begin_vm(&vm_id)?;
    let vm_dirs = paths::VmDirs::for_start(&vm_id)?;
    reclaim_owner.record(crate::reclaim::Resource::RuntimeDir {
        path: vm_dirs.runtime.clone(),
    })?;
    reclaim_owner.record(crate::reclaim::Resource::RuntimeDir {
        path: vm_dirs.disk.clone(),
    })?;
    // A GPU restore's hugepage prefill starts here, as soon as the restore's Firecracker is
    // known, beside the checks and the clone's setup (its state, volume servers and network);
    // the memory backend below waits for it. Only a direct Firecracker restore prefills. GPUs
    // or a map count that cannot be read are left to the steps below, which fail the restore
    // with them; a restore that stops before the backend drops the prefill (`EarlyPrefill`).
    let mut early_prefill: Option<EarlyPrefill> = None;
    let early_gpus = crate::gpu::canonical_sbdfs(&args.gpu).unwrap_or_default();
    if uffd_socket.is_none()
        && arriving_memory.is_none()
        && snapshot_config.metadata.hypervisor == crate::hypervisor::Backend::Firecracker
    {
        if let Ok(map_count) = restore_map_count_shortfall(
            &snapshot_config.metadata,
            args.mem.unwrap_or(snapshot_config.metadata.memory_mib),
        ) {
            let direct_memory = direct_restore_memory(
                args.hugepages.unwrap_or(snapshot_config.metadata.hugepages),
                runtime_config
                    .effective_firecracker_args()
                    .as_deref()
                    .is_some_and(crate::setup::firecracker_args_enable_nv2),
                std::env::var("FCVM_FORCE_UFFD").is_ok(),
                args.write_set_probe,
                map_count,
            );
            if prefill_gpu_memory(
                &early_gpus,
                direct_memory,
                snapshot_config.metadata.balloon_free_page_reporting,
            ) && restore_vmm_accepts_prefilled(
                &runtime_config,
                snapshot_config.metadata.kernel_profile.as_deref(),
                direct_memory,
            ) {
                early_prefill = Some(EarlyPrefill::start(
                    early_gpus.clone(),
                    snapshot_config.memory_path.clone(),
                ));
            }
        }
    }

    // A clone that reboots in place cold-boots with its profile's driver image. The
    // restore itself never needs it (Firecracker reopens the drive the snapshot
    // recorded), so an image that is missing or does not resolve leaves the reboot
    // without one instead of failing the restore.
    runtime_config.gpu_driver_image = crate::setup::nvidia::reboot_driver_image(
        snapshot_config
            .metadata
            .kernel_profile
            .as_deref()
            .unwrap_or("default"),
    )
    .and_then(|path| match crate::commands::common::GpuDriverImage::at(path) {
        Ok(driver) => Some(driver),
        Err(error) => {
            warn!(error = %format!("{error:#}"), "a reboot of this clone gets no NVIDIA driver image");
            None
        }
    });
    let vm_name = args
        .name
        .clone()
        .unwrap_or_else(|| default_clone_name(&snapshot_name, &vm_id));

    // Validate VM name (whether user-provided or auto-generated)
    validate_vm_name(&vm_name).context("invalid VM name")?;

    state_manager.init().await?;

    let mut vm_state = VmState::new(
        vm_id.clone(),
        snapshot_config.metadata.image.clone(),
        args.cpu.unwrap_or(snapshot_config.metadata.vcpu),
        args.mem.unwrap_or(snapshot_config.metadata.memory_mib),
    );
    vm_state.name = Some(vm_name.clone());
    vm_state.confinement = decision.confinement().cloned();

    // Save snapshot tracking info in clone state
    vm_state.config.snapshot_name = Some(snapshot_name.clone());
    vm_state.config.snapshot_generation = Some(snapshot_config.generation_id);
    vm_state.config.overlay_base = super::snapshot_overlay::base_of(&snapshot_config)?;
    vm_state.config.process_type = Some(crate::state::ProcessType::Clone);
    vm_state.config.serve_pid = serve_pid; // Track which serve spawned us (None for direct mode)
    vm_state.config.labels = super::podman::parse_labels(&args.label);

    // Carry the snapshot's volume metadata into the clone's state so a `snapshot create`
    // taken from this clone records the same volumes as the baseline.
    let (volume_specs, portable_volumes) =
        volume_state_from_snapshot(&snapshot_config.metadata.volumes);
    vm_state.config.volumes = volume_specs;
    vm_state.config.portable_volumes = portable_volumes;
    vm_state.config.guest_protocols = snapshot_config.clone_guest_protocols();
    // Same for the boot-plan fields: a snapshot taken FROM this clone must record
    // the original kernel profile / image device, or grand-clones lose them.
    // The balloon record is one of them for a Cloud Hypervisor clone: a snapshot
    // taken of that clone copies it from here. A Firecracker restore replaces it
    // with what its VMM reports. The free page reporting switch has no line here:
    // Cloud Hypervisor is refused the switch, so off, which the state starts
    // with, is right for the only clone that keeps this copy.
    vm_state.config.balloon_mib = snapshot_config.metadata.balloon_mib;
    vm_state.config.kernel_profile = snapshot_config.metadata.kernel_profile.clone();
    vm_state.config.drive_queues = snapshot_config.metadata.drive_queues;
    vm_state.config.image_mode = snapshot_config.metadata.image_mode.clone();
    vm_state.config.image_disk_path = snapshot_config.metadata.image_disk_path.clone();
    vm_state.config.image_disk_identity = snapshot_config.metadata.image_disk_identity.clone();
    vm_state.config.image_disk_pmem = snapshot_config.metadata.image_disk_pmem;
    // Refuse to restore against a REBUILT image disk before any side effects:
    // the snapshot's provisioned container references layer link IDs from one
    // specific build (see SnapshotMetadata::image_disk_identity). The error is
    // classified as a snapshot-load failure, so the podman hit path
    // invalidates this snapshot and falls back to a fresh boot.
    let mut image_disk_lock = None;
    if let (Some(disk), Some(expected)) = (
        snapshot_config.metadata.image_disk_path.as_deref(),
        snapshot_config.metadata.image_disk_identity.as_deref(),
    ) {
        image_disk_lock = super::common::unless_cancelled(
            Some(&cancel),
            "the lock of the image disk",
            super::podman::lock_incomplete_image_disk(disk),
        )
        .await?;
        crate::utils::verify_image_disk_identity(disk, expected)?;
    }
    // Firecracker reopens each pmem store entry at its recorded path on load, and the
    // guest's cached view of each filesystem is in the memory image. Refuse an entry
    // that is gone or was replaced before any side effects; the podman hit path
    // classifies this as unusable and falls back to a fresh boot.
    crate::storage::pmem::check_snapshot_pmem_images(
        &paths::data_dir(),
        &snapshot_config.metadata.pmem_devices,
    )?;
    vm_state.config.pmem_devices = snapshot_config.metadata.pmem_devices.clone();
    // The clone runs the same VMM that created the snapshot (the memory image format is
    // VMM-specific). Recorded so `fcvm ls` and any later snapshot of the clone are correct.
    vm_state.config.hypervisor = snapshot_config.metadata.hypervisor;
    // --gpu devices are attached by the snapshot load. The host side is checked before
    // any side effects, so a host that is not ready fails with what to fix.
    let gpus = crate::gpu::canonical_sbdfs(&args.gpu)?;
    // The VM's lease on each GPU, taken before its quarantine check and held to the
    // end of this function, after the clone's VMM is gone: no scrub can start
    // between the check and the load opening the GPU, or while the clone runs.
    let mut _gpu_leases = Vec::with_capacity(gpus.len());
    if !gpus.is_empty() {
        anyhow::ensure!(
            snapshot_config.metadata.hypervisor == crate::hypervisor::Backend::Firecracker,
            "--gpu is not supported for a Cloud Hypervisor snapshot: fcvm attaches GPUs only \
             on a Firecracker restore"
        );
        crate::gpu::require_pci_transport(runtime_config.effective_firecracker_args().as_deref())?;
        // Whether the snapshot's driver image runs these GPUs is not checked here: the
        // clone restores the image recorded in the snapshot, whose module type the
        // current profile does not determine. The guest's attach fails closed instead.
        for sbdf in &gpus {
            _gpu_leases.push(
                crate::gpu::check_host_device(
                    Path::new("/sys"),
                    Path::new("/dev"),
                    &crate::gpu::scrub::state_dir(),
                    sbdf,
                )?
                .lease,
            );
        }
    }
    check_parked_gpus(snapshot_config.metadata.parked_gpus, &gpus)?;
    vm_state.config.gpus = gpus.clone();

    // The GPUs' handoff, their clean tokens and their reset, taken before anything else this
    // restore does, so the GPU's own memory clear after the reset overlaps the prefill and the
    // load instead of the guest's GPU phase (src/gpu/reset.rs).
    let mut gpu_handoff: Option<crate::gpu::scrub::GpuHandoff> = None;
    let mut gpus_host_scrubbed = false;
    // Declared after the leases and the handoff, so on any way out it is dropped (and its thread
    // waited for) before they are released.
    let mut gpu_reset: Option<crate::gpu::reset::EarlyReset> = None;
    if !gpus.is_empty() {
        let state_dir = crate::gpu::scrub::state_dir();
        // Held until the load has opened the GPUs (dropped after `restore_from_snapshot`
        // below), so no other restore of these GPUs can take or use one between the token
        // (or the reset) and the open. The wait runs on a blocking thread: another restore of
        // the same GPU in this process (`fcvm serve`) must keep its runtime threads to finish
        // its load and let go.
        let begun = {
            let (state_dir, gpus) = (state_dir.clone(), gpus.clone());
            tokio::task::spawn_blocking(move || crate::gpu::scrub::begin_handoff(&state_dir, &gpus))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result)
        };
        gpu_handoff = Some(begun?);
        let handoff = gpu_handoff.as_ref().expect("just taken");
        // Every GPU a host scrub cleared, with no VM given it since: the guest's scrub would
        // zero memory that is already zero. Every token is taken, not only up to the first
        // missing one: a GPU this VM gets must not keep a token that tells the next VM it is
        // clean. A token that cannot be voided stops the restore before any GPU is opened.
        let taken: Result<Vec<crate::gpu::scrub::Vouched>> = _gpu_leases
            .iter()
            .zip(&gpus)
            .map(|(lease, sbdf)| {
                crate::gpu::scrub::take_clean_token(&state_dir, sbdf, lease, handoff)
            })
            .collect();
        let taken = taken?;
        gpus_host_scrubbed = taken
            .iter()
            .all(|&says| says == crate::gpu::scrub::Vouched::Cleared);
        // A root restore resets the GPUs now (unless one was reset since its last VM) and keeps
        // the open from resetting them again; a rootless one cannot, and leaves it to the open.
        if nix::unistd::geteuid().is_root() {
            gpu_reset = Some(crate::gpu::reset::EarlyReset::start(
                gpus.iter().cloned().zip(taken).collect(),
            )?);
        }
    }

    // Setup paths: sockets in the runtime directory, disks and logs in the disk directory.
    let paths::VmDirs {
        runtime: data_dir,
        disk: disk_dir,
    } = vm_dirs;
    let mut setup = CloneSetupResources::new(vm_id.clone(), data_dir.clone(), disk_dir.clone());

    // Every fallible operation after setup ownership begins must use this
    // funnel.  It waits for the complete teardown transaction before returning
    // the original error, and reports a cleanup failure as additional context.
    // Set when the restore's guest memory comes from the hugepage spare pool: the pool is
    // refilled for this node and size once the clone is acknowledged, or when the setup
    // fails after it took the memory.
    let mut prefilled_restore: Option<SpareGate> = None;
    macro_rules! setup_try {
        ($result:expr) => {
            match $result {
                Ok(value) => value,
                Err(error) => {
                    let error =
                        setup_failure_error(error, setup.cleanup_failed(&state_manager).await);
                    // The pool slot of a prefill the restore took goes back; an early
                    // prefill it never waited for gives its own back when it is dropped.
                    if let Some(gate) = prefilled_restore.take() {
                        gate.give_up();
                    }
                    return Err(error);
                }
            }
        };
    }

    // A clone that publishes ports on a loopback address of its own leases the address
    // before its first state is written, so that state carries it: the published port
    // listens before the restore writes the state again (`restore.post_network_pre_resume`
    // holds there), and whoever lists the clone in between must find where it listens.
    let leases_loopback_ip = match snapshot_config.metadata.network_mode {
        FcNetworkMode::Rootless => true,
        FcNetworkMode::Routed => RoutedNetwork::mappings_need_loopback_ip(&port_mappings),
        FcNetworkMode::Bridged => false,
    };
    let loopback_lease = if leases_loopback_ip {
        Some(setup_try!(state_manager
            .lease_loopback_ip_for_claim(&mut vm_state)
            .context("allocating loopback IP")))
    } else {
        None
    };

    // The clone's first state is written here, under its name, and refused when a
    // live VM already has that name. It records the clone's runtime directory from the
    // start: the memory server writes why it refused or killed this clone's VMM there.
    vm_state.config.vm_runtime_dir = Some(data_dir.clone());
    vm_state.config.vm_disk_dir = Some(disk_dir.clone());
    setup_try!(state_manager
        .claim_name(&mut vm_state)
        .await
        .context("claiming the VM name"));
    // The state holds the address now, and gives it back when it is deleted.
    if let Some(lease) = loopback_lease {
        lease.keep();
    }

    setup_try!(paths::create_vm_runtime_dir(&vm_id)
        .await
        .context("creating VM data directory"));

    let socket_path = data_dir.join("firecracker.sock");

    match &uffd_socket {
        Some(socket) => info!(
            uffd_socket = %socket.display(),
            serve_pid = serve_pid.unwrap_or_default(),
            "connecting to memory server"
        ),
        None => info!(
            memory_file = %snapshot_config.memory_path.display(),
            "loading memory directly from file"
        ),
    }

    // Setup VolumeServers for clones if snapshot has volumes
    //
    // Per-clone vsock sockets:
    // - Firecracker's vmstate.bin stores the baseline's vsock uds_path
    // - Multiple clones from the same snapshot would all try to bind() to the same path
    // - This causes "Address in use" errors for all but the first clone
    //
    // So each clone's sockets land at clone_vsock_base. The snapshot load points the
    // vsock device there (Firecracker 1.16.0 and later). Before that, the clone's
    // Firecracker runs in a mount namespace that bind-mounts clone_vsock_base's
    // directory over the baseline's, so the embedded path resolves there. VolumeServers
    // listen on the clone's actual socket paths.
    //
    // `--vsock-dir` puts clone_vsock_base in a caller-owned directory so the clone's
    // listener lands at a predictable path; cache hits and clones honor the flag rather
    // than silently ignoring it.
    let clone_vsock_base = setup_try!(clone_vsock_base(args.vsock_dir.as_deref(), &data_dir).await);
    // Persist the clone's actual host-side socket before restore publishes its
    // state; snapshot control must address this socket. The recorded source
    // starts as the snapshot's embedded path, and the restore replaces it with
    // this socket when the load overrides the vsock path.
    vm_state.config.vsock_socket_path = Some(clone_vsock_base.clone());
    vm_state.config.source_vsock_socket_path =
        Some(snapshot_config.source_vsock_socket_path.clone());

    // Build VolumeConfigs from snapshot metadata and spawn VolumeServers
    let metadata = &snapshot_config.metadata;
    // Everything the guest has mounted, from what the snapshot recorded: its maps, disks,
    // pmem devices, NFS shares and, for an image in overlay mode, the image store.
    let image_store = (metadata.image_mode.as_deref() == Some("overlay")
        && metadata.image_disk_path.is_some())
    .then_some([
        crate::commands::podman::IMAGE_STORE_MOUNT_POINT,
        crate::commands::podman::IMAGE_STORE_RAW_MOUNT_POINT,
    ]);
    let mount_paths: Vec<std::path::PathBuf> = metadata
        .volumes
        .iter()
        .map(|vol| vol.guest_path.as_str())
        .chain(metadata.extra_disks.iter().map(|d| d.mount_path.as_str()))
        .chain(metadata.pmem_devices.iter().map(|d| d.mount_path.as_str()))
        .chain(metadata.nfs_shares.iter().map(|s| s.mount_path.as_str()))
        .chain(image_store.into_iter().flatten())
        .map(std::path::PathBuf::from)
        .collect();
    let volume_configs: Vec<VolumeConfig> = metadata
        .volumes
        .iter()
        .map(|vol| VolumeConfig {
            host_path: vol.host_path.clone(),
            guest_path: vol.guest_path.clone().into(),
            read_only: vol.read_only,
            port: vol.vsock_port,
            portable: vol.portable,
            mount_points: crate::volume::mount_points_inside(
                std::path::Path::new(&vol.guest_path),
                mount_paths.iter().map(std::path::PathBuf::as_path),
            ),
        })
        .collect();

    // Load each volume's serialized inode table from the snapshot. The clone's volume servers
    // restore from it, so the inodes and handles the guest held at the snapshot keep naming the
    // same files (#1684).
    let snap_dir = snapshot_config
        .memory_path
        .parent()
        .expect("snapshot memory_path must have parent");
    let mut inode_tables: Vec<Option<String>> = Vec::with_capacity(volume_configs.len());
    for vol in &snapshot_config.metadata.volumes {
        let table_path = snap_dir.join(crate::volume::inode_table_file_name(vol.vsock_port));
        let table = tokio::fs::read_to_string(&table_path).await.ok();
        if table.is_some() {
            info!(port = vol.vsock_port, "loaded inode table from snapshot");
        } else {
            warn!(
                port = vol.vsock_port,
                path = %table_path.display(),
                "snapshot has no inode table for this volume; inodes the guest held at the \
                 snapshot will answer an error in this clone"
            );
        }
        inode_tables.push(table);
    }

    setup.volume_servers = Some(setup_try!(crate::volume::spawn_volume_servers_with_tables(
        &volume_configs,
        &clone_vsock_base,
        &inode_tables,
    )
    .await
    .context("spawning VolumeServers for clone")));

    // Setup TTY/output socket paths (inherited from snapshot metadata)
    let tty_mode = snapshot_config.metadata.tty;
    let interactive = snapshot_config.metadata.interactive;
    let non_blocking_output = args.non_blocking_output;
    let tty_socket_path = format!("{}_{}", clone_vsock_base.display(), VSOCK_TTY_PORT);
    let output_socket_path = format!("{}_{}", clone_vsock_base.display(), VSOCK_OUTPUT_PORT);

    // For TTY mode, we spawn a blocking thread that handles the TTY I/O
    // This must be set up BEFORE VM starts so we're ready to accept connection
    if tty_mode {
        let socket_path = tty_socket_path.clone();
        let tty_cancel = setup.tty_cancel.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        setup.tty_handle = Some(std::thread::spawn(move || {
            super::tty::run_tty_session_cancellable(
                &socket_path,
                true,
                interactive,
                tty_cancel,
                Some(ready_tx),
            )
        }));
        let tty_ready =
            tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(5)))
                .await
                .context("joining clone TTY listener readiness wait")
                .and_then(|result| result.context("waiting for clone TTY listener readiness"))
                .and_then(|result| result.map_err(anyhow::Error::msg));
        setup_try!(tty_ready);
    }

    // For non-TTY mode, use async output listener.
    // The reconnect_notify is fired after restore_from_snapshot() to signal the output
    // listener to drop its dead vsock stream and re-accept. Without this, the listener
    // stays stuck reading from the old (dead) connection after VM resume resets vsock.
    let output_reconnect = Arc::new(tokio::sync::Notify::new());
    // Channel to know when fc-agent's output connection arrives (gates health monitor)
    let (output_connected_tx, mut output_connected_rx) = tokio::sync::oneshot::channel();
    // A prepare's stdout carries only its JSON record, so the container's output goes to
    // the VM's directory and teardown copies it out, as on a cold prepare.
    let (log_tx, container_log) = if args.prepare.is_some() && !tty_mode {
        let (tx, _) = tokio::sync::broadcast::channel::<super::podman::LogLine>(1000);
        let writer = super::podman::ContainerLogWriter::spawn(tx.subscribe(), &disk_dir);
        (Some(tx), Some(writer))
    } else {
        (None, None)
    };
    if !tty_mode {
        let socket_path = output_socket_path.clone();
        let vm_id_clone = vm_id.clone();
        let reconnect = output_reconnect.clone();
        let emit_output = args.prepare.is_none();
        let drain = container_log
            .as_ref()
            .map(|writer| writer.listener_drain.clone());
        setup.output_handle = Some(tokio::spawn(async move {
            match run_output_listener(
                &socket_path,
                &vm_id_clone,
                log_tx,
                reconnect,
                non_blocking_output,
                emit_output,
                Some(output_connected_tx),
                drain,
            )
            .await
            {
                Ok(()) => {}
                Err(e) => {
                    tracing::warn!("Output listener error: {}", e);
                }
            }
        }));
    }

    // Network mode inherited from snapshot metadata
    let network_mode = snapshot_config.metadata.network_mode;

    // Start egress proxy for rootless mode only
    if matches!(network_mode, FcNetworkMode::Rootless) {
        let socket_path = clone_vsock_base.clone();
        let reach = crate::network::HostReach {
            loopback_ports: args.host_loopback_ports.clone(),
            metadata: args.allow_host_metadata,
            elsewhere: !args.proxy.is_empty(),
        };
        setup.egress_proxy_handle =
            Some(crate::companion::spawn_task("egress proxy", async move {
                crate::network::egress_proxy::run_egress_proxy(&socket_path, reach).await
            }));
    }

    // Setup networking - use saved network config from snapshot
    // Bridged and routed re-derive this from the namespace they reserve (see
    // network::names); read the settled name back from network_config.
    let tap_device = format!("tap-{}", truncate_id(&vm_id, 8));

    // Extract guest_ip from snapshot metadata for network config reuse
    let saved_network = &snapshot_config.metadata.network_config;

    // Bridged/routed mode requires root for iptables and network namespace setup
    if matches!(network_mode, FcNetworkMode::Bridged | FcNetworkMode::Routed)
        && !nix::unistd::geteuid().is_root()
    {
        setup_try!(Err(anyhow::anyhow!(
            "Bridged/routed networking requires root. Either:\n  \
             - Run with sudo: sudo fcvm snapshot run ...\n  \
             - Use rootless mode (create baseline with --network rootless)"
        )));
    }
    // Rootless with sudo is pointless - bridged would be faster
    if matches!(network_mode, FcNetworkMode::Rootless) && nix::unistd::geteuid().is_root() {
        warn!(
            "Running rootless mode as root is unnecessary. \
             Consider creating the baseline with --network bridged or --network routed for better performance."
        );
    }

    let restore_prefix = restore_ipv6_prefix(network_mode, args.ipv6_prefix.as_ref());
    // The network is given the mode's resolver, and the restore document gives the guest
    // all of them (`RestoreIdentity::dns`): the snapshot's are the preparing host's, which
    // another host's network may not reach.
    let resolvers = AskedResolvers::of(
        network_mode,
        snapshot_config.metadata.source_dns_override(),
        asked,
        args.host_loopback_ports.is_some(),
    )
    .await;
    let mode_server = resolvers.mode_server().map(str::to_string);
    if let (Some(limit), Some(dns)) = (
        &args.host_loopback_ports,
        resolvers
            .known()
            .and_then(|known| restore_document_dns(&snapshot_config.metadata, known, network_mode)),
    ) {
        setup_try!(limit.check_resolvers(&dns.servers));
    }
    // Handed-over listeners serve routed mode and the rootless TUN stack; bridged mode
    // and pasta close them.
    let mut port_listeners = Some(port_listeners);
    // Setup networking based on mode - reuse guest_ip from snapshot if available
    let network: Box<dyn NetworkManager> = match network_mode {
        FcNetworkMode::Bridged => {
            let mut net =
                BridgedNetwork::new(vm_id.clone(), tap_device.clone(), port_mappings.clone())
                    .with_dns_server(mode_server.clone())
                    .with_restore_udp_gate();
            // If snapshot has saved network config with guest_ip, use it
            if let Some(ref guest_ip) = saved_network.guest_ip {
                net = net.with_guest_ip(guest_ip.clone());
                info!(
                    guest_ip = %guest_ip,
                    "clone will use same network config as snapshot"
                );
            }
            Box::new(net)
        }
        FcNetworkMode::Routed => {
            let mut net = routed_network_for_restore(
                vm_id.clone(),
                tap_device.clone(),
                port_mappings.clone(),
                &snapshot_config.metadata,
                mode_server.clone(),
                restore_prefix.clone(),
                args.ipv6_address,
            )
            .with_publish_limit_per_source(args.publish_limit_per_source.map(|n| n as usize))
            .with_port_listeners(port_listeners.take().unwrap_or_default());
            setup_try!(net
                .preflight_check()
                .context("routed mode preflight check failed"));
            if net.needs_loopback_ip() {
                let loopback_ip = setup_try!(vm_state.config.network.loopback_ip.clone().context(
                    "a routed clone with a port on its loopback address has no address \
                     leased before its name claim"
                ));
                net = net.with_loopback_ip(loopback_ip);
            }
            Box::new(net)
        }
        FcNetworkMode::Rootless => {
            // Leased before the name claim, whose state write carries it.
            let loopback_ip =
                setup_try!(vm_state.config.network.loopback_ip.clone().context(
                    "a rootless clone has no loopback address leased before its name claim"
                ));

            // With bridge mode, guest IP is always 10.0.2.100 on pasta network
            // Each clone runs in its own namespace, so no IP conflict.
            //
            // The clone's pasta is wired for the source's --dns, which the reboot
            // plan also re-bakes into the guest's resolv.conf. A golden made with
            // --dns 10.0.2.2 restores with pasta's DNS special case off, so its
            // guests keep reaching the host loopback service the golden was
            // recorded against.
            // A clone may run in a pooled namespace (`crate::netpool`) when its VMM takes the
            // namespace's TAP as an inherited queue: a pooled TAP is attached once, by its
            // holder, and cannot be attached by name. That is Firecracker built from
            // ejc3/firecracker with `tap-fd` in its version.
            let vmm_takes_a_tap_queue = super::common::vmm_takes_a_tap_queue(
                snapshot_config.metadata.hypervisor,
                super::common::find_firecracker_with_version(&runtime_config)
                    .ok()
                    .map(|(_, version)| version),
            );
            let net = PastaNetwork::new(vm_id.clone(), tap_device.clone(), port_mappings.clone())
                .with_loopback_ip(loopback_ip)
                .with_dns_server(mode_server.clone())
                .with_host_loopback_ports(args.host_loopback_ports.clone())
                .with_host_metadata(args.allow_host_metadata)
                .with_restore_mode()
                .with_publish_limit_per_source(args.publish_limit_per_source.map(|n| n as usize))
                .with_port_listeners(port_listeners.take().unwrap_or_default())
                .with_pooling(clone_may_pool(
                    vmm_takes_a_tap_queue,
                    vm_state.confinement.is_some(),
                    args.write_set_probe,
                ));
            let proxies = setup_try!(crate::commands::proxy::proxies(
                &args.proxy,
                &args.proxy_tls
            ));
            let net = match (proxies, args.rootless_stack) {
                (Some(proxies), _) => net.with_proxies(proxies, saved_network.proxy.as_ref()),
                (None, crate::cli::RootlessStack::Pasta) => net,
                (None, crate::cli::RootlessStack::Tun) => net.with_tun_stack(),
            };
            Box::new(net)
        }
    };
    drop(port_listeners);

    // network.setup() may fail partway through (it tears nothing down itself),
    // so any error from here until the restore_from_snapshot error handler below
    // must run network.cleanup() to remove partially-created host network state.
    setup.network = Some(network);
    let mut network_config = setup_try!(setup
        .network_mut()
        .setup()
        .await
        .context("setting up network"));
    keep_baked_resolver(&mut network_config, saved_network);

    // For routed mode clones: the snapshot's guest IPv6 (baked into boot params) is shared
    // across all clones. After restore, fc-agent will be told to swap it to the unique
    // per-clone vm_ipv6. Store the new vm_ipv6 so the exec reconfigure command can use it.
    let clone_ipv6_swap: Option<(String, String)> = if let Some(routed_net) = setup
        .network_mut()
        .as_any()
        .downcast_ref::<crate::network::RoutedNetwork>()
    {
        match (&saved_network.guest_ipv6, routed_net.vm_ipv6()) {
            (Some(old), Some(new)) if old != new => {
                info!(
                    old_ipv6 = %old,
                    new_ipv6 = %new,
                    "will reconfigure guest IPv6 after restore"
                );
                Some((old.clone(), new.to_string()))
            }
            _ => None,
        }
    } else {
        None
    };

    // The health check this clone monitors: on a podman cache hit the run's own, because
    // the pre-start key leaves out the URL (it only decides when the startup snapshot is
    // taken, #953) and no key holds the timeout, so the snapshot's recorded check may be
    // another run's. A command-line `snapshot run` monitors the check the snapshot recorded.
    let health_check = restore_health_check(
        args.health_check.as_ref(),
        snapshot_config.metadata.health_check_url.as_deref(),
        snapshot_config.metadata.health_check_timeout,
    );
    vm_state.config.health_check_url = health_check.url;
    vm_state.config.health_check_timeout = health_check.timeout_secs;
    // The clone's restore runs it, and a snapshot taken from this clone records it.
    vm_state.config.restore_hook = clone_restore_hook(&args, &snapshot_config.metadata);
    // The huge page mode the same way. The restore sends it, `default` when none.
    vm_state.config.guest_thp = per_restore_setting(
        args.guest_thp.as_deref(),
        args.inherit_recorded_hook,
        snapshot_config.metadata.guest_thp.as_deref(),
    );
    vm_state.config.guest_thp_restore = snapshot_config.metadata.guest_thp_restore;
    vm_state.config.clock_hold_restore = snapshot_config.metadata.clock_hold_restore;
    vm_state.config.hugepages = args.hugepages.unwrap_or(snapshot_config.metadata.hugepages);
    // The source's --dns goes with the guest, so a snapshot of this clone keeps it.
    // When the snapshot cannot say, neither does the clone, and its network reports
    // the recorded resolver for a snapshot of it to fall back to.
    vm_state.config.dns_override = snapshot_config
        .metadata
        .known_dns_override()
        .map(|known| known.map(str::to_string));
    // Restore username for rootless health checks (runuser -u <username>).
    vm_state.config.username = snapshot_config.metadata.username.clone();
    vm_state.config.user = snapshot_config.metadata.user.clone();
    vm_state.config.port_mappings = port_mappings.clone();
    // The guest set up its snapshot's published ports when it booted and keeps them
    // whatever this clone listens on, so a snapshot of the clone records those.
    vm_state.config.published_guest_ports = Some(snapshot_config.metadata.guest_ports());
    vm_state.config.forward_localhost = snapshot_config.metadata.forward_localhost.clone();
    vm_state
        .config
        .limit_host_loopback_ports(args.host_loopback_ports.clone());
    vm_state.config.network_mode = network_mode;
    vm_state.config.ipv6_prefix = restore_prefix;
    vm_state.config.tty = tty_mode;
    vm_state.config.interactive = interactive;

    // NFS shares recorded with the snapshot: re-export them for this VM. The
    // baseline's /etc/exports.d entry died with the baseline, and fc-agent
    // remounts the shares in the guest right after the restore signal — the
    // export must be active before that. Bridged clones reach the host through
    // the in-namespace gateway DNAT and arrive masqueraded as their veth IP
    // (with a possibly non-privileged port → insecure); other modes connect
    // with the guest IP like a baseline VM.
    vm_state.config.nfs_shares = snapshot_config.metadata.nfs_shares.clone();
    if !vm_state.config.nfs_shares.is_empty() {
        let bridged_veth_ip = setup
            .network_mut()
            .as_any()
            .downcast_ref::<BridgedNetwork>()
            .and_then(|net| net.veth_inner_ip().map(str::to_string));
        let (client_spec, insecure) = match (bridged_veth_ip, network_config.guest_ip.clone()) {
            (Some(ip), _) => (ip, true),
            (None, Some(ip)) => (ip, false),
            (None, None) => {
                // A malformed exports entry would fail exportfs cryptically and
                // hang the guest's hard mount — fail fast and clean like the
                // other pre-restore error paths.
                setup_try!(Err(anyhow::anyhow!(
                    "no client IP available for NFS exports of restored VM"
                )));
                unreachable!("setup_try returns on error")
            }
        };
        setup_try!(crate::commands::podman::setup_nfs_exports(
            &vm_id,
            &vm_state.config.nfs_shares,
            &client_spec,
            insecure,
        )
        .await
        .context("re-creating NFS exports for restored VM"));
    }

    info!(
        tap = %network_config.tap_device,
        mac = %network_config.guest_mac,
        "network configured for clone"
    );

    // Build restore configuration
    // For snapshots of cache-restored VMs:
    // - source_vsock_socket_path = exact vsock path in vmstate.bin (the restored
    //   VM's own listener when its load overrode the vsock path)
    // - original_vsock_vm_id (vm-AAA) = ancestor lineage / conventional disk directory
    // - vm_id (vm-BBB) = disk paths in vmstate.bin (patched during cache restore)
    // For snapshots of fresh VMs:
    // - vm_id is used for both (no separate original_vsock_vm_id)
    let original_vm_id = snapshot_config
        .original_vsock_vm_id
        .clone()
        .unwrap_or_else(|| snapshot_config.vm_id.clone());

    // snapshot_vm_id is the VM ID where disk paths point (snapshot_config.vm_id)
    // Only set if different from original_vm_id (for cache-restored VMs)
    let snapshot_vm_id = if snapshot_config.original_vsock_vm_id.is_some() {
        // Snapshot of cache-restored VM: disk paths point to snapshot's vm_id
        Some(snapshot_config.vm_id.clone())
    } else {
        // Snapshot of fresh VM: disk and vsock both use same vm_id
        None
    };

    // When the memory backend was chosen for a direct restore: a prefill copies guest memory
    // there, so the restore clock starts there.
    let mut prefill_started: Option<std::time::Instant> = None;
    // Choose memory backend based on mode. Without a serve process the restore maps
    // memory.bin directly unless `direct_restore_memory` says the snapshot needs an
    // implicit in-process UFFD server, which runs as a background tokio task.
    let hugepages = args.hugepages.unwrap_or(snapshot_config.metadata.hugepages);

    // Which VMM created this snapshot — restore must use the same backend (the memory image
    // format is VMM-specific). Cloud Hypervisor restores from its own `ch/` subdir via
    // `--restore`, so the Firecracker MemoryBackend below is unused for it.
    let is_ch = snapshot_config.metadata.hypervisor == crate::hypervisor::Backend::CloudHypervisor;

    // The recording's claim, taken before the restore by the one clone that records the
    // generation's set: that clone is restored without a set, provisional or recorded.
    let mut write_set_claim: Option<crate::storage::write_set::Claim> = None;
    // `snapshot create`'s probe: the writes its implicit server tracks, which it publishes as
    // the write set.
    let mut write_tracker: Option<Arc<crate::uffd::WriteTracker>> = None;
    // The generation whose memory and disk this one runs on: an overlay has none of its own.
    let held_generation = snapshot_config
        .overlay_of
        .as_ref()
        .map_or(snapshot_config.generation_id, |base| base.generation);
    let overlay_is_on_disks = snapshot_config
        .overlay_of
        .as_ref()
        .is_some_and(|of| of.on_disks);
    let memory_backend = if let Some((from, runs)) = arriving_memory {
        let nv2 = runtime_config
            .effective_firecracker_args()
            .as_deref()
            .is_some_and(crate::setup::firecracker_args_enable_nv2);
        setup_try!(refuse_arriving_memory(
            is_ch,
            hugepages,
            nv2,
            !args.gpu.is_empty()
        ));
        let owners = setup_try!(crate::reclaim::owner_dir());
        let server = setup_try!(crate::uffd::ArrivingMemory::bind(
            &data_dir, &from, &owners, runs
        ));
        let socket_path = server.socket_path();
        setup.implicit_uffd_handle =
            Some(tokio::spawn(server.run(setup.implicit_uffd_cancel.clone())));
        MemoryBackend::Arriving {
            socket_path,
            stop: cancel.clone(),
        }
    } else if let Some(base) = &args.memory_base {
        let nv2 = runtime_config
            .effective_firecracker_args()
            .as_deref()
            .is_some_and(crate::setup::firecracker_args_enable_nv2);
        setup_try!(refuse_arriving_memory(
            is_ch,
            hugepages,
            nv2,
            !args.gpu.is_empty()
        ));
        // The VM maps the held memory as a minor-mode clone maps its server's.
        let shortfall = setup_try!(restore_map_count_shortfall(
            &snapshot_config.metadata,
            snapshot_config.metadata.memory_mib,
        ));
        setup_try!(ensure_minor_within_map_count(
            UffdBacking::Minor { hugepages: false },
            shortfall,
            "restore it with --memory-from",
        ));
        let overlay = setup_try!(snapshot_config
            .overlay_of
            .as_ref()
            .map(|_| Overlay::open(&paths::snapshot_dir().join(&snapshot_name), MEMORY_NAME))
            .transpose());
        let list = super::snapshot_prefault::list_for(&snapshot_config, args.prefault_map);
        let mut server = setup_try!(crate::uffd::MemoryBase::bind(
            &data_dir,
            base,
            held_generation,
            u64::from(snapshot_config.metadata.memory_mib) << 20,
            overlay,
        ));
        if let Some(list) = list {
            server = setup_try!(server.with_list(list));
        }
        let prefault = super::snapshot_prefault::from_server(
            &server,
            snapshot_config.metadata.memory_mib,
            args.prefault_map,
            &cancel,
        );
        let socket_path = server.socket_path();
        let server_cancel = setup.implicit_uffd_cancel.clone();
        setup.implicit_uffd_handle = Some(tokio::spawn(server.run(server_cancel)));
        MemoryBackend::UffdMinor {
            socket_path,
            prefault: Some(prefault),
        }
    } else if is_ch {
        // Unused by the CH restore path (it reads ch/memory-ranges via --restore); a
        // placeholder so the shared RestoreParams shape is satisfied.
        MemoryBackend::File {
            memory_path: snapshot_config.memory_path.clone(),
            write_set: None,
            free_ranges: None,
        }
    } else if let Some(ref uffd_socket_path) = uffd_socket {
        // Explicit UFFD mode (--pid): connect to existing serve process, speaking whichever
        // page-materialisation protocol that serve process was started with.
        //
        // A hugepage clone can privatise up to the whole guest in 2 MiB CoW pages, so
        // admit it only if the pool could hold that. Advisory here (concurrent clones
        // race for the same pages); for MINOR restores the kernel additionally RESERVES
        // the range at mmap time, failing an unservable restore with ENOMEM instead of
        // letting a running guest SIGBUS.
        if hugepages {
            setup_try!(crate::uffd::preflight_clone_hugepages(
                args.mem.unwrap_or(snapshot_config.metadata.memory_mib) as usize,
            ));
        }
        let mode = serve_uffd_mode.as_deref().unwrap_or("copy");
        let backing = setup_try!(UffdBacking::parse_mode(mode, hugepages));
        if matches!(backing, UffdBacking::Minor { .. }) {
            let shortfall = setup_try!(restore_map_count_shortfall(
                &snapshot_config.metadata,
                args.mem.unwrap_or(snapshot_config.metadata.memory_mib),
            ));
            setup_try!(ensure_minor_within_map_count(
                backing,
                shortfall,
                "restart the serve in copy mode (`snapshot serve --uffd-mode copy`)",
            ));
        }
        match backing {
            UffdBacking::Copy => MemoryBackend::Uffd {
                socket_path: uffd_socket_path.clone(),
            },
            UffdBacking::Minor { .. } => MemoryBackend::UffdMinor {
                socket_path: uffd_socket_path.clone(),
                prefault: None,
            },
        }
    } else {
        let nv2 = runtime_config
            .effective_firecracker_args()
            .as_deref()
            .is_some_and(crate::setup::firecracker_args_enable_nv2);
        // The File backend and a minor-mode server split guest memory on each free page
        // report; copy mode does not.
        let map_count = setup_try!(restore_map_count_shortfall(
            &snapshot_config.metadata,
            args.mem.unwrap_or(snapshot_config.metadata.memory_mib),
        ));
        let direct_memory = direct_restore_memory(
            hugepages,
            nv2,
            std::env::var("FCVM_FORCE_UFFD").is_ok(),
            args.write_set_probe,
            map_count,
        );
        setup_try!(refuse_write_set_probe_memory(
            args.write_set_probe,
            direct_memory,
            &snapshot_name
        ));
        // The prefill started beside the setup, on the same inputs as this choice.
        let prefilled = match early_prefill.take() {
            Some(early) => {
                prefill_started = Some(early.started);
                early.wait().await
            }
            None => {
                prefill_started = Some(std::time::Instant::now());
                None
            }
        };
        if let Some(backing) = prefilled {
            prefilled_restore = Some(backing.gate);
            MemoryBackend::Prefilled {
                socket_path: data_dir.join("mem.sock"),
                backing: backing.file,
            }
        } else if let DirectRestoreMemory::ImplicitUffd(reason) = direct_memory {
            if let ImplicitUffdReason::MapCount(shortfall) = reason {
                warn!(
                    needed = shortfall.needed,
                    max_map_count = shortfall.max_map_count,
                    order = shortfall.order,
                    "free page reporting could exceed vm.max_map_count on the File backend; \
                     restoring through a copy-mode UFFD server. Raise vm.max_map_count to at \
                     least the needed count to restore on the File backend"
                );
            }
            if hugepages {
                // Same admission logic as the serve-process path above: refuse to spawn a
                // hugepage clone the pool cannot hold at its CoW worst case.
                setup_try!(crate::uffd::preflight_clone_hugepages(
                    args.mem.unwrap_or(snapshot_config.metadata.memory_mib) as usize,
                ));
            }
            let requested = setup_try!(UffdBacking::from_env(hugepages));
            let backing = uffd_backing_for(requested, nv2);
            if backing != requested {
                warn!(
                    requested = requested.name(),
                    "FCVM_UFFD_MODE does not apply to an NV2 snapshot; restoring in copy mode"
                );
            }
            let within = backing_within_map_count(backing, map_count);
            if within != backing {
                warn!(
                    requested = backing.name(),
                    "FCVM_UFFD_MODE=minor would let free page reporting exceed \
                     vm.max_map_count; restoring in copy mode"
                );
            }
            let backing = within;
            // The probe's server tracks the clone's writes (`uffd::WriteTracker`), which only
            // copy mode with no fault-around serves; FCVM_UFFD_MODE and the fault-around
            // setting are for clones. The probe also claims the generation's write-set
            // recording, which it publishes from the tracker.
            let probe = reason == ImplicitUffdReason::WriteSetProbe;
            let backing = if probe { UffdBacking::Copy } else { backing };
            if probe {
                write_set_claim = write_set_for_restore(
                    super::common::find_firecracker_with_version(&runtime_config)
                        .ok()
                        .map(|(_, version)| version),
                    &paths::snapshot_dir().join(&snapshot_name),
                    &snapshot_config.memory_path,
                )
                .and_then(|target| {
                    target
                        .reserve()
                        .map_err(|error| {
                            debug!(error = %format!("{error:#}"), "not recording the write set")
                        })
                        .ok()
                        .flatten()
                });
                let image_len = setup_try!(std::fs::metadata(&snapshot_config.memory_path)
                    .with_context(|| format!(
                        "reading the size of {}",
                        snapshot_config.memory_path.display()
                    )))
                .len();
                write_tracker = Some(crate::uffd::WriteTracker::new(image_len));
            }
            let prefetch = setup_try!(Prefetch::from_env());
            let record_window = setup_try!(record_window_from_env());
            let fault_around = if probe {
                FaultAround::OFF
            } else {
                setup_try!(FaultAround::from_env())
            };
            let replay_threads = setup_try!(ReplayThreads::from_env());
            let replay_limit = setup_try!(ReplayLimit::from_env());
            let working_set_key = setup_try!(WorkingSetKey::from_env());
            info!(
                reason = %reason,
                mode = backing.name(),
                prefetch = ?prefetch,
                fault_around_bytes = fault_around.bytes(),
                replay_threads = replay_threads.count(),
                working_set_key = %working_set_key,
                "starting implicit UFFD server for snapshot restore"
            );

            if reason.releases_idle_snapshots() {
                release_idle_snapshot_memory(&snapshot_name);
            }

            // The socket goes in `data_dir`, this VM's own runtime directory
            // (`<runtime>/vm/<v>/`), which no other server uses, under the short private name
            // (`SocketAt::Private`, `uffd.sock`). The shared name's pid and start time made
            // the path 110 bytes under the container lane's runtime base, over sun_path's
            // 107, and every restore through an implicit server failed there.
            let server = setup_try!(UffdServer::new(
                "implicit".to_string(),
                &snapshot_config.memory_path,
                &paths::snapshot_dir()
                    .join(&snapshot_name)
                    .join("config.json"),
                &super::common::snapshot_sibling(
                    &paths::snapshot_dir().join(&snapshot_name),
                    "lock",
                ),
                crate::uffd::SocketAt::Private(&data_dir),
                ServeShape {
                    backing,
                    prefetch,
                    record_window,
                    fault_around,
                    replay_threads,
                    replay_limit,
                    working_set_key,
                    nv2,
                    track_writes: write_tracker.clone(),
                },
            )
            .await
            .context("creating implicit UFFD server"));
            let implicit_socket_path = server.socket_path().to_path_buf();
            info!(
                socket = %implicit_socket_path.display(),
                "implicit UFFD server socket"
            );

            let implicit_cancel = setup.implicit_uffd_cancel.clone();
            setup.implicit_uffd_handle = Some(tokio::spawn(async move {
                server
                    .run(implicit_cancel)
                    .await
                    .context("running implicit UFFD server")
            }));

            let mut bound = false;
            for i in 0..100 {
                if implicit_socket_path.exists() {
                    bound = true;
                    break;
                }
                if setup
                    .implicit_uffd_handle
                    .as_ref()
                    .is_some_and(tokio::task::JoinHandle::is_finished)
                {
                    break;
                }
                if i == 99 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if !bound {
                setup_try!(Err(anyhow::anyhow!(
                    "implicit UFFD server did not bind socket within 5s"
                )));
            }

            match backing {
                UffdBacking::Copy => MemoryBackend::Uffd {
                    socket_path: implicit_socket_path,
                },
                UffdBacking::Minor { .. } => MemoryBackend::UffdMinor {
                    socket_path: implicit_socket_path,
                    prefault: None,
                },
            }
        } else {
            // The generation's write set (storage::write_set), for a File-backend restore on a
            // Firecracker that takes one: earlier builds refuse `write_set_path`, so a clone
            // on one neither records a set nor sends one. Taken now, while the generation this
            // clone restores is the one on disk.
            let write_set_target = write_set_for_restore(
                super::common::find_firecracker_with_version(&runtime_config)
                    .ok()
                    .map(|(_, version)| version),
                &paths::snapshot_dir().join(&snapshot_name),
                &snapshot_config.memory_path,
            );
            let records = clone_records_write_set(
                args.exec.is_some(),
                std::env::var_os("FCVM_STRACE_FC").is_some(),
            );
            let (claim, write_set) = match &write_set_target {
                Some(target) if records && args.record_write_set => {
                    (setup_try!(target.reserve_in_turn(&cancel).await), None)
                }
                Some(target) if records => target.plan_restore(),
                Some(target) => (None, target.for_restore()),
                None => (None, None),
            };
            write_set_claim = claim;
            MemoryBackend::File {
                memory_path: snapshot_config.memory_path.clone(),
                write_set,
                free_ranges: snapshot_config.free_ranges.clone(),
            }
        }
    };
    if args.write_set_probe && (write_set_claim.is_none() || write_tracker.is_none()) {
        setup_try!(Err(anyhow::anyhow!(
            "a write-set probe has nothing to record: this restore of '{snapshot_name}' is not \
             on a write-tracking server of a Firecracker that takes a write set, or its \
             generation already has a set, is marked unrecordable, or is being recorded by \
             another clone"
        )));
    }

    let snapshot_dir = paths::snapshot_dir().join(&snapshot_name);
    let source_disk_path = setup_try!(super::snapshot_overlay::root_disk(&snapshot_config));
    let cached_disk = cached_disk_of(args.take_cached_disk, &snapshot_shared_lock, &snapshot_dir);
    let restore_config = SnapshotRestoreConfig {
        vmstate_path: snapshot_config.vmstate_path.clone(),
        memory_backend,
        source_disk_path,
        disk_extents: snapshot_config.disk_extents,
        // That copy is of the base's disk, without the overlay.
        ready_disk_of: (args.memory_base.is_some() && !overlay_is_on_disks)
            .then_some(held_generation),
        original_vm_id,
        source_vsock_socket_path: snapshot_config.source_vsock_socket_path.clone(),
        vsock_target_dir: clone_vsock_base.parent().map(std::path::Path::to_path_buf),
        snapshot_vm_id,
        hugepages,
        host_thp: snapshot_config.metadata.host_thp,
        memory_mib: snapshot_config.metadata.memory_mib,
        extra_disks: snapshot_config.metadata.extra_disks.clone(),
        overlay: snapshot_config
            .overlay_of
            .as_ref()
            .filter(|_| !overlay_is_on_disks)
            .map(|_| snapshot_dir.clone()),
        snapshot_dir: Some(snapshot_dir),
        cloud_hypervisor_version: snapshot_config.metadata.cloud_hypervisor_version.clone(),
        cached_disk,
    };

    // Run clone setup using shared restore function
    // Dirty tracking: KVM CoW-copies file-backed pages so it can track which
    // pages are modified (needed for diff snapshots from this VM).
    // Without it, pages stay shared through the host page cache — multiple
    // clones from the same snapshot share physical memory.
    // CLI: --no-dirty-tracking disables it for clones.
    // Internal: startup_snapshot_base_key forces it on (needs diff snapshot).
    // Hugepages: always disable — KVM splits 2MB Stage 2 block mappings to 4K
    // for dirty tracking, negating the TLB benefit of hugepages.
    // A clone in prefilled hugepage memory is a hugepage VM from here on: its state, and any
    // snapshot taken of it, say so, which is what the VMM records too.
    let hugepages = hugepages || prefilled_restore.is_some();
    if prefilled_restore.is_some() {
        vm_state.config.hugepages = true;
    }
    let needs_dirty_tracking = if hugepages {
        false // hugepage VMs must not split 2MB TLB entries
    } else if args.startup_snapshot_base_key.is_some() || args.prepare.is_some() {
        true // podman path — needs dirty tracking for startup snapshot
    } else {
        !args.no_dirty_tracking // CLI default: on. --no-dirty-tracking: off.
    };
    // Reboot-in-place support: listen for the guest's reboot signal on the status
    // port (also records the container ready/exit notifications the restore path
    // previously dropped). Spawned BEFORE the restore resumes the VM — fc-agent's
    // status messages retry only briefly, so the socket must already exist when the
    // guest starts running (same ordering as the podman path).
    let reboot_requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let container_exit_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Fired by the status listener when the container starts; wakes the health
    // monitor so it checks at once instead of at its next poll.
    let container_started = Arc::new(tokio::sync::Notify::new());
    let status_socket_path = format!("{}_{}", clone_vsock_base.display(), VSOCK_STATUS_PORT);
    // Restored, and bound BEFORE the VMM resumes: the clone wakes mid-handshake
    // (the snapshot captured fc-agent waiting for its cache verdict), observes
    // the transport reset, and re-asks on a fresh connection. The answer must
    // be "cache-restored" — a bare ack here would launch the container cold,
    // racing the restore cleanup this process is about to drive. This standing
    // verdict is what makes the re-ask safe under every ordering of the guest's
    // re-ask vs the restore-epoch machinery. An in-place guest reboot resets it
    // to Continue (a rebooted clone cold-boots; nothing will publish restore
    // readiness to it again).
    let cache_verdict = super::podman::shared_cache_verdict(super::podman::CacheVerdict::Restored);
    setup.status_handle = Some({
        let socket_path = status_socket_path.clone();
        let runtime_dir = data_dir.clone();
        let vm_id_clone = vm_id.clone();
        let reboot_flag = reboot_requested.clone();
        let exit_flag = container_exit_seen.clone();
        let container_started = container_started.clone();
        let verdict = cache_verdict.clone();
        tokio::spawn(async move {
            if let Err(e) = run_status_listener(
                &socket_path,
                &runtime_dir,
                &vm_id_clone,
                None,
                verdict,
                reboot_flag,
                exit_flag,
                container_started,
            )
            .await
            {
                warn!("Status listener error: {}", e);
            }
        })
    });

    // Every restored guest gets a restore-only vsock control plane, including
    // Firecracker. Current snapshots deliberately contain eth0 down, so MMDS
    // cannot be the trigger that performs cookie cleanup and raises the link.
    // Bind before VMM resume and use the same epoch for Firecracker's later
    // MMDS mirror so the transport handoff cannot trigger cleanup twice.
    //
    // The document carries no "host-time". The listener sets it when the guest
    // connects, which is after the restore below has resumed it. The guest
    // steps its clock to the value it reads, so a stamp taken here would leave
    // that clock behind by however long the restore takes.
    let restore_epoch = super::common::new_restore_epoch();
    // The early reset has finished (it ran beside the prefill); the guard keeps the open from
    // resetting the GPUs again until the load is over. Joined before the document, which tells
    // the guest whether the reset was confirmed.
    let gpu_open = match gpu_reset.take() {
        Some(task) => {
            // The reset ran beside the prefill and has finished or is about to; this waits for
            // it on the restore's own task, so no way out leaves it running.
            let prepared = task.finish();
            Some(setup_try!(prepared))
        }
        None => None,
    };
    if gpus_host_scrubbed && !gpus.is_empty() {
        info!(gpus = ?gpus, "every GPU was scrubbed on the host since its last VM");
    }
    // This host's identity, which the guest takes before its restore hook runs: the
    // host identity address it was given and the resolvers chosen above.
    let (dns, late_dns) = resolvers.for_document(&snapshot_config.metadata, network_mode);
    let restore_identity = super::common::RestoreIdentity {
        host_ipv6: args.host_ipv6,
        dns,
        // This run's proxies, or none: the snapshot records none, and the guest takes
        // these in place of whatever the run that made the snapshot had.
        proxy: super::podman::guest_proxy(&network_config, network_mode, |name| {
            std::env::var(name).ok()
        }),
        // This namespace's IPv6 mode, not the one the snapshot's guest booted with.
        ipv6_default_route: super::common::ipv6_default_route(&network_config),
    };
    let restore_latest = super::common::RestoreDocument {
        epoch: &restore_epoch,
        clone_ipv6: clone_ipv6_swap
            .as_ref()
            .map(|(_, new_ipv6)| new_ipv6.as_str()),
        guest_mtu: network_config.guest_mtu,
        gateway_through_egress_proxy: network_config.gateway_through_egress_proxy,
        restore_hook: vm_state.config.restore_hook.as_deref(),
        gpus: &gpus,
        gpus_host_scrubbed,
        gpus_reset_confirmed: gpu_open.as_ref().is_some_and(|open| open.reset_confirmed),
        transparent_hugepage: &restore_thp_mode(&vm_state.config.guest_thp),
        hold_wall_clock: args.hold_wall_clock,
        identity: &restore_identity,
    }
    .to_json();
    let bootplan_socket = format!(
        "{}_{}",
        clone_vsock_base.display(),
        super::common::VSOCK_BOOTPLAN_PORT
    );
    setup.bootplan_handle = Some(setup_try!(super::podman::spawn_bootplan_listener(
        &bootplan_socket,
        &restore_latest,
        Some(network_config.guest_tcp_direct.clone()),
        late_dns.clone(),
    )
    .context("spawning snapshot restore boot-plan listener")));

    let restore_completion_socket = format!(
        "{}_{}",
        clone_vsock_base.display(),
        VSOCK_RESTORE_COMPLETE_PORT
    );
    let (restore_completion_handle, restore_completion_rx) = setup_try!(
        spawn_restore_completion_listener(&restore_completion_socket, &restore_epoch)
            .context("spawning snapshot restore-completion listener")
    );
    setup.restore_completion_handle = Some(restore_completion_handle);
    setup.restore_completion_rx = Some(restore_completion_rx);

    let restore_params = RestoreParams {
        decision: decision.clone(),
        vm_id: &vm_id,
        vm_name: &vm_name,
        data_dir: &data_dir,
        disk_dir: &disk_dir,
        socket_path: &socket_path,
        runtime_config: &runtime_config,
        restore_config: &restore_config,
        network_config: &network_config,
        restore_epoch: &restore_epoch,
        clone_ipv6: clone_ipv6_swap.as_ref().map(|(_, new)| new.clone()),
        track_dirty_pages: needs_dirty_tracking,
        firecracker_choice,
        balloon_target_mib: args.balloon,
        gpus: &gpus,
        hold_wall_clock: args.hold_wall_clock,
        identity: &restore_identity,
        late_dns,
        raw_ns_helper: None,
        record_disk_reads: args.record_disk_reads.as_deref(),
    };
    // Restore via the backend that created the snapshot. Both are boxed as `dyn Hypervisor`
    // so the downstream health/exit/cleanup handling is backend-agnostic.
    // failpoint: hold before the VMM process even starts. The state file and
    // status listener exist and the network is *configured*, but pasta itself
    // (and therefore any published-port listener) only starts in the
    // post_start call inside restore_from_snapshot{,_ch} below, so nothing is
    // listening on the host port here. Use this point to test shutdown and
    // pre-publication invariants; for "a client connects to a live host
    // listener while the guest has not run yet", hold at
    // `restore.post_network_pre_resume` instead.
    failpoint::hit_async("restore.pre_resume").await;
    if cancel.is_cancelled() {
        info!(vm_id = %vm_id, "shutdown requested before snapshot restore started");
        drop(overlay_base_lock);
        drop(snapshot_shared_lock);
        setup
            .cleanup_failed(&state_manager)
            .await
            .context("cleaning cancelled clone setup")?;
        anyhow::bail!("interrupted by signal during clone setup");
    }
    // Before the clone takes them, and while the locks of the snapshot and of the image are held.
    let arriving_disks = arriving_disks_of(&snapshot_config);
    // Host-observed end-to-end restore clock: from the start of the restore
    // call through the guest's ACK, and from the prefill when guest memory was
    // prefilled, since that copy is part of loading it. Published as ack_ms in
    // the restored record.
    let restore_started = match (&prefilled_restore, prefill_started) {
        (Some(_), Some(started)) => started,
        _ => std::time::Instant::now(),
    };
    let setup_result: Result<super::common::RestoredVmm<Box<dyn crate::hypervisor::Hypervisor>>> =
        if is_ch {
            super::common::restore_from_snapshot_ch(
                restore_params,
                setup.network_mut(),
                &state_manager,
                &mut vm_state,
            )
            .await
            .map(|(backend, holder)| {
                (
                    Box::new(backend) as Box<dyn crate::hypervisor::Hypervisor>,
                    holder,
                )
            })
        } else {
            super::common::restore_from_snapshot(
                restore_params,
                setup.network_mut(),
                &state_manager,
                &mut vm_state,
            )
            .await
            .map(|(b, h)| (Box::new(b) as Box<dyn crate::hypervisor::Hypervisor>, h))
        };

    // The load has opened the GPUs (or failed): the reset method goes back, then the handoff
    // is over.
    drop(gpu_open);
    drop(gpu_handoff);
    // The restore has opened/reflinked everything it needs from the snapshot directory;
    // release the shared per-snapshot lock so creators are not blocked for the lifetime
    // of this clone.
    drop(overlay_base_lock);
    drop(snapshot_shared_lock);
    // The VMM has the image disk and its table open.
    drop(image_disk_lock);
    failpoint::hit_async("restore.unlocked").await;

    // A memory server that killed this clone's VMM during the load (a refusal at its
    // concurrent-clone cap, a failed handshake) wrote why before the kill; the load itself
    // reports only a closed connection. Read before the cleanup removes the directory.
    // A VMM that ended on the server's marker is waited for (`reason_for_error`).
    let served = serve_pid.is_some() || setup.implicit_uffd_handle.is_some();
    let with_the_servers_reason = async |error: anyhow::Error| {
        let recorded = crate::uffd::failure::reason_for_error(&data_dir, &error, served).await;
        restore_failure_with_its_memory_server(error, recorded, serve_pid)
    };
    let setup_result = match setup_result {
        Err(error) => Err(with_the_servers_reason(error).await),
        restored => restored,
    };
    let (mut vm_manager, mut holder_child) = setup_try!(setup_result);

    // The VMM is now owned by the normal lifecycle. Move every companion out of
    // the setup transaction exactly once; failed setup never reaches this point.
    let mut network = setup.network.take().expect("restored VM owns its network");
    let volume_servers = setup
        .volume_servers
        .take()
        .expect("restored VM owns its volume servers");
    let mut tty_handle = setup.tty_handle.take();
    let tty_cancel = setup.tty_cancel.clone();
    let output_handle = setup.output_handle.take();
    let mut egress_proxy_handle = setup.egress_proxy_handle.take();
    let implicit_uffd_cancel = setup.implicit_uffd_cancel.clone();
    let mut implicit_uffd_handle = setup.implicit_uffd_handle.take();
    let status_handle = setup
        .status_handle
        .take()
        .expect("restored VM owns its status listener");
    let mut bootplan_handle = setup.bootplan_handle.take();
    let mut restore_completion_handle = setup.restore_completion_handle.take();
    let mut restore_completion_rx = setup
        .restore_completion_rx
        .take()
        .expect("restored VM owns its restore-completion receiver");

    // One transport-independent generation gate before any lifecycle branch.
    // Output may already have reconnected and TTY may already carry bytes, but
    // neither can publish lifecycle readiness (and --exec cannot run) until the
    // guest proves that this exact restore epoch reached Succeeded.
    let mut restore_liveness_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(250),
        Duration::from_secs(5),
    );
    let restore_completion_result = wait_for_restore_completion(
        &vm_id,
        &restore_epoch,
        &mut restore_completion_rx,
        &cancel,
        RESTORE_COMPLETION_ACK_TIMEOUT,
        &mut restore_liveness_interval,
        vm_manager.pid().ok(),
        || vm_manager.try_wait(),
    )
    .await;
    // The host's gate on the published UDP ports opens at the ACK, which the guest sends
    // after it has published (network::udp_gate). One that cannot open fails the restore
    // instead of leaving a published clone whose UDP ports drop every datagram.
    let restore_completion_result = match restore_completion_result {
        Ok(RestoreAck::Acked { guest_phases }) => match network.open_restore_udp_gate().await {
            Ok(()) => Ok(RestoreAck::Acked { guest_phases }),
            Err(error) => Err(error.context("publishing the restored clone's UDP ports")),
        },
        other => other,
    };
    // The restore is acknowledged: recorded on the VM's state before the restored record
    // below is printed, so a caller that has read the record may ask for a snapshot of the
    // clone at once (`common::ensure_restore_acknowledged`). A prepare's disposable VM is
    // not recorded, so no other command snapshots it.
    //
    // This process still has the output handshake and the port check to do, and a snapshot
    // pauses the guest: a pause under the port check fails the check and tears down the VM
    // being saved. So the per-VM snapshot lock is taken before the acknowledgement is
    // recorded and held until the lifecycle is published or the restore has failed
    // (`publication_lock`), and a create asked for in between waits on it. It is a file
    // lock on an open file of this process, so every way out of this function gives it
    // back, a panic and a kill included. Lock order: this lock, then the state lock inside
    // each state write; no snapshot generation lock is held or taken while it is held.
    let mut publication_lock: Option<std::fs::File> = None;
    let restore_completion_result = match restore_completion_result {
        Ok(RestoreAck::Acked { guest_phases }) if args.prepare.is_none() => {
            let locked = tokio::select! {
                lock = super::common::acquire_vm_snapshot_lock(&data_dir) => lock.map(Some),
                _ = cancel.cancelled() => Ok(None),
            };
            match locked {
                Ok(Some(lock)) => {
                    publication_lock = Some(lock);
                    super::common::publish_restore_acknowledged(&state_manager, &mut vm_state)
                        .await
                        .map(|()| RestoreAck::Acked { guest_phases })
                }
                Ok(None) => Ok(RestoreAck::Interrupted),
                Err(error) => {
                    Err(error.context("taking the VM's snapshot lock for its publication"))
                }
            }
        }
        other => other,
    };
    // A restore that was not acknowledged (a rejected or late acknowledgement, a guest that
    // powered off, a failed hook) says so in the state for as long as the teardown leaves it.
    if restore_completion_result.is_err() {
        super::common::record_restore_failed(&state_manager, &vm_id).await;
        drop(publication_lock.take());
    }

    // For routed mode clones: fc-agent reconfigures eth0 with the new vm_ipv6 via MMDS.
    // The state already has the correct guest_ipv6 = vm_ipv6 (set by restore_from_snapshot).
    // Subsequent snapshots from this clone will record the vm_ipv6 that the guest actually uses.

    // fc-agent's handle_clone_restore() now drives the output reconnect sequence:
    // exec rebind → wait for confirmation → output.reconnect(). No host-side
    // notify needed — the listener will accept fc-agent's new connection naturally.

    // A prepare's stdout carries only its JSON record.
    if let (Ok(RestoreAck::Acked { guest_phases }), None) =
        (&restore_completion_result, &args.prepare)
    {
        let is_uffd = use_uffd || implicit_uffd_handle.is_some();
        let (mode, memory) = if is_uffd {
            info!(vm_id = %vm_id, vm_name = %vm_name, "VM cloned with UFFD memory");
            let memory = if args.memory_from.is_some() {
                "Memory pages arrive while the VM runs"
            } else if args.memory_base.is_some() {
                "Memory pages shared with the held snapshot"
            } else if use_uffd {
                "Memory pages served on-demand by UFFD serve process"
            } else {
                "Memory pages served on-demand from snapshot file"
            };
            ("UFFD", memory)
        } else {
            info!(vm_id = %vm_id, vm_name = %vm_name, "VM cloned from snapshot files");
            ("direct", "Memory loaded from file")
        };
        crate::stdio::print(
            crate::stdio::Stream::Out,
            &format!(
                "✓ VM '{vm_name}' cloned from snapshot '{snapshot_name}' ({mode} mode)\n  \
                 {memory}\n  Disk uses CoW overlay"
            ),
        )
        .await;
        let backend = if args.memory_from.is_some() {
            "uffd-arriving"
        } else if args.memory_base.is_some() {
            "held-base"
        } else if use_uffd {
            "uffd"
        } else if is_uffd {
            "uffd-file"
        } else if prefilled_restore.is_some() {
            "hugepage-prefilled"
        } else {
            "file"
        };
        crate::stdio::print(
            crate::stdio::Stream::Out,
            &restored_record(
                &vm_name,
                &snapshot_name,
                &vm_id,
                backend,
                if is_ch {
                    "cloud-hypervisor"
                } else {
                    "firecracker"
                },
                restore_started.elapsed().as_millis() as u64,
                guest_phases.as_deref(),
            )
            .to_string(),
        )
        .await;
    }
    crate::storage::arrival::drop_from_cache(arriving_disks);
    // The clone is acknowledged; replace the spare it used (once: a later failure finds
    // nothing to give back).
    if let Some(gate) = prefilled_restore.take() {
        gate.settle();
    }

    // Test-only hold between the restored record and this process's own checks of the
    // clone (the output handshake, the port check), with the publication lock held.
    failpoint::hit_async("restore.acked_pre_verify").await;

    // Handle --exec: run command in container then cleanup and exit
    if let Some(exec_cmd) = &args.exec {
        info!("executing command in clone: {}", exec_cmd);

        // Run the exec steps inside an inner block so any failure (parse error, vsock not
        // ready, exec error) still reaches the cleanup below. Returning early here would
        // leak the network namespace, state file, loopback IP, and data directory that only
        // cleanup_vm removes.
        let ready_result = match restore_completion_result {
            Err(error) => Err(error),
            Ok(RestoreAck::Interrupted) => Err(anyhow::anyhow!(
                "clone --exec interrupted by shutdown signal before restore-completion ACK"
            )),
            Ok(RestoreAck::Acked { .. }) => {
                match lifecycle_gate.publish(&state_manager, &mut vm_state).await {
                    Ok(super::common::LifecycleReadyOutcome::Published) => Ok(()),
                    Ok(super::common::LifecycleReadyOutcome::Cancelled) => Err(anyhow::anyhow!(
                        "clone --exec interrupted by shutdown signal before lifecycle readiness"
                    )),
                    Err(error) => Err(error),
                }
            }
        };
        // Published, or not going to be: a snapshot of the clone no longer waits.
        drop(publication_lock.take());
        let exec_result: Result<i32> = match ready_result {
            Err(error) => Err(error),
            Ok(()) => tokio::select! {
                result = async {
                // Parse command using shell_words (same as --cmd in podman run)
                let cmd_args: Vec<String> = shell_words::split(exec_cmd)
                    .with_context(|| format!("parsing --exec argument: {}", exec_cmd))?;

                // Wait for the vsock socket to be connectable. After a restore the
                // socket virtually always exists already (Firecracker binds it during
                // load_snapshot), so probe immediately and back off from 1ms — the old
                // fixed 10ms interval burned most of an interval per clone --exec.
                let vsock_socket = data_dir.join("vsock.sock");
                let poll_start = std::time::Instant::now();
                const MAX_VSOCK_WAIT: Duration = Duration::from_millis(5000);
                const VSOCK_POLL_MAX_INTERVAL: Duration = Duration::from_millis(10);

                let mut vsock_poll_interval = Duration::from_millis(1);
                loop {
                    if poll_start.elapsed() > MAX_VSOCK_WAIT {
                        bail!("vsock socket not ready after {:?}", poll_start.elapsed());
                    }

                    // Check if socket exists and is connectable
                    if vsock_socket.exists() {
                        if let Ok(_stream) = std::os::unix::net::UnixStream::connect(&vsock_socket) {
                            debug!("vsock socket ready after {:?}", poll_start.elapsed());
                            break;
                        }
                    }

                    tokio::time::sleep(vsock_poll_interval).await;
                    vsock_poll_interval = (vsock_poll_interval * 2).min(VSOCK_POLL_MAX_INTERVAL);
                }
                crate::commands::exec::run_exec_in_vm(
                    &vsock_socket,
                    &cmd_args,
                    true, // in_container
                    &vm_id,
                )
                .await
                } => result,
                _ = cancel.cancelled() => {
                    info!("shutdown requested while clone --exec was running");
                    Err(anyhow::anyhow!("clone --exec interrupted by shutdown signal"))
                }
            },
        };
        // Before the wait for the reason: a signal during it does not undo the failure.
        let exec_interrupted = cancel.is_cancelled();
        let exec_result = match exec_result {
            Err(error) if served && !exec_interrupted => {
                let error = with_the_vmms_exit(error, vm_manager.wait()).await;
                Err(with_the_servers_reason(error).await)
            }
            result => result,
        };

        // Cleanup resources (exec path has no health monitor)
        info!(result = ?exec_result, "exec finished, cleaning up");

        // Stop implicit UFFD server if running (see direct_restore_memory)
        implicit_uffd_cancel.cancel();
        tty_cancel.cancel();
        status_handle.abort();
        let _ = status_handle.await;
        if let Some(handle) = egress_proxy_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(handle) = bootplan_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(handle) = restore_completion_handle.take() {
            handle.abort();
            let _ = handle.await;
        }

        super::common::cleanup_vm(
            super::common::CleanupContext {
                vm_id: vm_id.clone(),
                volume_server_handles: volume_servers.handles,
                volume_tables: volume_servers.tables,
                data_dir: data_dir.clone(),
                disk_dir: disk_dir.clone(),
                health_cancel_token: None, // no health monitor in exec path
                health_monitor_handle: None,
                output_listener_handle: output_handle, // abort output listener task
                container_log: None,
            },
            vm_manager.as_mut(),
            &mut holder_child,
            network.as_mut(),
            &state_manager,
        )
        .await;

        if let Some(handle) = implicit_uffd_handle.take() {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    warn!(error = format!("{error:#}"), "implicit UFFD server failed")
                }
                Err(error) => {
                    warn!(error = %error, "implicit UFFD server task did not join cleanly")
                }
            }
        }
        if let Some(handle) = tty_handle.take() {
            match tokio::task::spawn_blocking(move || handle.join()).await {
                Ok(Ok(Ok(_))) => {}
                Ok(Ok(Err(error))) => warn!(error = %error, "TTY listener cleanup failed"),
                Ok(Err(_)) => warn!("TTY listener panicked during cleanup"),
                Err(error) => warn!(error = %error, "could not join TTY cleanup task"),
            }
        }

        if exec_interrupted {
            return Ok(());
        }

        // Propagate exec errors only after cleanup has run
        let exit_code = exec_result?;
        if exit_code != 0 {
            bail!("exec command exited with code {}", exit_code);
        }

        return Ok(());
    }

    // Create cancellation token for graceful health monitor shutdown
    let health_cancel_token = tokio_util::sync::CancellationToken::new();

    // Create the startup snapshot channel when podman run passed startup_snapshot_base_key:
    // it decides whether a run takes one (`run_takes_startup_snapshot`). The trigger is
    // the clone's first Healthy, whatever decides it (HTTP check, HEALTHCHECK, or
    // the container start notification).
    let (startup_tx, mut startup_rx): (
        Option<tokio::sync::oneshot::Sender<crate::health::StartupSnapshotAck>>,
        Option<tokio::sync::oneshot::Receiver<crate::health::StartupSnapshotAck>>,
    ) = if snapshots_at_first_healthy(&args) || args.write_set_probe || args.record_write_set {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    // `snapshot create`'s probe stops once its write set is published and it is healthy: the
    // first is sent when the publication is over, the second is the startup trigger above.
    let (mut probe_write_set_done, mut probe_write_set_published) =
        if args.write_set_probe || args.record_write_set {
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

    // Wait for fc-agent output connection before starting health monitor.
    // This ensures the deterministic handshake chain is complete:
    //   exec_rebind → exec_re_register → rebind_done → output.reconnect() → HERE
    // Without this gate, the health monitor could start exec calls before
    // the exec server has re-registered its AsyncFd after restore.
    // No timeout — after snapshot restore, the VM may be CPU-starved (HHVM, EdenFS,
    // falcon all resume simultaneously) and fc-agent's MMDS poll + restore handler
    // can take minutes. Proceeding early causes exec failures; waiting is correct.
    // But poll VM liveness to avoid hanging forever if Firecracker crashes.
    // Bounds the wait for a guest that never powers off after its container exited (#998),
    // from here on: the output handshake below is bounded by it too (#1006).
    let mut watchdog = super::podman::PoweroffWatchdog::new(
        container_exit_seen.clone(),
        super::podman::GUEST_POWEROFF_DEADLINE,
    );
    let output_handshake_result = match restore_completion_result {
        Err(error) => Err(error),
        Ok(RestoreAck::Interrupted) => Ok(OutputHandshake::Cancelled),
        Ok(RestoreAck::Acked { .. }) if !tty_mode => {
            // First liveness check at 250ms, then every 5s: restore_from_snapshot no
            // longer sleeps post-resume (its old 200ms crash-window moved here, off
            // the hot path), so a VM that dies right after resume is still diagnosed
            // quickly — while a healthy clone's output connection wins this select
            // in a few ms and never waits on any tick.
            let mut liveness_interval = tokio::time::interval_at(
                tokio::time::Instant::now() + std::time::Duration::from_millis(250),
                std::time::Duration::from_secs(5),
            );
            wait_for_restored_output(
                &vm_id,
                &mut output_connected_rx,
                &cancel,
                &mut liveness_interval,
                &mut watchdog,
                vm_manager.as_mut(),
            )
            .await
        }
        Ok(RestoreAck::Acked { .. }) => Ok(OutputHandshake::Cancelled),
    };
    let output_connected = matches!(&output_handshake_result, Ok(OutputHandshake::Connected));
    let killed_in_handshake = matches!(
        &output_handshake_result,
        Ok(OutputHandshake::WatchdogKilled)
    );

    // Dead-serial detection: the output vsock reconnecting proves the guest
    // and its virtio transport are alive, but the serial console can still
    // be dead if the snapshot was captured with UART TX bytes in flight —
    // the restored guest's 8250 driver then waits forever for a TX
    // interrupt the re-created serial device never delivers, and every log
    // line from the VM silently disappears. A healthy restored fc-agent
    // writes one console line when it queues its restore-progress lines on
    // this output connection ("N progress lines queued for the host over
    // vsock"; the lines themselves stay off the console,
    // fc-agent/src/console.rs), and writes them all to the console when it
    // cannot queue them within 10 s, so zero console lines 30 s after
    // this point is proof of a poisoned
    // snapshot. One loud error naming the snapshot instead of a trail of
    // mystery test failures. The mid-TX-UART diagnosis is Firecracker-only
    // (8250 on ttyS0); Cloud Hypervisor restores use the hvc0 virtio
    // console, so they get a backend-neutral missing-console error.
    // A clone whose output never connected gives the recording's claim up here, so another
    // clone of the generation records.
    let write_set_claim = write_set_claim.take().filter(|_| output_connected);
    let write_set_probe = args.write_set_probe;
    if write_set_probe && write_set_claim.is_none() {
        warn!("the write-set probe's output never connected; stopping it unrecorded");
        super::common::request_process_shutdown();
    }
    if !output_connected {
        drop(probe_write_set_done.take());
    }
    if output_connected {
        if write_set_probe {
            // The probe's server tracked its writes; RECORD_AFTER after the restore completed,
            // they are published as the generation's provisional write set. The probe then
            // stops once it is also healthy (the startup arm below); its server has recorded
            // the working set by then.
            if let (Some(claim), Some(tracker), Some(done)) = (
                write_set_claim,
                write_tracker.clone(),
                probe_write_set_done.take(),
            ) {
                let cancel = health_cancel_token.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        _ = tokio::time::sleep(crate::storage::write_set::RECORD_AFTER) => {}
                    }
                    let runs = tracker.runs();
                    match tokio::task::spawn_blocking(move || claim.publish_provisional(runs)).await
                    {
                        Ok(Ok(ranges)) => {
                            info!(ranges, "recorded a provisional write set for this snapshot")
                        }
                        Ok(Err(error)) => warn!(
                            error = %format!("{error:#}"),
                            "recorded no write set for this snapshot generation"
                        ),
                        Err(error) => warn!(%error, "the write-set recording task failed"),
                    }
                    let _ = done.send(());
                });
            }
        } else {
            // One clone per generation records its write set: the one that claimed the
            // recording before its restore opens its VMM's maps and pagemap now, then reads
            // them RECORD_AFTER later.
            let claimed = match (write_set_claim, vm_manager.pid()) {
                (Some(claim), Ok(vmm_pid)) => claim.open(vmm_pid).map_or_else(
                    |error| {
                        debug!(error = %format!("{error:#}"), "not recording the write set");
                        None
                    },
                    Some,
                ),
                _ => None,
            };
            // For `record_write_set`: dropped when the recording is over, which is now when
            // this clone makes none.
            let done = probe_write_set_done.take();
            if let Some(recording) = claimed {
                let cancel = health_cancel_token.clone();
                let command = recorded_command(args.record_write_set)
                    .map(|command| (command, clone_vsock_base.clone(), vm_id.clone()));
                tokio::spawn(async move {
                    let _done = done;
                    let command = command
                        .as_ref()
                        .map(|(command, vsock, vm_id)| run_recorded_command(command, vsock, vm_id));
                    let Some(set) = read_write_set(
                        recording,
                        crate::storage::write_set::Recording::read,
                        crate::storage::write_set::RECORD_AFTER,
                        &cancel,
                        command,
                    )
                    .await
                    else {
                        return;
                    };
                    let published = match set {
                        Ok((recording, runs)) => {
                            tokio::task::spawn_blocking(move || recording.publish(runs)).await
                        }
                        Err(error) => Ok(Err(error)),
                    };
                    match published {
                        Ok(Ok(ranges)) => info!(ranges, "recorded the snapshot's write set"),
                        Ok(Err(error)) => warn!(
                            error = %format!("{error:#}"),
                            "recorded no write set for this snapshot generation"
                        ),
                        Err(error) => warn!(%error, "the write-set recording task failed"),
                    }
                });
            }
        }
        let console_lines = vm_manager.console_line_counter();
        let backend = vm_manager.backend();
        let snapshot_name = snapshot_name.clone();
        let vm_id = vm_id.clone();
        // 30s, not a few seconds: a freshly restored VM can be CPU-starved for a
        // while (see the untimed output-connect wait above), fc-agent's
        // console gate releases up to ~500ms after WarmStart, and its one
        // console line follows this connection. A poisoned
        // snapshot's serial is dead FOREVER, so a generous window costs nothing.
        // Cancel-aware so it can't fire after the VM is torn down.
        let watchdog_cancel = health_cancel_token.clone();
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                if console_lines.load(std::sync::atomic::Ordering::Relaxed) > 0 {
                    return;
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
                    _ = watchdog_cancel.cancelled() => return,
                }
            }
            match backend {
                crate::hypervisor::Backend::Firecracker => tracing::error!(
                    vm_id = %vm_id,
                    snapshot = %snapshot_name,
                    "fc-agent's output vsock reconnected after restore but NO serial \
                     console line arrived within 30s — snapshot '{}' almost certainly \
                     captured the guest UART mid-transmit and every restore of it will \
                     have a dead serial console. Recreate the snapshot.",
                    snapshot_name
                ),
                crate::hypervisor::Backend::CloudHypervisor => tracing::error!(
                    vm_id = %vm_id,
                    snapshot = %snapshot_name,
                    "fc-agent's output vsock reconnected after restore but NO console \
                     output arrived within 30s — restores of snapshot '{}' come up with \
                     a dead guest console. Recreate the snapshot.",
                    snapshot_name
                ),
            }
        });
    }

    // Verify the restored guest is reachable before starting the health monitor.
    // After snapshot restore, pasta may not have learned the guest's MAC yet.
    // Readiness requires a TCP answer from the guest on a published port (SYN-ACK
    // or RST — either proves the guest's kernel spoke) AND a resolved ARP entry,
    // then probes each forwarded port via pasta. The guest-side TCP answer is what
    // observes the guest: pasta answers a host-side connect on its own, the
    // neighbour entry outlives the guest going quiet, and an ICMP echo requirement
    // would fail a guest that legitimately sets icmp_echo_ignore_all=1 — the
    // policy test_clone_port_forward_rootless deliberately snapshots.
    //
    // On failure (the VM crashed during the wait above, or pasta's port probe timed out)
    // skip the monitor/wait section and fall through to the shared cleanup below before
    // propagating the error — returning early here would leak the network namespace,
    // state file, loopback IP, and data directory that only cleanup_vm removes.
    let verify_result = match output_handshake_result {
        Err(error) => Err(error),
        // The VMM is being killed: there is no guest to verify.
        Ok(OutputHandshake::WatchdogKilled) => Ok(()),
        Ok(_) => tokio::select! {
            result = network.verify_port_forwarding() => {
                result.context("port forwarding verification failed after snapshot restore")
            }
            _ = cancel.cancelled() => {
                info!(vm_id = %vm_id, "shutdown requested before port forwarding verification completed");
                Ok(())
            }
        },
    };
    // The server can kill the VMM after the load as well, while the guest has yet to answer.
    let verify_result = match verify_result {
        Err(error) if served => {
            let error = with_the_vmms_exit(error, vm_manager.wait()).await;
            Err(with_the_servers_reason(error).await)
        }
        result => result,
    };

    if verify_result.is_err() {
        super::common::record_restore_failed(&state_manager, &vm_id).await;
    }
    // A restore that will not be published gives the publication lock back here, after
    // the state says why, so a create that was waiting reads `failed` and is refused.
    if killed_in_handshake || verify_result.is_err() {
        drop(publication_lock.take());
    }

    // Set when the VMM exited on its own: the container exit code the guest reported, or
    // None when it reported none. Left None when fcvm stopped the VM (a signal, a memory
    // server's death, an interrupted startup snapshot).
    let mut vm_exit: Option<Option<i32>> = None;
    // Set when the VMM died on its own instead of fcvm stopping it — the authoritative
    // failure signal a caller sees for a clone whose memory could not be served.
    let mut clone_failure: Option<String> = None;
    let mut health_monitor_handle = None;
    let mut lifecycle_ready_result: Result<()> = Ok(());
    let mut lifecycle_cancelled = false;
    // What a prepare's restore did (`SnapshotRunArgs::prepare`), when it got that far.
    let mut prepare_result: Option<Result<super::podman::PreparedSnapshot>> = None;

    if killed_in_handshake {
        // The watchdog killed the VMM before the handshake completed. Reap it and report the
        // container's exit code, as the supervision loop does for the same kill.
        let status = vm_manager.wait().await;
        info!(status = ?status, "Firecracker child exited after the power-off watchdog's kill");
        clone_failure = clone_failure_after_vmm_exit(
            &status,
            false,
            true,
            crate::uffd::failure::reason_after_exit(&data_dir, &status, served).await,
        );
        let code = if let Some(handle) = tty_handle.take() {
            handle.join().ok().and_then(|r| r.ok())
        } else {
            super::podman::read_container_exit_code(&container_exit_seen, &data_dir).await
        };
        info!(container_exit_code = ?code, "container exit code");
        vm_exit = Some(code);
    } else if verify_result.is_ok() {
        // Spawn health monitor task with startup snapshot trigger support
        health_monitor_handle = Some(crate::health::spawn_health_monitor_full(
            vm_id.clone(),
            vm_state.pid,
            paths::state_dir(),
            Some(health_cancel_token.clone()),
            Some(container_started.clone()),
            startup_tx.map(|signal| crate::health::FirstHealthy {
                signal,
                confirm_running: snapshots_at_first_healthy(&args),
            }),
        ));

        // Get disk path for startup snapshot creation
        let disk_path = disk_dir.join("disks/rootfs.raw");

        // Watch the memory server for as long as this clone runs on restored memory,
        // not just at connect time. A guest reboot ends that, and the relaunch drops
        // the watch.
        //
        // A UFFD-restored clone's guest RAM is served by that process. If it dies, the
        // clone does not crash and does not read zeroes — it FREEZES. Firecracker keeps
        // its own reference to the userfaultfd ("Save UFFD in order to keep it open in
        // the Firecracker process, as well." — firecracker `src/vmm/src/lib.rs`), so the
        // server's death is not the final `fput`; `userfaultfd_release()` never runs, the
        // VMAs are never unregistered, and every fault waits forever. Verified on a live
        // clone: both vCPUs parked in `wchan=handle_userfault` 30s after its server was
        // SIGKILLed, with no exit status, no signal, and nothing in any log.
        //
        // Opened HERE rather than inside the loop so that "cannot watch" fails the
        // restore immediately, and every later wakeup means exactly one thing: it died.
        // Only served clones need this — a file-backed restore owns its memory outright,
        // so `serve_pid` is None and no watch exists.
        let mut serve_watch = match serve_pid {
            Some(pid) => match crate::utils::ProcessWatch::open(pid) {
                Ok(Some(watch)) => Some(watch),
                Ok(None) => {
                    clone_failure = Some(format!(
                        "its memory server (PID {pid}) was already gone before this clone \
                         started; its unfaulted pages can never be served"
                    ));
                    None
                }
                Err(error) => {
                    clone_failure = Some(format!(
                        "fcvm could not watch its memory server (PID {pid}): {error}"
                    ));
                    None
                }
            },
            None => None,
        };

        // This is the final publication barrier for ordinary restored clones: setup
        // ownership has transferred, the signal streams and companion listeners exist,
        // the serial watchdog is armed when applicable, the health monitor is running,
        // and any serve-process pidfd has been pinned. A cancellation observed before
        // this point deliberately leaves lifecycle_ready=false while cleanup runs.
        // A prepare's disposable VM is never published, as on a cold prepare, so no other
        // command can adopt or snapshot it.
        if clone_failure.is_none() && args.prepare.is_none() {
            match lifecycle_gate.publish(&state_manager, &mut vm_state).await {
                Ok(super::common::LifecycleReadyOutcome::Published) => {}
                Ok(super::common::LifecycleReadyOutcome::Cancelled) => {
                    lifecycle_cancelled = true;
                }
                Err(error) => lifecycle_ready_result = Err(error),
            }
        }
        // Published, or failed before it could be: either way a snapshot of the clone no
        // longer waits. A clone that lost its memory server says so first.
        if clone_failure.is_some() {
            super::common::record_restore_failed(&state_manager, &vm_id).await;
        }
        drop(publication_lock.take());

        if let (Some(prepare), None) = (args.prepare.as_ref(), clone_failure.as_ref()) {
            let restored = restored_prepare(
                prepare,
                startup_rx.take(),
                &cancel,
                vm_manager.as_mut(),
                args.balloon,
                &vm_state,
                &disk_path,
                &volume_configs,
                &volume_servers.tables,
            )
            .await;
            // As a cold prepare does: a source that stopped says what its container exited with.
            prepare_result = Some(match restored {
                Err(error) => Err(super::podman::with_container_exit_code(
                    error,
                    &container_exit_seen,
                    &data_dir,
                )
                .await),
                ok => ok,
            });
        }

        let mut watchdog_killed = false;
        // Wait for cancellation, VM exit, memory-server death, or startup snapshot trigger.
        // A prepare's VM is done once its snapshot is installed or its wait failed.
        while args.prepare.is_none()
            && clone_failure.is_none()
            && lifecycle_ready_result.is_ok()
            && !lifecycle_cancelled
        {
            tokio::select! {
                _ = cancel.cancelled() => {
                    vm_exit = None;
                    break;
                }
                // The container has exited and the guest has not powered off in time. Kill the
                // VMM; the wait arm below then wakes as for any exit, and the kill is not a failure.
                _ = watchdog.expired() => {
                    warn!(
                        deadline_s = super::podman::GUEST_POWEROFF_DEADLINE.as_secs(),
                        log = ?vm_manager.vmm_log_path(),
                        "the guest did not power off after the container exited; killing the VMM"
                    );
                    if let Err(error) = watchdog.fire(vm_manager.as_mut()) {
                        // Through the common cleanup below, not a `?` past it: the VMM may still
                        // be alive, and the holder, network helpers and state file are ours to remove.
                        clone_failure = Some(format!(
                            "its guest did not power off after the container exited, and fcvm \
                             could not kill the VMM: {error:#}"
                        ));
                        break;
                    }
                    watchdog_killed = true;
                }
                // `serve_watch` is None for file-backed restores and after a relaunch, so
                // this branch is disabled entirely then rather than firing on a dummy
                // future.
                Some(()) = async {
                    match serve_watch.as_mut() {
                        Some(w) => { w.exited().await; Some(()) }
                        None => None,
                    }
                } => {
                    // Every page this clone has not already faulted in just became
                    // unreachable, and an unserved fault waits forever rather than
                    // failing. Recording the failure is enough: the shared reporting
                    // path below logs it, marks the state file, and the post-loop
                    // `bail!` turns it into a non-zero exit. `cleanup_vm` then kills the
                    // VMM — a wedged task waits in TASK_KILLABLE (`fs/userfaultfd.c`), so
                    // SIGKILL does reap it, measured under 2s on an already-parked clone.
                    // That reap is enforced (5s ceiling, concurrent clones) by
                    // `concurrent_sigkill_reaps_clones_parked_on_unserved_faults` in
                    // tests/test_snapshot_clone.rs, so a kernel rebase that breaks the
                    // killable property fails a test instead of wedging a runner.
                    clone_failure = Some(format!(
                        "its memory server (PID {}) exited while this clone was still \
                         running. Every page not already faulted in is unreachable, and \
                         an unserved fault waits forever rather than failing, so the \
                         clone was killed rather than left frozen with no error.",
                        serve_pid.unwrap_or(0)
                    ));
                    vm_exit = None;
                    break;
                }
                // The namespace holder or pasta died: the clone has lost its network for
                // good. Report the companion's own name, status and stderr (#852).
                (pid, status) = crate::companion::registered_exit(&mut holder_child) => {
                    let message =
                        crate::companion::describe_registered("namespace holder", pid, status)
                            .await;
                    clone_failure = Some(format!("a process it depends on died: {message}"));
                    vm_exit = None;
                    break;
                }
                status = network.companion_exited() => {
                    let message = network.describe_companion_exit(status).await;
                    let message =
                        crate::companion::network_death_report(message, &mut holder_child).await;
                    clone_failure = Some(format!("a process it depends on died: {message}"));
                    vm_exit = None;
                    break;
                }
                message = crate::companion::task_death("egress proxy", &mut egress_proxy_handle) => {
                    clone_failure = Some(format!("a process it depends on died: {message}"));
                    vm_exit = None;
                    break;
                }
                status = vm_manager.wait() => {
                    info!(status = ?status, "Firecracker child exited");

                    // Guest reboot? Relaunch in place as a cold boot from the
                    // provisioned disk (disk-only-clone semantics): same fcvm
                    // process, network, holder, status and output listeners, and health
                    // monitor. The restore's boot-plan listener is stopped below.
                    // Authoritative (drain-handshake backed) answer to "did the GUEST ask
                    // for this?". A reboot is an orderly guest action even when this clone
                    // shape cannot be relaunched in place, so it must not be classified as
                    // a failure below.
                    let guest_rebooted = super::podman::wait_for_reboot_decision(
                        &reboot_requested,
                        &status_handle,
                        &status_socket_path,
                    )
                    .await;
                    if guest_rebooted {
                        reboot_requested.store(false, std::sync::atomic::Ordering::Release);
                        // Clear racing pre-reboot exit signal/files (fresh lifecycle).
                        container_exit_seen.store(false, std::sync::atomic::Ordering::Release);
                        watchdog.rearm();
                        watchdog_killed = false;
                        let _ = std::fs::remove_file(data_dir.join("container-exit"));
                        let _ = std::fs::remove_file(data_dir.join("container-ready"));
                        let _ = std::fs::remove_file(data_dir.join(crate::health::CONTAINER_HEALTH_FILE));
                        // The relaunched fc-agent cold-boots and re-sends cache-ready.
                        // Its predecessor's Restored verdict must not answer it —
                        // nothing will publish restore readiness to a rebooted clone,
                        // so "cache-restored" here would hang it exactly the way the
                        // resumed source used to hang (#799).
                        *cache_verdict.lock().unwrap() =
                            super::podman::CacheVerdict::Continue;
                        // Build the cold-boot relaunch plan ON DEMAND: only a rebooting
                        // clone needs it, and assembling it (kernel/initrd resolution,
                        // launch config) cost ~19ms up front on EVERY clone — waste for
                        // one-shot clones that never reboot. A guest reboot already pays
                        // a full cold boot, so plan assembly here is noise; a build
                        // failure has the same outcome as the old eager path (the reboot
                        // terminates the clone), just diagnosed at reboot time.
                        // A Cloud Hypervisor clone relaunches under Cloud Hypervisor, as a
                        // cold Cloud Hypervisor run does, so a cached `podman run` keeps
                        // the reboot support its cold boot has. A --gpu clone does not: a
                        // cold boot would come back without the devices the restore
                        // attached.
                        let reboot_plan = if !gpus.is_empty() {
                            None
                        } else {
                            // The host's name servers of now, not of the restore.
                            let boot_inputs = super::podman::GuestBootInputs::resolve(
                                snapshot_config.metadata.source_dns_override(),
                                &runtime_config,
                                network_mode,
                            )
                            .await;
                            match build_clone_reboot_plan(
                                &snapshot_config.metadata,
                                &port_mappings,
                                &vm_name,
                                args.cpu.unwrap_or(snapshot_config.metadata.vcpu),
                                args.mem.unwrap_or(snapshot_config.metadata.memory_mib),
                                vm_state.config.balloon_device(),
                                args.non_blocking_output,
                                vm_state.config.ipv6_prefix.as_ref(),
                                args.ipv6_address,
                                args.host_ipv6,
                                &network_config,
                                &runtime_config,
                                &disk_dir.join("disks/rootfs.raw"),
                                &clone_vsock_base,
                                // The clone's own mode, which may be its run's override.
                                vm_state.config.guest_thp.clone(),
                                boot_inputs,
                                args.host_loopback_ports.as_ref(),
                            )
                            .await
                            {
                                Ok(plan) => Some(plan),
                                Err(e) => {
                                    warn!(
                                        error = %e,
                                        "reboot-in-place unavailable for this clone — treating reboot as VM exit"
                                    );
                                    None
                                }
                            }
                        };
                        if let Some((plan, synth_args, volume_mappings)) = reboot_plan.as_ref() {
                            info!("guest rebooted — relaunching restored clone in place (cold boot)");
                            // The relaunched guest boots from its own disk, so the clone no
                            // longer depends on (or belongs to) its memory server. Recorded
                            // under the state lock BEFORE the relaunch, which is the lock a
                            // serve shutdown reads it under before it signals a clone, so a
                            // shutdown either stops this clone before this point or leaves it
                            // alone (#1078). A clear that fails leaves the clone the server's,
                            // and its watch on the server armed.
                            let detached = state_manager
                                .update_state(&vm_id, |state| {
                                    state.config.snapshot_name = None;
                                    state.config.serve_pid = None;
                                })
                                .await;
                            match detached {
                                Ok(Some(_)) => {
                                    // The rebooted VM's memory is a fresh boot, not a
                                    // descendant of the restored snapshot: a later
                                    // `snapshot create` takes a full snapshot, never a
                                    // bogus diff.
                                    vm_state.config.snapshot_name = None;
                                    vm_state.config.serve_pid = None;
                                    // The watch on that server ends with the dependence.
                                    // Left armed, the server's exit would fail a VM that
                                    // boots from its disk and has no page left for the
                                    // server to serve.
                                    serve_watch = None;
                                }
                                Ok(None) => warn!(
                                    "the clone's state file is gone; it stays its memory \
                                     server's clone through the relaunch"
                                ),
                                Err(error) => warn!(
                                    error = %format!("{error:#}"),
                                    "could not record that the rebooted clone no longer \
                                     depends on its memory server; it stays the server's \
                                     clone through the relaunch"
                                ),
                            }
                            // The restore's control plane ends with the restored guest.
                            // The boot-plan listener still serves this restore's epoch,
                            // and the agent of the guest booting now has handled none. It
                            // reads that listener whenever its snapshot boundary is armed,
                            // so with the listener left up, the next snapshot of this VM
                            // hands it the old epoch: it runs the restore sequence on a VM
                            // that was not restored, the sequence fails, and the guest
                            // shuts down. Awaiting the aborted task drops the listener
                            // before the new guest runs.
                            if let Some(handle) = bootplan_handle.take() {
                                handle.abort();
                                let _ = handle.await;
                            }
                            let _ = tokio::fs::remove_file(&bootplan_socket).await;
                            // This cold boot attaches the balloon with the clone's
                            // free page reporting switch (the plan's args). It is not
                            // followed by the check `podman run` makes of the guest's
                            // balloon (`settle_balloon_check`): the status listener
                            // here hands no ask to this loop. The plan boots the
                            // kernel profile the snapshot's source booted, with extra
                            // kernel arguments from this process's FCVM_BOOT_ARGS
                            // only, so this boot can differ from the one that passed
                            // the check and can come up with an inactive balloon. A
                            // memory snapshot of it is then refused
                            // (`snapshot_balloon_device`).
                            let relaunch_result = async {
                                // The backend's VmManager still holds the restore-time
                                // namespace fields; a minimal spec reuses them.
                                let relaunch_spec = crate::hypervisor::ProcessSpec {
                                    binary: plan.firecracker_bin.clone(),
                                    extra_args: plan.fc_args.clone(),
                                    ..Default::default()
                                };
                                vm_manager
                                    .spawn(&relaunch_spec)
                                    .await
                                    .context("relaunching the VMM after guest reboot")?;
                                super::podman::configure_and_boot_vm(
                                    vm_manager.as_mut(),
                                    plan,
                                    synth_args,
                                    &network_config,
                                    &mut vm_state,
                                    &disk_dir,
                                    &vm_id,
                                    volume_mappings,
                                    None,
                                    plan.bootplan_over_vsock,
                                )
                                .await
                            }
                            .await;
                            match relaunch_result {
                                Ok(relaunch_bootplan) => {
                                    // The relaunched guest's boot-plan listener: it carries
                                    // no restore epoch, and the guest steps its clock at
                                    // boot from the host time it stamps. Owned here so the
                                    // exit path aborts it like the restore's.
                                    bootplan_handle = relaunch_bootplan;
                                    vm_state.config.booted_this_fcvms_agent();
                                    // The rebooted guest set up the ports of the
                                    // clone's own mappings when it booted.
                                    let rebooted_ports =
                                        crate::network::GuestPort::of(&vm_state.config.port_mappings);
                                    vm_state.config.published_guest_ports =
                                        Some(rebooted_ports.clone());
                                    let _ = state_manager
                                        .update_state(&vm_id, |state| {
                                            state.config.booted_this_fcvms_agent();
                                            state.config.published_guest_ports = Some(rebooted_ports);
                                        })
                                        .await;
                                    startup_rx = None;
                                    continue;
                                }
                                Err(e) => {
                                    warn!(error = %e, "in-place relaunch after reboot failed; treating as VM exit");
                                }
                            }
                        } else {
                            warn!("guest rebooted but reboot-in-place is unavailable for this clone; treating as VM exit");
                        }
                    }

                    // The VMM went away while we were still supervising it — fcvm has not
                    // asked it to stop yet (a SIGTERM to fcvm takes the `cancel` arm above,
                    // and cleanup_vm's kill only runs after this loop), and the guest did
                    // not ask for a reboot. An abnormal status here therefore means the VMM
                    // died on its own or was killed by someone else — including this
                    // snapshot's memory server failing closed on a clone whose faults it
                    // could not serve. Record it so the clone reports FAILED instead of
                    // exiting 0 as if nothing happened.
                    let served_failure = crate::uffd::failure::reason_after_exit(
                        &data_dir,
                        &status,
                        serve_pid.is_some() || implicit_uffd_handle.is_some(),
                    )
                    .await;
                    clone_failure = clone_failure_after_vmm_exit(
                        &status,
                        guest_rebooted,
                        watchdog_killed,
                        served_failure,
                    );
                    // A TTY run's exit code comes from the TTY session; any other run's from
                    // the "exit:" the guest sent on the status channel, which the status
                    // listener wrote to `container-exit` (the drain handshake above proved it
                    // has handled everything the guest sent).
                    let container_exit_code = if let Some(handle) = tty_handle.take() {
                        let code = handle.join().ok().and_then(|r| r.ok());
                        info!(container_exit_code = ?code, "TTY container exit code");
                        code
                    } else {
                        let code = super::podman::read_container_exit_code(
                            &container_exit_seen,
                            &data_dir,
                        )
                        .await;
                        info!(container_exit_code = ?code, "container exit code");
                        code
                    };
                    vm_exit = Some(container_exit_code);
                    break;
                }
                // Handle startup snapshot creation when health becomes healthy. The
                // health monitor defers publishing Healthy until `startup_ack` is sent
                // (or dropped by the abort paths below), so no client can observe
                // Healthy while the snapshot pause has the vCPUs stopped.
                Ok(startup_ack) = async {
                    match startup_rx.as_mut() {
                        Some(rx) => rx.await,
                        None => std::future::pending().await,
                    }
                } => {
                    // Oneshot channel - prevent further attempts
                    startup_rx = None;

                    if let Some(ref base_key) = args.startup_snapshot_base_key {
                        let startup_key = startup_snapshot_key(
                            base_key,
                            args.balloon,
                            args.host_ipv6,
                            crate::commands::podman::host_proxy_identity().as_deref(),
                            args.host_loopback_ports.as_ref(),
                            args.allow_host_metadata,
                        );

                        // Skip if startup snapshot already exists. Both backends take one
                        // (`create_podman_snapshot`): a Cloud Hypervisor clone saves a full
                        // snapshot, a Firecracker one a diff on the snapshot it came from.
                        if check_podman_snapshot(&startup_key).await.is_some() {
                            info!(snapshot_key = %startup_key, "Startup snapshot already exists, skipping");
                        } else {
                            info!(snapshot_key = %startup_key, "Creating startup snapshot (VM healthy)");

                            // Use select! so SIGTERM can abort startup snapshot immediately.
                            // Startup snapshots are optional (just caching), so if the VM is
                            // paused mid-snapshot, cleanup will kill it via vm_manager.kill().
                            // The diff parent is resolved inside create_podman_snapshot under
                            // the per-VM snapshot lock (re-read from the state file), so a
                            // concurrent `fcvm snapshot create` cannot leave us with a stale base.
                            let snap = CreateSnapshotParams::cache_entry(
                                SnapshotVmm::of(vm_manager.as_ref())?,
                                &startup_key,
                                BalloonRequirement::StartedAt(args.balloon),
                                &vm_state,
                                &disk_path,
                                &volume_configs,
                                &volume_servers.tables,
                            );
                            tokio::select! {
                                outcome = create_snapshot_interruptible(
                                    &snap,
                                    &cancel,
                                    super::common::SnapshotSourceDisposition::Resume,
                                ) => {
                                    match outcome {
                                        SnapshotOutcome::Interrupted => {
                                            vm_exit = None;
                                            break;
                                        }
                                        SnapshotOutcome::Existing => {
                                            // Another process's snapshot holds another guest's
                                            // memory. The clone keeps the snapshot it was
                                            // restored from as its diff parent (#1231).
                                            info!(
                                                snapshot_key = %startup_key,
                                                "Startup snapshot installed by another process; \
                                                 not recorded as this VM's diff parent"
                                            );
                                        }
                                        SnapshotOutcome::Created(generation) => {
                                            info!(snapshot_key = %startup_key, "Startup snapshot created successfully");
                                            vm_state.config.snapshot_name = Some(startup_key.clone());
                                            vm_state.config.snapshot_generation = Some(generation);
                                        }
                                        SnapshotOutcome::Failed(e) => {
                                            warn!(snapshot_key = %startup_key, error = %e, "Failed to create startup snapshot");
                                        }
                                        SnapshotOutcome::NotTaken => {
                                            // The creator logged why. The clone keeps the pre-start
                                            // snapshot as its parent and saves no startup snapshot.
                                        }
                                    }
                                }
                                _ = cancel.cancelled() => {
                                    info!(snapshot_key = %startup_key, "Startup snapshot aborted by shutdown signal");
                                    vm_exit = None;
                                    break;
                                }
                            }
                        }
                    }
                    // Snapshot attempt over (created, skipped, or failed) and the VM is
                    // resumed — let the health monitor publish Healthy. The break/abort
                    // paths above drop `startup_ack`, which unblocks it the same way.
                    let _ = startup_ack.send(());
                    // The probe is healthy now; it stops once its write set is published too.
                    if let Some(published) = probe_write_set_published.take() {
                        tokio::spawn(async move {
                            let _ = published.await;
                            super::common::request_process_shutdown();
                        });
                    }
                    // Continue waiting for VM exit or signals
                }
            }
        }
    }

    // ONE place that reports a failed clone, whichever arm set it: the VMM dying under
    // us, or the memory server disappearing. Both are "this clone did not do its job",
    // and both must reach a caller the same way.
    //
    // Deliberately BEFORE cleanup_vm: it deletes the state file moments from now, and
    // the point of writing `failed` is that anything watching `fcvm ls` sees a failure
    // rather than a VM that merely vanished. The durable signal is this process's
    // non-zero exit, published by the `bail!` further down.
    if let Some(ref reason) = clone_failure {
        error!(vm_id = %vm_id, snapshot = %snapshot_name, "clone FAILED: {}", reason);
        if let Err(e) = state_manager
            .update_state(&vm_id, |state| {
                state.status = VmStatus::Failed;
                state.health_status = crate::state::HealthStatus::Unhealthy;
            })
            .await
        {
            warn!(vm_id = %vm_id, error = %e, "could not record clone failure in state");
        }
    }

    // Stop implicit UFFD server if running
    implicit_uffd_cancel.cancel();
    tty_cancel.cancel();
    // The status listener never exits on its own (no idle timeout) — abort it.
    status_handle.abort();
    let _ = status_handle.await;
    if let Some(handle) = egress_proxy_handle.take() {
        handle.abort();
        let _ = handle.await;
    }
    if let Some(handle) = bootplan_handle.take() {
        handle.abort();
        let _ = handle.await;
    }
    if let Some(handle) = restore_completion_handle.take() {
        handle.abort();
        let _ = handle.await;
    }

    // Cleanup common resources. A prepare's teardown is verified, as on a cold prepare,
    // so it never reports an installed snapshot beside host state that survived.
    let cleanup_context = super::common::CleanupContext {
        vm_id: vm_id.clone(),
        volume_server_handles: volume_servers.handles,
        volume_tables: volume_servers.tables,
        data_dir: data_dir.clone(),
        disk_dir: disk_dir.clone(),
        health_cancel_token: Some(health_cancel_token),
        health_monitor_handle,
        output_listener_handle: output_handle, // abort output listener task
        container_log,
    };
    // A run that ends as it should is the last VM of this process. After a failed one `podman
    // run` may boot another here, which belongs in the scope.
    if args.prepare.is_none()
        && clone_failure.is_none()
        && verify_result.is_ok()
        && lifecycle_ready_result.is_ok()
    {
        crate::cgroup::start_leaving();
        network.leave_link_to_kernel();
    }
    let cleanup_result = if args.prepare.is_some() {
        super::common::cleanup_vm_verified(
            cleanup_context,
            vm_manager.as_mut(),
            &mut holder_child,
            network.as_mut(),
            &state_manager,
        )
        .await
    } else {
        super::common::cleanup_vm(
            cleanup_context,
            vm_manager.as_mut(),
            &mut holder_child,
            network.as_mut(),
            &state_manager,
        )
        .await;
        Ok(())
    };

    if let Some(handle) = implicit_uffd_handle.take() {
        match handle.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!(error = format!("{error:#}"), "implicit UFFD server failed"),
            Err(error) => {
                warn!(error = %error, "implicit UFFD server task did not join cleanly")
            }
        }
    }
    if let Some(handle) = tty_handle.take() {
        match tokio::task::spawn_blocking(move || handle.join()).await {
            Ok(Ok(Ok(_))) => {}
            Ok(Ok(Err(error))) => warn!(error = %error, "TTY listener cleanup failed"),
            Ok(Err(_)) => warn!("TTY listener panicked during cleanup"),
            Err(error) => warn!(error = %error, "could not join TTY cleanup task"),
        }
    }

    // Propagate post-restore verification failure only after cleanup has run
    let verified = verify_result.and(lifecycle_ready_result);
    if args.prepare.is_some() {
        let operation = verified.and_then(|()| match clone_failure {
            Some(reason) => Err(anyhow::anyhow!(
                "disposable prepare VM '{vm_name}' FAILED: {reason}"
            )),
            None => prepare_result.unwrap_or_else(|| {
                Err(anyhow::anyhow!(
                    "interrupted before the container became healthy"
                ))
            }),
        });
        // Teardown has copied the container's output to /tmp; a failed prepare's error ends
        // with its last lines and names the file, as a cold prepare's does.
        let operation = operation.map_err(|error| {
            let tmp = std::path::Path::new("/tmp");
            super::podman::with_container_output(
                error,
                &super::common::saved_log_path(tmp, "container", &vm_id),
                &super::common::saved_log_path(tmp, "container.1", &vm_id),
            )
        });
        *prepared_out = Some(super::podman::finish_prepare(operation, cleanup_result)?);
        return Ok(());
    }
    verified?;

    // A clone whose VMM died under us is a FAILED clone, not a finished one. Reporting it
    // only in the log would leave the caller — a benchmark harness, a request router, a
    // `snapshot run` in a script — believing the clone completed normally, which is exactly
    // how unserved (zero-page) guest memory turns into unattributable bad output.
    if let Some(reason) = clone_failure {
        bail!("clone '{}' FAILED: {}", vm_name, reason);
    }

    // A VM that exited on its own reports its container the way a cold boot does.
    match vm_exit {
        Some(container_exit_code) => super::podman::container_exit_status(container_exit_code),
        None => Ok(()),
    }
}

/// The rest of a `podman prepare` whose disposable VM was restored from its pre-start
/// snapshot: wait for the VM's first Healthy within the prepare's budget, then install the
/// startup snapshot at the prepare's target with the VM left paused, as a cold prepare
/// does (`run_prepare_loop`). The VM never acknowledges Healthy, and is torn down after.
#[allow(clippy::too_many_arguments)]
async fn restored_prepare(
    prepare: &super::podman::PreparedRestore,
    startup_rx: Option<tokio::sync::oneshot::Receiver<crate::health::StartupSnapshotAck>>,
    cancel: &tokio_util::sync::CancellationToken,
    vm_manager: &mut dyn crate::hypervisor::Hypervisor,
    balloon: Option<u32>,
    vm_state: &VmState,
    disk_path: &Path,
    volume_configs: &[VolumeConfig],
    volume_tables: &[crate::volume::TableSource],
) -> Result<super::podman::PreparedSnapshot> {
    let startup_rx = startup_rx.context("prepare restore has no startup health trigger")?;
    let startup_ack = super::podman::await_prepare_healthy(
        startup_rx,
        cancel,
        prepare.ready_timeout,
        vm_manager.wait(),
    )
    .await?;
    let fc_backend = vm_manager
        .as_any()
        .downcast_ref::<crate::hypervisor::firecracker::FirecrackerBackend>()
        .context("podman prepare requires the Firecracker backend")?;
    let prepared = super::podman::install_prepared_startup_snapshot(
        fc_backend,
        &prepare.target,
        balloon,
        vm_state,
        disk_path,
        volume_configs,
        volume_tables,
        cancel,
    )
    .await?;
    // Never acknowledge Healthy in the disposable source; dropping the ack releases the
    // monitor so its task can observe cancellation.
    drop(startup_ack);
    Ok(prepared)
}

/// What a VMM exit means for the clone's report. A guest reboot is orderly, and so is a VMM that
/// fcvm's own power-off watchdog killed after the container had exited (#998); any other signal
/// death or unreadable status is something that happened to the clone.
///
/// `served_failure` is the reason the clone's memory server recorded before it killed the VMM
/// for faults it could no longer serve (`uffd::failure`). It decides the report whoever else
/// signalled the VMM: the watchdog's kill is idempotent on a VMM the server already killed, so
/// the watchdog flag alone would hide the server's (#1007).
fn clone_failure_after_vmm_exit(
    status: &Result<std::process::ExitStatus>,
    guest_rebooted: bool,
    watchdog_killed: bool,
    served_failure: Option<String>,
) -> Option<String> {
    if let Some(reason) = served_failure {
        return Some(format!(
            "its memory server killed its VMM because it could no longer serve the clone's \
             page faults: {reason}"
        ));
    }
    if guest_rebooted {
        return None;
    }
    // The watchdog's own SIGKILL is expected. A VMM that ended on another signal before that kill
    // landed, and a `wait()` that failed, are still reported.
    let sigkill = |status: &std::process::ExitStatus| {
        std::os::unix::process::ExitStatusExt::signal(status) == Some(libc::SIGKILL)
    };
    if watchdog_killed && status.as_ref().is_ok_and(sigkill) {
        return None;
    }
    vmm_exit_failure(status)
}

/// How long [`with_the_vmms_exit`] waits for a VMM whose connections have closed to be reapable.
const VMM_EXIT_WAIT: Duration = Duration::from_millis(500);

/// `error` with the VMM's own exit in its chain, when that is what ended the command or check.
/// An exiting process closes its sockets before it can be reaped, so an `--exec` connection
/// ends a moment before the exit shows. A VMM that is still running costs the failed command
/// [`VMM_EXIT_WAIT`].
pub(crate) async fn with_the_vmms_exit(
    error: anyhow::Error,
    exit: impl std::future::Future<Output = Result<std::process::ExitStatus>>,
) -> anyhow::Error {
    if error.downcast_ref::<VmmExited>().is_some() {
        return error;
    }
    match tokio::time::timeout(VMM_EXIT_WAIT, exit).await {
        Ok(Ok(status)) => error.context(VmmExited(status)),
        _ => error,
    }
}

/// A failed restore, with what is known of its memory server's part in it.
///
/// `recorded` is the reason the server wrote before it killed the clone's VMM. A server at
/// its concurrent-clone cap kills a refused clone's VMM without writing one when too many
/// refusals are in flight (`Refusals` in `uffd::server`). The clone then sees only that the
/// snapshot load, the request during which the VMM connects to the server, got no answer.
/// It sees the same when the request ran into its timeout and when Firecracker died on its
/// own during the load, so a restore from a `snapshot serve` that failed that way names the
/// server's kill as a possibility and points at the server's log. A load that Firecracker
/// answered with an error was not ended by a kill, and neither was a VMM that exited on a
/// signal it caught: the server kills with SIGKILL.
fn restore_failure_with_its_memory_server(
    error: anyhow::Error,
    recorded: Option<String>,
    serve_pid: Option<u32>,
) -> anyhow::Error {
    if let Some(reason) = recorded {
        return error.context(format!("the memory server killed this clone: {reason}"));
    }
    let Some(serve_pid) = serve_pid else {
        return error;
    };
    let during_the_load = error
        .chain()
        .any(|cause| cause.to_string() == super::common::LOADING_SNAPSHOT);
    let answered = error
        .chain()
        .any(|cause| cause.is::<crate::firecracker::api::ApiRefusal>());
    let crashed = error
        .downcast_ref::<VmmExited>()
        .is_some_and(|VmmExited(status)| firecracker_signal(status).is_some());
    if !during_the_load || answered || crashed {
        return error;
    }
    error.context(format!(
        "the snapshot load got no answer from Firecracker. If the memory server (serve PID \
         {serve_pid}) killed this clone's VMM, it recorded no reason: see the serve log (the \
         server may be at its concurrent-clone cap, {})",
        crate::uffd::MAX_CLONES_ENV
    ))
}

/// Classify how a restored clone's VMM exited: `Some(reason)` when the exit is a FAILURE.
///
/// Called only from the supervise loop, i.e. while fcvm still expects the VMM to be running.
/// Every orderly end of life reaches that point as a clean exit — a guest `poweroff` (PSCI
/// SYSTEM_OFF) and a guest reboot both let Firecracker exit 0, and fcvm's own teardown paths
/// never come through here (SIGTERM to fcvm takes the cancellation arm; `cleanup_vm`'s kill
/// happens after the loop). So a signal death or a non-zero status is, by construction,
/// something that happened TO the clone.
fn vmm_exit_failure(status: &Result<std::process::ExitStatus>) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    let status = match status {
        Ok(status) => status,
        Err(e) => return Some(format!("could not determine how the VMM exited: {e:#}")),
    };
    if let Some(signal) = status.signal() {
        return Some(format!(
            "its VMM was killed by signal {signal} without fcvm asking it to stop. If this \
             clone was restored from a memory server, that server kills clones whose page \
             faults it can no longer serve — a clone left running would read zero-filled \
             pages where guest memory should be. Check the serve process log for the \
             matching 'KILLED the clone's VMM' line."
        ));
    }
    if let Some(signal) = firecracker_signal(status) {
        let cause = if signal == "SIGBUS" {
            " On SIGBUS the host had no page for the guest's memory: its pool of 2 MiB pages \
             can be used up, or a file the memory is mapped from was cut short."
        } else {
            ""
        };
        return Some(format!(
            "its VMM ended on {signal} ({status}).{cause} A memory server's log says whether it \
             could not serve this clone."
        ));
    }
    // NOT a failure classifier for any other exit CODE. Firecracker's exit status does not
    // mean what the obvious reading suggests: across one CI job, 71 of 77 VM exits were
    // status 1 and only 6 were 0 — an orderly guest poweroff routinely exits non-zero.
    // Sixty of those were plain (non-clone) VMs on the podman path, which never consults
    // this function and never cared. Treating non-zero as failure here turned a normal
    // shutdown into `clone FAILED` and made `test_trailing_args_command` red: the
    // container exited 0, the guest powered itself off, and the VMM followed 3.4s later.
    //
    // The signal branch above is the one that carries meaning, and it stays. Real loss of
    // the memory server is detected directly by the pidfd watch in the supervise loop, not
    // inferred from a number.
    None
}

/// Build the up-front reboot plan for a restored clone: everything needed to
/// relaunch it in place as a cold boot from its current provisioned disk when the
/// guest reboots. Returns the plan plus the synthesized RunArgs / volume mappings
/// the shared configure-and-boot primitive consumes.
///
/// Errors when the clone's shape isn't relaunchable yet (extra disks need their
/// already-restored images re-attached, which the cold-boot path doesn't do), or when
/// `host_loopback_ports`, the clone's own limit, keeps the guest from every resolver in
/// `boot_inputs` it would use.
#[allow(clippy::too_many_arguments)]
async fn build_clone_reboot_plan(
    meta: &crate::storage::SnapshotMetadata,
    port_mappings: &[crate::network::PortMapping],
    vm_name: &str,
    cpu: u8,
    mem: u32,
    balloon: Option<crate::firecracker::BalloonDevice>,
    non_blocking_output: bool,
    ipv6_prefix: Option<&String>,
    ipv6_address: Option<std::net::Ipv6Addr>,
    host_ipv6: Option<std::net::Ipv6Addr>,
    network_config: &crate::network::NetworkConfig,
    runtime_config: &RuntimeConfig,
    disk_path: &std::path::Path,
    vsock_socket_path: &std::path::Path,
    guest_thp: Option<String>,
    boot_inputs: super::podman::GuestBootInputs,
    host_loopback_ports: Option<&crate::network::HostLoopbackPorts>,
) -> Result<(
    super::podman::RebootSpec,
    RunArgs,
    Vec<super::podman::VolumeMapping>,
)> {
    if !meta.extra_disks.is_empty() {
        bail!(
            "clone has {} extra disk(s); reboot-in-place doesn't re-attach them yet",
            meta.extra_disks.len()
        );
    }
    if meta.tty {
        bail!("clone uses TTY mode; reboot-in-place doesn't re-create the TTY session yet");
    }
    if let Some(limit) = host_loopback_ports {
        // The servers `build_runtime_boot_args` gives the guest.
        let dns = super::podman::guest_dns(
            network_config.dns_server.as_deref(),
            &boot_inputs.answering().host_dns(),
            &[],
        );
        limit.check_resolvers(&dns.servers)?;
    }

    let synth_args = run_args_from_snapshot_metadata(
        meta,
        port_mappings,
        vm_name.to_string(),
        cpu,
        mem,
        balloon,
        non_blocking_output,
        None,
        ipv6_prefix,
        ipv6_address,
        meta.restore_hook.clone(),
        guest_thp,
        host_ipv6,
    );

    // This runs when the guest reboots, and the relaunched fc-agent mounts the
    // volumes again, so the maps are parsed and checked here, before anything
    // of the relaunch exists.
    let volume_mappings =
        super::podman::checked_volume_mappings(&synth_args, meta.image_disk_path.is_some())?;

    // Same kernel/initrd the source booted with (no setup side effects). The
    // recorded profile matters: a btrfs-profile disk needs a btrfs-capable kernel.
    let kernel_profile = meta.kernel_profile.as_deref().unwrap_or("default");
    let kernel_path = crate::setup::ensure_kernel(kernel_profile, false, false)
        .await
        .context("resolving kernel for reboot plan")?;
    let initrd_path = crate::setup::ensure_fc_agent_initrd(false)
        .await
        .context("resolving fc-agent initrd for reboot plan")?;

    // The relaunch boots under the VMM that made the snapshot. Cloud Hypervisor has no
    // metadata service, so its plan goes over vsock, as a cold Cloud Hypervisor run's does,
    // and Firecracker's extra arguments are not its.
    let (vmm_bin, vmm_args, bootplan_over_vsock) = match meta.hypervisor {
        crate::hypervisor::Backend::Firecracker => (
            crate::commands::common::find_firecracker(runtime_config)?,
            runtime_config.effective_firecracker_args(),
            false,
        ),
        crate::hypervisor::Backend::CloudHypervisor => (
            crate::commands::common::find_cloud_hypervisor()?,
            None,
            true,
        ),
    };

    let launch_config = super::podman::build_launch_config(
        &synth_args,
        disk_path,
        &kernel_path,
        &initrd_path,
        &None,
        runtime_config,
        boot_inputs,
        &volume_mappings,
    );
    let mut boot_args = super::podman::build_runtime_boot_args(network_config, &launch_config);
    if bootplan_over_vsock {
        boot_args.push_str(" fcvm_bootplan=vsock");
    }

    let plan = super::podman::RebootSpec {
        firecracker_bin: vmm_bin,
        fc_args: vmm_args,
        launch_config,
        boot_args,
        track_dirty_pages: false,
        // Re-attach the recorded image device (content-addressed cache file) so an
        // overlay/archive-mode container's image layers survive the reboot.
        image_disk_path: meta.image_disk_path.clone(),
        // The captured store references THIS build's layer link IDs; attach
        // verifies it is still the same file.
        image_disk_identity: meta.image_disk_identity.clone(),
        image_disk_pmem: meta.image_disk_pmem,
        vsock_socket_path: vsock_socket_path.to_path_buf(),
        bootplan_over_vsock,
    };
    Ok((plan, synth_args, volume_mappings))
}

/// Synthesize the `RunArgs` equivalent of a snapshot's captured host-side config.
///
/// Both consumers boot a provisioned disk through the shared podman machinery:
///   * the disk-only cold-boot dispatcher (rootfs_override = captured disk)
///   * the restore path's up-front reboot plan (a rebooted restored clone
///     cold-boots from its current disk in place)
///
/// Container-internal config (command, env, privileged) lives in the captured
/// container, which fc-agent `podman start`s — so it doesn't flow through RunArgs.
///
/// `port_mappings` are the clone's own (`clone_port_mappings`), not `meta`'s. They are
/// written back as `--publish` specs with their host address, because the disk-only
/// dispatcher sets the clone's network up from them.
///
/// `balloon` is the balloon device of the VM being booted, its target and its free
/// page reporting switch: the one recorded in a rebooting clone's state, or the
/// snapshot's for a disk-only clone. The cold boot attaches that device, and
/// attaches none for None.
///
/// `ipv6_prefix` is the prefix the run gives the clone: the one `snapshot run --ipv6-prefix`
/// was given, for a disk-only clone, and the clone's own, for the reboot plan. The prefix
/// the snapshot recorded is never used (#1079). `ipv6_address` is the clone's
/// `--ipv6-address` in the same two cases.
///
/// `restore_hook` is the hook the run gives the clone, resolved by the caller: for a
/// disk-only clone the caller's `--on-restore`, else the recorded one when the command
/// line inherits (`per_restore_setting`); for the reboot plan the clone's own.
///
/// `host_ipv6` is the restoring host's identity address (`snapshot run --host-ipv6`),
/// given to the cold boot as its `HOST_IPV6`, which fc-agent adds to the guest's lo
/// (and eth0 outside routed mode), as a restore gives it to a memory-restored clone.
#[allow(clippy::too_many_arguments)]
fn run_args_from_snapshot_metadata(
    meta: &crate::storage::SnapshotMetadata,
    port_mappings: &[crate::network::PortMapping],
    name: String,
    cpu: u8,
    mem: u32,
    balloon: Option<crate::firecracker::BalloonDevice>,
    non_blocking_output: bool,
    rootfs_override: Option<PathBuf>,
    ipv6_prefix: Option<&String>,
    ipv6_address: Option<std::net::Ipv6Addr>,
    restore_hook: Option<String>,
    guest_thp: Option<String>,
    host_ipv6: Option<std::net::Ipv6Addr>,
) -> RunArgs {
    use crate::cli::args::NetworkMode as CliNetworkMode;

    // Map the captured FcNetworkMode back to the CLI network mode RunArgs expects.
    let network = match meta.network_mode {
        FcNetworkMode::Bridged => CliNetworkMode::Bridged,
        FcNetworkMode::Rootless => CliNetworkMode::Rootless,
        FcNetworkMode::Routed => CliNetworkMode::Routed,
    };

    let publish: Vec<String> = port_mappings.iter().map(ToString::to_string).collect();
    let map: Vec<String> = meta
        .volumes
        .iter()
        .map(|v| {
            if v.read_only {
                format!("{}:{}:ro", v.host_path.display(), v.guest_path)
            } else {
                format!("{}:{}", v.host_path.display(), v.guest_path)
            }
        })
        .collect();
    // NFS shares re-enter through the normal fresh-boot flow (export + plan +
    // guest mount) — a cold-boot clone of an NFS VM keeps its shares.
    let nfs: Vec<String> = meta
        .nfs_shares
        .iter()
        .map(|s| {
            if s.read_only {
                format!("{}:{}:ro", s.host_path, s.mount_path)
            } else {
                format!("{}:{}", s.host_path, s.mount_path)
            }
        })
        .collect();

    RunArgs {
        // The source's --dns, which names the guest's resolver on any host.
        // Without one the cold boot gives the guest this host's resolvers, as
        // a restore does (`RestoreIdentity::dns`).
        dns: meta.source_dns_override().map(str::to_string),
        name,
        cpu,
        mem: Some(mem),
        rootfs_size: "10G".to_string(),
        map,
        disk: vec![],
        disk_dir: vec![],
        // The recorded pmem store entries, which are never rewritten, so a cold boot
        // attaches them again as they are and keeps the images they were copied from.
        pmem: meta.pmem_devices.iter().map(|d| d.spec()).collect(),
        gpu: vec![],
        nfs,
        // fc-agent derives the rootless username from env USER; without it a --user
        // clone would set up "fcvm-user" and diverge from the captured passwd entry.
        env: match (&meta.user, &meta.username) {
            (Some(_), Some(username)) => vec![format!("USER={username}")],
            _ => vec![],
        }
        .into_iter()
        .chain(host_ipv6.map(|address| format!("HOST_IPV6={address}")))
        .collect(),
        cmd: None,
        publish,
        // `snapshot run` sets its own (`--publish-limit-per-source`).
        publish_limit_per_source: None,
        balloon: balloon.map(|device| device.target_mib),
        free_page_reporting: balloon.is_some_and(|device| device.free_page_reporting),
        // The block size the source's guest reported at, where the snapshot recorded one.
        free_page_reporting_kib: balloon
            .filter(|device| device.free_page_reporting)
            .and(meta.page_reporting_order)
            .filter(|order| *order <= crate::storage::snapshot::DEFAULT_PAGE_REPORTING_ORDER)
            .map(|order| 4 << order),
        // The source's count, or fewer when this boot has fewer vCPUs. A source that records
        // none had one queue, and the clone does not take the default instead.
        drive_queues: Some(meta.drive_queues.unwrap_or(1).min(u16::from(cpu)).max(1)),
        network,
        rootless_stack: crate::cli::RootlessStack::Pasta,
        proxy: Vec::new(),
        proxy_tls: None,
        // Cold-boot the clone/reboot under the SAME backend that created the snapshot —
        // a CH disk-only/reboot clone must not be launched under Firecracker (and would
        // fail outright on a CH-only host). meta.hypervisor is recorded at snapshot create.
        hypervisor: meta.hypervisor.into(),
        health_check: meta.health_check_url.clone(),
        // A cold boot of a captured disk takes no startup snapshot of its own.
        startup_snapshot: false,
        on_restore: restore_hook,
        guest_thp,
        health_check_timeout: meta.health_check_timeout,
        privileged: false,
        // A disk-only clone boots without a ready session.
        ready_exec: false,
        interactive: meta.interactive,
        tty: meta.tty,
        strace_agent: false,
        setup: false,
        kernel: None,
        // Same kernel profile as the source: a btrfs/nested-profile disk needs a
        // kernel that can boot it. prepare_vm resolves the full profile (kernel,
        // custom Firecracker, boot args) from this.
        kernel_profile: meta.kernel_profile.clone(),
        vsock_dir: None,
        no_snapshot: true,
        user: meta.user.clone(),
        forward_localhost: meta.forward_localhost.clone(),
        // `snapshot run` sets the clone's own (`clone_host_loopback_ports`).
        host_loopback_ports: meta.host_loopback_ports.clone(),
        // `snapshot run` sets the clone's own.
        allow_host_metadata: false,
        hugepages: meta.hugepages,
        portable_volumes: meta.volumes.iter().any(|v| v.portable),
        // A clone takes its image from the recorded disks.
        pull: crate::cli::PullSide::Guest,
        // Recorded delivery mode so the MMDS plan tells fc-agent how to re-attach
        // the image device on a provisioned boot (overlay re-mounts its store).
        image_mode: meta.image_mode.as_deref().and_then(|m| match m {
            "overlay" => Some(crate::cli::ImageMode::Overlay),
            "btrfs" => Some(crate::cli::ImageMode::Btrfs),
            "archive" => Some(crate::cli::ImageMode::Archive),
            _ => None,
        }),
        rootfs_type: None,
        non_blocking_output,
        label: vec![],
        ipv6_prefix: restore_ipv6_prefix(meta.network_mode, ipv6_prefix),
        ipv6_address,
        image: meta.image.clone(),
        command_args: vec![],
        rootfs_override,
        image_disk_override: meta.image_disk_path.clone(),
        pmem_devices: meta.pmem_devices.clone(),
        resolved_extra_disks: None,
        // The VM's cgroup, and its swap setting, were entered from the snapshot run's own
        // --no-swap before this runs (`crate::cgroup`).
        no_swap: false,
        confine: false,
    }
}

/// The clone's vsock socket: in its runtime directory, or at `--vsock-dir`.
async fn clone_vsock_base(vsock_dir: Option<&str>, data_dir: &Path) -> Result<PathBuf> {
    let Some(dir) = vsock_dir else {
        return Ok(data_dir.join("vsock.sock"));
    };
    let current_dir =
        std::env::current_dir().context("resolving current directory for --vsock-dir")?;
    let socket_path =
        super::podman::resolve_custom_vsock_socket_path(std::path::Path::new(dir), &current_dir);
    let parent = socket_path
        .parent()
        .expect("a custom vsock socket path always has a parent");
    crate::paths::ensure_dir_async(parent)
        .await
        .with_context(|| format!("creating vsock dir: {:?}", parent))?;
    // A caller-owned directory can hold a stale socket from a previous
    // VM: teardown SIGKILLs the VMM, which never unlinks its socket, so
    // reusing one --vsock-dir across runs leaves the old file behind.
    // Firecracker's restore bind, unlike every host-side listener, does
    // not unlink first, and the failed hit would fall back to a cold
    // boot, silently throwing the cache away. Same semantics as the
    // cold-boot set_vsock.
    let _ = tokio::fs::remove_file(&socket_path).await;
    Ok(socket_path)
}

/// Hex characters of the VM id in a generated clone name: 48 random bits, so 100 clones
/// of one snapshot started together share a name with odds of about 2 in 10^11.
const CLONE_NAME_SUFFIX_LEN: usize = 12;

/// The name of a clone run without `--name`: the snapshot's name and part of the clone's
/// VM id. Names are unique among live VMs and many clones of one snapshot may run at once,
/// so the random part must be long; and it must be a valid VM name for every valid
/// snapshot name, so the snapshot's part is cut to fit 63 characters and a character a VM
/// name refuses ('.') becomes '-'.
fn default_clone_name(snapshot_name: &str, vm_id: &str) -> String {
    let random = vm_id.strip_prefix("vm-").unwrap_or(vm_id);
    let random = truncate_id(random, CLONE_NAME_SUFFIX_LEN);
    let keep = 63 - 1 - random.len();
    let base: String = snapshot_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_start_matches('-')
        .chars()
        .take(keep)
        .collect();
    if base.is_empty() {
        format!("clone-{random}")
    } else {
        format!("{base}-{random}")
    }
}

/// Cold-boot a clone from a disk-only snapshot.
///
/// A disk-only tag has no memory image, so there is nothing to resume — the
/// clone is a fresh VM whose rootfs is a reflink of the captured disk. The
/// captured disk carries the fc-agent provisioned marker, so the guest preserves
/// the captured storage + container and only regenerates its identity. This
/// reuses the exact `podman run` boot/loop/cleanup path via a synthesized
/// `RunArgs` with `rootfs_override` set to the captured disk.
///
/// `dir_lock` is the shared per-snapshot lock held by the caller; it is dropped
/// once `prepare_vm` has reflinked the disk out of the snapshot directory, so a
/// concurrent re-create of the tag can't swap the disk mid-reflink.
/// Refuse what a restore of a raw guest's snapshot cannot do. A published port needs a route
/// out of the namespace, which a raw VM does not have. The rest reach the guest through
/// fc-agent (a command, volumes, a restore hook, the huge page mode, a vsock directory),
/// need a memory server or a passthrough device, or pick a routed address.
fn ensure_raw_restore_supported(
    args: &SnapshotRunArgs,
    meta: &crate::storage::SnapshotMetadata,
) -> Result<()> {
    anyhow::ensure!(
        meta.hypervisor == crate::hypervisor::Backend::CloudHypervisor,
        "a raw VM's snapshot made on {} cannot be restored; raw VMs run on Cloud Hypervisor",
        meta.hypervisor
    );
    anyhow::ensure!(
        meta.network_mode == FcNetworkMode::Rootless,
        "a raw VM's snapshot restores with rootless networking only"
    );
    anyhow::ensure!(
        args.publish.is_empty(),
        "--publish is not supported when restoring a raw VM: its namespace has no route out, \
         and Remote Desktop is reached through the clone's rdp.sock"
    );
    for (given, flag) in [
        (!args.proxy.is_empty(), "--proxy"),
        (args.pid.is_some(), "--pid (a memory server)"),
        (args.exec.is_some(), "--exec"),
        (!args.map.is_empty(), "--map"),
        (!args.gpu.is_empty(), "--gpu"),
        (args.on_restore.is_some(), "--on-restore"),
        (args.guest_thp.is_some(), "--guest-thp"),
        (args.hold_wall_clock, "--hold-wall-clock"),
        (args.vsock_dir.is_some(), "--vsock-dir"),
        (args.ipv6_address.is_some(), "--ipv6-address"),
        (args.prepare.is_some(), "a prepare"),
    ] {
        anyhow::ensure!(
            !given,
            "{flag} is not supported when restoring a raw VM: it runs no fc-agent"
        );
    }
    Ok(())
}

/// `snapshot run` of a raw guest's snapshot (`fcvm vm run`, no fc-agent).
///
/// The Cloud Hypervisor restore without what fc-agent does in a Linux clone: no status,
/// boot-plan or output listener, no restore epoch, no wait for the guest's acknowledgement,
/// no console watchdog, no pasta and no published port. The namespace helper starts in the
/// clone's namespace before the guest resumes (`RestoreParams::raw_ns_helper`): the guest
/// agent reads from its clock line that it was restored and the host's time, and
/// acknowledges. The clone is healthy once it has acknowledged its own generation with the
/// host's time and Remote Desktop answers through its rdp.sock, which is when the bridge can
/// connect.
async fn cmd_snapshot_run_raw(
    snapshot_name: String,
    snapshot_config: crate::storage::SnapshotConfig,
    args: SnapshotRunArgs,
    port_mappings: Vec<crate::network::PortMapping>,
    snapshot_shared_lock: std::fs::File,
    lifecycle_gate: super::common::LifecycleReadyGate,
) -> Result<()> {
    let meta = &snapshot_config.metadata;
    ensure_raw_restore_supported(&args, meta)?;
    // Before any host state changes. Refused when asked for, or when the host requires it: this path does not confine.
    let decision = crate::confine::resolve(&crate::confine::Request {
        flag: args.confine,
        backend: crate::hypervisor::Backend::Firecracker,
        network: crate::confine::Network::Rootless,
        firecracker_args: args.firecracker_args.as_deref(),
        unsupported: Some("clones of raw VM snapshots do not support confinement yet"),
        kernel_profile: None,
        passthrough_devices: args.gpu.len(),
    })?;
    anyhow::ensure!(
        port_mappings.is_empty(),
        "the raw VM's snapshot records published ports ({port_mappings:?}); raw VMs publish none"
    );
    info!(
        snapshot = %snapshot_name,
        guest = ?meta.guest,
        vcpu = meta.vcpu,
        mem_mib = meta.memory_mib,
        "restoring a raw VM"
    );

    crate::reclaim::reclaim_abandoned_if_due().await;
    let vm_id = generate_vm_id();
    let reclaim_owner = crate::reclaim::Owner::begin_vm(&vm_id)?;
    let vm_dirs = paths::VmDirs::for_start(&vm_id)?;
    reclaim_owner.record(crate::reclaim::Resource::RuntimeDir {
        path: vm_dirs.runtime.clone(),
    })?;
    reclaim_owner.record(crate::reclaim::Resource::RuntimeDir {
        path: vm_dirs.disk.clone(),
    })?;
    let vm_name = args
        .name
        .clone()
        .unwrap_or_else(|| default_clone_name(&snapshot_name, &vm_id));
    validate_vm_name(&vm_name).context("invalid VM name")?;
    paths::check_socket_path_budget(&vm_id)?;

    let state_manager = StateManager::new(paths::state_dir());
    state_manager.init().await?;
    let mut vm_state = VmState::new(
        vm_id.clone(),
        meta.image.clone(),
        meta.vcpu,
        meta.memory_mib,
    );
    vm_state.name = Some(vm_name.clone());
    vm_state.config.snapshot_name = Some(snapshot_name.clone());
    vm_state.config.process_type = Some(crate::state::ProcessType::Clone);
    vm_state.config.labels = super::podman::parse_labels(&args.label);
    vm_state.config.guest = meta.guest;
    vm_state.config.health_port = Some(
        meta.health_port
            .unwrap_or(crate::cli::VmRunArgs::DEFAULT_HEALTH_PORT),
    );
    vm_state.config.hypervisor = meta.hypervisor;
    vm_state.config.network_mode = FcNetworkMode::Rootless;
    vm_state.config.balloon_mib = meta.balloon_mib;
    vm_state.config.published_guest_ports = Some(Vec::new());
    vm_state.config.vsock_socket_path = None;
    vm_state.config.firmware = meta.firmware.clone();
    let ch_bin = super::common::find_cloud_hypervisor()?;

    let paths::VmDirs {
        runtime: data_dir,
        disk: disk_dir,
    } = vm_dirs;
    vm_state.config.vm_runtime_dir = Some(data_dir.clone());
    vm_state.config.vm_disk_dir = Some(disk_dir.clone());
    vm_state.config.rdp_socket = Some(super::vm::rdp_socket_path(&data_dir));
    if let Err(e) = async {
        state_manager
            .claim_name(&mut vm_state)
            .await
            .context("claiming the VM name")?;
        paths::create_vm_runtime_dir(&vm_id)
            .await
            .context("creating VM data directory")
            .map(|_| ())
    }
    .await
    {
        super::podman::cleanup_failed_prepare(&state_manager, &vm_id, &data_dir, &disk_dir).await;
        return Err(e);
    }

    let mut network =
        PastaNetwork::isolated(vm_id.clone(), format!("tap-{}", truncate_id(&vm_id, 8)));
    let mut network_config = match network.setup().await.context("setting up network") {
        Ok(config) => config,
        Err(e) => {
            if let Err(error) = network.cleanup().await {
                warn!(%error, "failed to clean up the network after a setup error");
            }
            super::podman::cleanup_failed_prepare(&state_manager, &vm_id, &data_dir, &disk_dir)
                .await;
            return Err(e);
        }
    };
    // The restored NIC keeps the snapshot's MAC (the restore rewrites only its TAP), and a
    // relaunch after a guest reset keeps it too, so the guest sees the same adapter.
    network_config.guest_mac = meta.network_config.guest_mac.clone();
    let boot = super::vm::RawBoot {
        ch_bin,
        vm_name: vm_name.clone(),
        firmware: meta.firmware.clone(),
        vcpus: meta.vcpu,
        mem_mib: meta.memory_mib,
        disk: disk_dir.join("disks/rootfs.raw"),
        tap_device: network_config.tap_device.clone(),
        guest_mac: network_config.guest_mac.clone(),
        balloon_mib: args.balloon.or(meta.balloon_mib),
    };

    let cached_disk = cached_disk_of(
        args.take_cached_disk,
        &snapshot_shared_lock,
        &paths::snapshot_dir().join(&snapshot_name),
    );
    let restore_config = SnapshotRestoreConfig {
        vmstate_path: snapshot_config.vmstate_path.clone(),
        // Unused by the Cloud Hypervisor restore, which reads its own `ch/` directory.
        memory_backend: MemoryBackend::File {
            memory_path: snapshot_config.memory_path.clone(),
            write_set: None,
            free_ranges: None,
        },
        source_disk_path: snapshot_config.disk_path.clone(),
        disk_extents: snapshot_config.disk_extents,
        ready_disk_of: None,
        original_vm_id: snapshot_config
            .original_vsock_vm_id
            .clone()
            .unwrap_or_else(|| snapshot_config.vm_id.clone()),
        source_vsock_socket_path: snapshot_config.source_vsock_socket_path.clone(),
        vsock_target_dir: Some(data_dir.clone()),
        snapshot_vm_id: snapshot_config
            .original_vsock_vm_id
            .is_some()
            .then(|| snapshot_config.vm_id.clone()),
        hugepages: false,
        host_thp: false,
        memory_mib: meta.memory_mib,
        extra_disks: meta.extra_disks.clone(),
        snapshot_dir: Some(paths::snapshot_dir().join(&snapshot_name)),
        cloud_hypervisor_version: meta.cloud_hypervisor_version.clone(),
        cached_disk,
        overlay: None,
    };
    // The clone's first boot is generation 0 of its own id, served from before it resumes.
    if let Err(e) = super::vm::write_generation(&data_dir, &vm_id, 0) {
        if let Err(error) = network.cleanup().await {
            warn!(%error, "failed to clean up the network after a setup error");
        }
        super::podman::cleanup_failed_prepare(&state_manager, &vm_id, &data_dir, &disk_dir).await;
        return Err(e);
    }
    let mut ns_helper = None;
    let restore_started = std::time::Instant::now();
    let restored = super::common::restore_from_snapshot_ch(
        RestoreParams {
            decision,
            vm_id: &vm_id,
            vm_name: &vm_name,
            data_dir: &data_dir,
            disk_dir: &disk_dir,
            socket_path: &data_dir.join("firecracker.sock"),
            runtime_config: &RuntimeConfig::default(),
            restore_config: &restore_config,
            network_config: &network_config,
            restore_epoch: "",
            clone_ipv6: None,
            track_dirty_pages: false,
            firecracker_choice: FirecrackerChoice::NotRecorded,
            balloon_target_mib: args.balloon,
            gpus: &[],
            hold_wall_clock: false,
            identity: &super::common::RestoreIdentity::default(),
            late_dns: None,
            raw_ns_helper: Some(&mut ns_helper),
            record_disk_reads: args.record_disk_reads.as_deref(),
        },
        &mut network,
        &state_manager,
        &mut vm_state,
    )
    .await;
    // Everything the restore reads from the snapshot directory is open or copied.
    drop(snapshot_shared_lock);
    let (vm_manager, holder_child) = match restored {
        Ok(restored) => restored,
        Err(e) => {
            // The restore killed what it started; the helper is the caller's.
            warn!(vm_id = %vm_id, error = %format!("{e:#}"), "raw VM restore failed, cleaning up");
            super::vm::stop_ns_helper(&mut ns_helper).await;
            if let Err(error) = network.cleanup().await {
                warn!(%error, "failed to clean up the network after a restore error");
            }
            super::podman::cleanup_failed_prepare(&state_manager, &vm_id, &data_dir, &disk_dir)
                .await;
            return Err(e);
        }
    };
    info!(
        vm_id = %vm_id,
        name = %vm_name,
        restore_ms = restore_started.elapsed().as_millis() as u64,
        "raw VM restored and resumed; healthy once its clock is acknowledged and RDP answers"
    );

    super::vm::run_until_exit(
        super::vm::RawVm {
            vm_id,
            data_dir,
            disk_dir,
            vm_manager: Box::new(vm_manager),
            holder_child,
            network: Box::new(network),
            ns_helper,
            boot,
            boot_number: 0,
            state_manager,
            vm_state,
            reclaim_owner,
        },
        &lifecycle_gate,
    )
    .await
}

async fn cmd_snapshot_run_disk_only(
    snapshot_name: String,
    snapshot_config: crate::storage::SnapshotConfig,
    args: SnapshotRunArgs,
    port_mappings: Vec<crate::network::PortMapping>,
    dir_lock: std::fs::File,
    lifecycle_gate: super::common::LifecycleReadyGate,
) -> Result<()> {
    let cancel = lifecycle_gate.cancellation_token();
    let meta = &snapshot_config.metadata;

    ensure_disk_only_run_supports(&args)?;

    // Extra disks aren't reflinked/attached on the cold-boot path yet. Fail loud
    // rather than silently booting a clone missing its data disks.
    if !meta.extra_disks.is_empty() {
        bail!(
            "disk-only clone of '{}' has {} extra disk(s); extra disks are not yet \
             supported for cold-boot clones",
            snapshot_name,
            meta.extra_disks.len()
        );
    }

    let disk_path = snapshot_config.disk_path.clone();
    if !disk_path.exists() {
        bail!(
            "disk-only snapshot '{}' is missing its disk at {}",
            snapshot_name,
            disk_path.display()
        );
    }

    let vm_name = args
        .name
        .clone()
        .unwrap_or_else(|| default_clone_name(&snapshot_name, &generate_vm_id()));
    validate_vm_name(&vm_name).context("invalid VM name")?;

    let run_args = run_args_from_snapshot_metadata(
        meta,
        &port_mappings,
        vm_name,
        args.cpu.unwrap_or(meta.vcpu),
        args.mem.unwrap_or(meta.memory_mib),
        meta.balloon_device(),
        args.non_blocking_output,
        Some(disk_path),
        args.ipv6_prefix.as_ref(),
        args.ipv6_address,
        // The caller's hook, the recorded one only for a command line that inherits.
        per_restore_setting(
            args.on_restore.as_deref(),
            args.inherit_recorded_hook,
            meta.restore_hook.as_deref(),
        ),
        per_restore_setting(
            args.guest_thp.as_deref(),
            args.inherit_recorded_hook,
            meta.guest_thp.as_deref(),
        ),
        args.host_ipv6,
    );
    let run_args = RunArgs {
        // The request's --confine, which the snapshot's metadata does not carry: the
        // disk-only restore boots through `podman run`, which resolves confinement from
        // these arguments.
        confine: args.confine,
        publish_limit_per_source: args.publish_limit_per_source,
        // The request's stack: a snapshot's metadata does not name one, and either
        // restores it.
        rootless_stack: args.rootless_stack,
        host_loopback_ports: args.host_loopback_ports.clone(),
        allow_host_metadata: args.allow_host_metadata,
        proxy: args.proxy.clone(),
        proxy_tls: args.proxy_tls.clone(),
        ..run_args
    };

    info!(
        snapshot = %snapshot_name,
        image = %meta.image,
        network = ?run_args.network,
        "cold-booting disk-only clone"
    );

    // Box::pin breaks the static async cycle: prepare_vm can call back into
    // cmd_snapshot_run (snapshot-cache restore), which dispatches here.
    let Some(mut ctx) = Box::pin(super::podman::prepare_vm(run_args)).await? else {
        return Ok(());
    };
    // The disk has been reflinked into the clone's own data dir; the snapshot
    // directory is no longer needed, so release the shared lock.
    drop(dir_lock);

    if cancel.is_cancelled() {
        info!("shutdown requested during clone setup, cleaning up");
        super::podman::cleanup_vm_context(ctx).await;
        bail!("interrupted by signal during clone setup");
    }

    // This path bypasses cmd_podman_run, so publish the same readiness barrier here
    // after prepare_vm has installed the VMM, holder, network helpers, and listeners.
    // cmd_snapshot_run installed the signal streams synchronously before dispatching.
    match lifecycle_gate
        .publish(&ctx.state_manager, &mut ctx.vm_state)
        .await
    {
        Ok(super::common::LifecycleReadyOutcome::Published) => {}
        Ok(super::common::LifecycleReadyOutcome::Cancelled) => {
            super::podman::cleanup_vm_context(ctx).await;
            bail!("interrupted by signal during clone setup");
        }
        Err(error) => {
            super::podman::cleanup_vm_context(ctx).await;
            return Err(error);
        }
    }

    let result = super::podman::run_vm_loop(&mut ctx, cancel).await;
    super::podman::cleanup_vm_context(ctx).await;

    // None here is a cancelled run; the loop already failed a VM that exited unreported.
    match result? {
        Some(code) => super::podman::container_exit_status(Some(code)),
        None => Ok(()),
    }
}

/// List running snapshot servers
async fn cmd_snapshot_ls() -> Result<()> {
    let state_manager = StateManager::new(paths::state_dir());
    let all_vms = state_manager.list_vms().await?;

    // Filter to serve processes only
    let serves: Vec<_> = all_vms
        .iter()
        .filter(|vm| vm.config.process_type == Some(crate::state::ProcessType::Serve))
        .collect();

    if serves.is_empty() {
        println!("No snapshot servers running");
        return Ok(());
    }

    // Print header
    println!(
        "{:<12} {:<10} {:<12} {:<20} {:<8}",
        "SERVE_ID", "PID", "HEALTH", "SNAPSHOT", "CLONES"
    );

    // Print each serve with clone count
    for serve in serves {
        let serve_pid = serve.pid.unwrap_or(0);

        // Count clones connected to this serve
        let clone_count = all_vms
            .iter()
            .filter(|vm| vm.config.serve_pid == Some(serve_pid))
            .count();

        println!(
            "{:<12} {:<10} {:<12} {:<20} {:<8}",
            truncate_id(&serve.vm_id, 8),
            serve_pid,
            format!("{:?}", serve.health_status),
            serve.config.snapshot_name.as_deref().unwrap_or("-"),
            clone_count,
        );
    }

    Ok(())
}

/// The huge page mode a restore document carries: the clone's, or `default` (the
/// guest kernel's own) when it has none.
pub(crate) fn restore_thp_mode(guest_thp: &Option<String>) -> String {
    guest_thp.clone().unwrap_or_else(|| "default".to_string())
}

/// Refuse a huge page mode for a snapshot whose fc-agent would ignore it. Without a mode
/// the restore keeps the mode the snapshot has, which for such an fc-agent is the
/// kernel's own, so that restore is still correct.
pub(crate) fn restorable_thp_mode(
    guest_thp: &Option<String>,
    applied_by_guest: bool,
    snapshot: &str,
) -> Result<()> {
    if let (Some(mode), false) = (guest_thp, applied_by_guest) {
        anyhow::bail!(
            "snapshot {snapshot} was made with an fc-agent that does not apply \
             --guest-thp, so its clone would run in the mode it was snapshotted in, not \
             {mode}; recreate the snapshot with this fcvm to set the mode at restore"
        );
    }
    Ok(())
}

/// Refuse `--hold-wall-clock` for a snapshot whose fc-agent would ignore it and step the clock.
fn holdable_clock(hold: bool, held_by_guest: bool, snapshot: &str) -> Result<()> {
    anyhow::ensure!(
        !hold || held_by_guest,
        "snapshot {snapshot} was made with an fc-agent that does not know --hold-wall-clock, so \
         its clone's clock would be set to the host's; recreate the snapshot with this fcvm"
    );
    Ok(())
}

/// A per-restore setting (the restore hook, the huge page mode): the caller's own, else
/// the snapshot's recorded one when the caller inherits (a command-line `snapshot run`),
/// else none. `podman run` restoring its startup snapshot does not inherit: neither is
/// in the snapshot cache key, so the snapshot may carry another run's.
pub(crate) fn per_restore_setting(
    given: Option<&str>,
    inherit_recorded: bool,
    recorded: Option<&str>,
) -> Option<String> {
    match (given, inherit_recorded) {
        (Some(hook), _) => Some(hook.to_string()),
        (None, true) => recorded.map(str::to_string),
        (None, false) => None,
    }
}

/// The restore hook of a clone: this invocation's when it gave one, else the snapshot's for a
/// command-line `snapshot run`, else none. `serve`'s recording clone is run from the command
/// line but stands in for its sandboxes, which run no recorded hook: it may be another run's.
fn clone_restore_hook(
    args: &SnapshotRunArgs,
    meta: &crate::storage::SnapshotMetadata,
) -> Option<String> {
    per_restore_setting(
        args.on_restore.as_deref(),
        args.inherit_recorded_hook && !args.record_write_set,
        meta.restore_hook.as_deref(),
    )
}

/// The `--host-loopback-ports` of a clone: the caller's own, else the snapshot's for a
/// command-line `snapshot run` ([`per_restore_setting`]'s rule). A clone never gets more than
/// its snapshot recorded unless its caller lists it. A list the clone's network cannot keep,
/// or one that leaves out a port the guest forwards, is refused.
fn clone_host_loopback_ports(
    args: &SnapshotRunArgs,
    meta: &crate::storage::SnapshotMetadata,
) -> Result<Option<crate::network::HostLoopbackPorts>> {
    let limit = match &args.host_loopback_ports {
        Some(given) => Some(given.clone()),
        None if args.inherit_recorded_hook => meta.host_loopback_ports.clone(),
        None => None,
    };
    anyhow::ensure!(
        args.host_loopback_ports.is_none() || meta.guest.runs_fc_agent(),
        "--host-loopback-ports does not apply to a raw guest, whose namespace has no way out"
    );
    crate::network::host_access::require_enforceable(
        limit.as_ref(),
        meta.network_mode,
        args.rootless_stack,
    )
    .with_context(|| match &meta.host_loopback_ports {
        Some(recorded) => format!("the snapshot records --host-loopback-ports \"{recorded}\""),
        None => "restoring the snapshot".to_string(),
    })?;
    // The guest set up its relays when its source booted, so a clone has them all.
    crate::network::host_access::check_forwarded(
        limit.as_ref(),
        &meta.forward_localhost,
        "restore a snapshot of a VM run without",
    )?;
    Ok(limit)
}

/// The clone keeps the resolver its snapshot baked into the guest.
///
/// fc-agent wrote resolv.conf at the source's boot, so the restored guest
/// resolves through the snapshot's `dns_server` and `dns_search` whatever the
/// clone's network backend reports. Rootless reports none (`PastaNetwork::setup`),
/// and the clone's recorded network config is what a snapshot of the clone
/// carries on: without this, that snapshot recorded no resolver, its clones'
/// pasta kept its DNS special case, and a guest whose resolv.conf names the
/// gateway reached the host's resolver instead of the service the golden was
/// recorded against (#1540).
pub(crate) fn keep_baked_resolver(
    network: &mut crate::network::NetworkConfig,
    saved: &crate::network::NetworkConfig,
) {
    if network.dns_server.is_none() {
        network.dns_server = saved.dns_server.clone();
    }
    if network.dns_search.is_none() {
        network.dns_search = saved.dns_search.clone();
    }
}

/// Record `parent` as the snapshot the VM's next diff is written over, or none. Returns None when
/// the VM's state file no longer exists.
pub(crate) async fn record_diff_parent(
    state_manager: &StateManager,
    vm_id: &str,
    parent: Option<(String, uuid::Uuid)>,
) -> Result<Option<()>> {
    let (name, generation) = parent.unzip();
    state_manager
        .update_state(vm_id, move |state| {
            state.config.snapshot_name = name;
            state.config.snapshot_generation = generation;
        })
        .await
        .map(|opt| opt.map(|_| ()))
}

/// Whether this clone may be snapshotted when it is first healthy. A clone that only records
/// a write set or a working set waits for that moment too, and takes none.
fn snapshots_at_first_healthy(args: &SnapshotRunArgs) -> bool {
    args.startup_snapshot_base_key.is_some() || args.prepare.is_some()
}

/// Whether a clone may take its namespace from the pool (`crate::netpool`): its VMM must
/// take the slot's TAP queue (`vmm_takes_a_tap_queue`), and it must not be confined. A
/// confined VMM on a pooled slot would use that inherited queue too, which needs no attach
/// and so no CAP_NET_ADMIN, but no test runs a confined clone on a pool yet, so a confined
/// clone builds its own namespace until one does. `snapshot create`'s write-set probe
/// (`write_set_probe`) never pools: the pool is for clones.
fn clone_may_pool(vmm_takes_a_tap_queue: bool, confined: bool, write_set_probe: bool) -> bool {
    vmm_takes_a_tap_queue && !confined && !write_set_probe
}

/// Removes a stopped memory server's socket. The server's own `Drop` unlinks it when the
/// server task ends, so on a normal stop the file is already gone and that is not an error.
fn remove_serve_socket(socket_path: &Path) -> std::io::Result<()> {
    crate::state::manager::remove_if_exists(socket_path)
}

#[cfg(test)]
mod tests {
    /// RED BEFORE THE FIX: a VM whose create had used up its parent's memory ran on when the
    /// parent's directory was gone by the time it was looked at.
    #[test]
    fn a_vm_runs_on_only_after_a_move_that_left_everything_as_it_was() {
        let failed = || Err(anyhow::anyhow!("no space"));
        assert!(runs_on(&failed(), true, false));
        assert!(!runs_on(&failed(), true, true), "--consume-parent");
        assert!(
            !runs_on(&failed(), false, false),
            "--stop, or the VM has moved"
        );
        assert!(!runs_on(&Ok(()), true, false));
        let given_back = crate::commands::interrupt::StillRuns {
            signal: "SIGINT",
            vm_id: "vm-a".into(),
        };
        assert!(
            !runs_on(&Err(given_back.into()), true, false),
            "it runs already"
        );
    }

    #[test]
    fn a_serve_socket_the_server_already_removed_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("uffd-gone.sock");
        remove_serve_socket(&gone).expect("a socket the server removed first is the normal stop");
        let present = dir.path().join("uffd-present.sock");
        std::fs::write(&present, b"").unwrap();
        remove_serve_socket(&present).unwrap();
        assert!(!present.exists());

        // The serve's cleanup removes its socket through this function, not a bare unlink.
        let source = include_str!("snapshot.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        let serve = &code[code.find("async fn cmd_snapshot_serve(").unwrap()..];
        let serve = &serve[..serve.find("\n}\n").unwrap()];
        assert!(serve.contains("remove_serve_socket(&socket_path)"));
        assert!(!serve.contains("remove_file("));
    }

    #[test]
    fn a_confined_clone_builds_its_own_namespace() {
        assert!(super::clone_may_pool(true, false, false));
        assert!(!super::clone_may_pool(true, true, false));
        assert!(!super::clone_may_pool(false, false, false));
    }

    /// `snapshot create`'s write-set probe never takes a pooled namespace: the pool is for
    /// clones, and a create must leave it as it found it (`tests/test_netpool.rs`).
    #[test]
    fn the_write_set_probe_takes_no_pooled_namespace() {
        assert!(!super::clone_may_pool(true, false, true));
    }

    /// Only the File backend carries a write set: its sidecar is named in the branch that
    /// chooses the File backend, after the implicit UFFD server that hugepage and NV2
    /// snapshots restore through (direct_restore_memory, pinned by the tests of that
    /// function), and the restore passes it to Firecracker in the File arm alone. The one
    /// other lookup is `snapshot create`'s probe, in the implicit server's branch, which
    /// takes the recording's claim and gives Firecracker no set.
    #[test]
    fn only_a_file_backend_restore_takes_the_write_set() {
        let source = include_str!("snapshot.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        let inner = &code[code.find("async fn cmd_snapshot_run_inner(").unwrap()..];
        let named = inner
            .find("write_set_target = write_set_for_restore(")
            .unwrap();
        let implicit = inner
            .find("UffdBacking::Minor { .. } => MemoryBackend::UffdMinor")
            .unwrap();
        let file = inner
            .find("MemoryBackend::File {\n                memory_path: snapshot_config.memory_path.clone(),\n                write_set,\n")
            .unwrap();
        assert!(
            implicit < named && named < file,
            "the write set is taken outside the File branch"
        );
        assert_eq!(inner.matches("write_set_for_restore(").count(), 2);
        let probe = inner
            .find("write_set_claim = write_set_for_restore(")
            .expect("the probe's claim");
        let gate = inner
            .find("let probe = reason == ImplicitUffdReason::WriteSetProbe;")
            .expect("the probe's gate");
        let server = inner
            .find(".context(\"creating implicit UFFD server\")")
            .expect("the implicit server");
        assert!(
            gate < probe && probe < server && server < named,
            "the probe's write-set claim is outside the implicit server's branch"
        );
        let common = include_str!("common.rs");
        assert_eq!(common.matches("write_set_path: write_set.map(").count(), 1);
        let file_arm = common
            .find("MemoryBackend::File {\n                memory_path,\n                write_set,")
            .unwrap();
        assert!(
            common[file_arm..]
                .find("write_set_path: write_set.map(")
                .unwrap()
                < 1200
        );
    }

    /// Only a clone that reaches the recording claims it: an `--exec` clone returns before the
    /// recording, so a claim it took would restore it without a set and leave the generation's
    /// own set unrecorded for as long as only `--exec` clones run.
    #[test]
    fn an_exec_clone_does_not_claim_the_recording() {
        assert!(clone_records_write_set(false, false));
        assert!(
            !clone_records_write_set(true, false),
            "an --exec clone claims the recording"
        );
        assert!(!clone_records_write_set(false, true));
        let source = include_str!("snapshot.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        let inner = &code[code.find("async fn cmd_snapshot_run_inner(").unwrap()..];
        let records = inner
            .find("let records = clone_records_write_set(\n                args.exec.is_some(),")
            .expect("the claim is decided by clone_records_write_set with the clone's --exec");
        let claim = inner
            .find("Some(target) if records => target.plan_restore(),")
            .expect("the claim is taken only when the clone records");
        assert!(records < claim && claim - records < 800);
        assert_eq!(inner.matches("plan_restore()").count(), 1);
    }

    /// A restore on a Firecracker without `write-set` in its version, or whose version cannot
    /// be read, neither records a write set nor sends one, even when the generation has one;
    /// on one with it, the recorded set is sent.
    #[test]
    fn a_firecracker_without_the_write_set_neither_records_nor_sends_one() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory.bin");
        std::fs::write(&memory, [0u8; 4096]).unwrap();
        std::fs::write(dir.path().join("config.json"), "{}").unwrap();
        let sidecar = crate::storage::write_set::sidecar_path(
            dir.path(),
            &memory,
            &dir.path().join("config.json"),
        )
        .unwrap();
        std::fs::write(&sidecar, "0 4096\n").unwrap();
        let version =
            |text: &str| Some(super::super::common::parse_firecracker_version(text).unwrap());
        for without in [
            version("Firecracker v1.17.0+fcvm.drive-overrides.numa-window"),
            None,
        ] {
            assert!(write_set_for_restore(without, dir.path(), &memory).is_none());
        }
        let with = write_set_for_restore(
            version("Firecracker v1.17.0+fcvm.drive-overrides.numa-window.write-set"),
            dir.path(),
            &memory,
        )
        .unwrap();
        assert_eq!(with.recorded(), Some(sidecar.as_path()));
    }

    /// `--stop` pins one VM: the wrapper hands the create the VM id it pinned before the
    /// pidfd, and the create refuses any other right after it loads the selector's VM, before
    /// it can pause anything. Without the check, a VM that took the selector's name or PID
    /// between the two reads would be snapshotted and left paused while the wrapper stops the
    /// first one (Codex review of the potato stack).
    #[test]
    fn stop_snapshots_only_the_vm_it_pinned() {
        let source = include_str!("snapshot.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let body = |sig: &str| {
            let b = &code[code.find(sig).unwrap()..];
            b[..b.find("\n}\n").unwrap()].to_string()
        };
        let wrapper = body("async fn cmd_snapshot_create_and_stop(");
        let pinned = wrapper
            .find("args.expect_vm_id = Some(vm_state.vm_id.clone());")
            .expect("the wrapper hands the create the VM it pinned");
        assert!(pinned < wrapper.find("cmd_snapshot_create(args).await").unwrap());
        let create = body("async fn cmd_snapshot_create(");
        let checked = create
            .find("if let Some(pinned) = &args.expect_vm_id {")
            .expect("the create checks the pinned VM");
        assert!(
            checked < create.find("ensure_gpu_snapshot_mode(").unwrap(),
            "before anything is done to the VM"
        );
    }

    /// The guard sends SIGTERM when it is dropped armed, as it is when the create unwinds (a
    /// print to a closed stdout panics while `--stop`'s source is paused), and nothing when
    /// disarmed.
    #[tokio::test]
    async fn stop_on_drop_stops_the_vm_when_the_create_unwinds() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut watch = crate::utils::ProcessWatch::open(child.id())
            .unwrap()
            .unwrap();
        {
            let disarmed = super::StopOnDrop {
                watch: &watch,
                armed: false,
            };
            drop(disarmed);
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "a disarmed guard sends nothing"
        );
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = super::StopOnDrop {
                watch: &watch,
                armed: true,
            };
            panic!("stdout closed");
        }));
        assert!(unwound.is_err());
        tokio::time::timeout(std::time::Duration::from_secs(5), watch.exited())
            .await
            .expect("the process got SIGTERM");
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGTERM));
    }

    /// The VM's diff parent is cleared before the memory snapshot's save, and the create stops if
    /// that write fails: a create that failed after the save has consumed the dirty-page bitmap,
    /// and a diff over the old parent would miss the pages dirtied before it (CodeRabbit findings
    /// on PR 1403).
    ///
    /// RED BEFORE THE FIX: the parent stayed recorded through the save, and a failed create
    /// returned with it unchanged.
    ///
    /// The automatic snapshots of `podman run` (`create_podman_snapshot`) hold to it too, and
    /// record the new parent before they give the VM's lock back: a `snapshot create` that waits
    /// for the lock would otherwise read the old one.
    #[test]
    fn the_diff_parent_is_cleared_before_the_save_and_a_failed_clear_stops_the_create() {
        for (source, function) in [
            (include_str!("snapshot.rs"), "async fn cmd_snapshot_create("),
            (
                include_str!("podman/snapshot.rs"),
                "pub async fn create_podman_snapshot(",
            ),
        ] {
            let code = source.split("#[cfg(test)]").next().unwrap();
            let body = &code[code.find(function).unwrap()..];
            let body = &body[..body.find("\n}\n").unwrap()];
            let cleared = body
                .find("record_diff_parent(&state_manager, &vm_state.vm_id, None)")
                .unwrap_or_else(|| panic!("{function} does not clear the diff parent"));
            let saved = body
                .find("create_snapshot_core(")
                .expect("the memory snapshot");
            assert!(
                cleared < saved,
                "{function}: the diff parent is cleared after the save"
            );
            assert!(
                body[cleared..saved]
                    .contains(".context(\"clearing the VM's diff parent before the snapshot\")?"),
                "{function}: a failed clear does not stop the create"
            );
            let recorded = body.rfind("record_diff_parent(").expect("the clear above");
            assert!(
                saved < recorded,
                "{function} does not record the new parent"
            );
            let unlocked = body[saved..]
                .find("drop(_vm_lock)")
                .map_or(body.len(), |at| saved + at);
            assert!(
                recorded < unlocked,
                "{function}: the new parent is recorded after the VM's lock is given back"
            );
        }
    }

    #[tokio::test]
    async fn the_diff_parent_is_recorded_and_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StateManager::new(dir.path().to_path_buf());
        manager.init().await.unwrap();
        let mut state = crate::state::VmState::new(
            "vm-lineage".to_string(),
            "alpine:latest".to_string(),
            1,
            512,
        );
        state.config.snapshot_name = Some("old".to_string());
        manager.save_state(&state).await.unwrap();
        let generation = uuid::Uuid::new_v4();
        record_diff_parent(&manager, "vm-lineage", None)
            .await
            .unwrap();
        assert_eq!(
            manager
                .load_state("vm-lineage")
                .await
                .unwrap()
                .config
                .snapshot_name,
            None
        );
        record_diff_parent(
            &manager,
            "vm-lineage",
            Some(("new".to_string(), generation)),
        )
        .await
        .unwrap();
        let config = manager.load_state("vm-lineage").await.unwrap().config;
        assert_eq!(config.snapshot_name.as_deref(), Some("new"));
        assert_eq!(config.snapshot_generation, Some(generation));
        record_diff_parent(&manager, "vm-lineage", None)
            .await
            .unwrap();
        let config = manager.load_state("vm-lineage").await.unwrap().config;
        assert_eq!(
            (config.snapshot_name, config.snapshot_generation),
            (None, None)
        );
    }

    /// A disk-only clone (`snapshot run --snapshot <disk-only> --on-restore <cmd>`)
    /// runs the caller's hook, resolved the same way as a memory restore, instead of
    /// copying the snapshot's recorded hook over an accepted flag (a Codex finding on
    /// PR 1112). The builder takes the resolved hook; the disk-only path resolves it
    /// with `per_restore_setting`, pinned at the source because that path boots a VM.
    ///
    /// RED BEFORE THE FIX: the builder copied `meta.restore_hook` and the disk-only
    /// path never called `per_restore_setting`.
    #[test]
    fn a_disk_only_clone_runs_the_callers_hook() {
        let source = include_str!("snapshot.rs");
        let start = source
            .find("async fn cmd_snapshot_run_disk_only(")
            .expect("the disk-only path exists");
        let body = &source[start..];
        let end = body.find("\n}\n").expect("the disk-only path ends");
        let body = &body[..end];
        assert!(
            body.contains("per_restore_setting(") && body.contains("args.on_restore"),
            "the disk-only path does not resolve the caller's --on-restore"
        );
    }

    /// A run that gave no hook must not run the one its startup snapshot recorded
    /// (another run's: the hook is not in the cache key), while a command-line
    /// `snapshot run` without the flag inherits it.
    ///
    /// RED BEFORE THE FIX: the cache-hit path fell back to the recorded hook.
    #[test]
    fn a_cache_hit_without_a_hook_runs_none_and_the_command_line_inherits() {
        assert_eq!(per_restore_setting(None, false, Some("recorded")), None);
        assert_eq!(
            per_restore_setting(None, true, Some("recorded")).as_deref(),
            Some("recorded")
        );
        assert_eq!(
            per_restore_setting(Some("mine"), false, Some("recorded")).as_deref(),
            Some("mine")
        );
        assert_eq!(per_restore_setting(None, true, None), None);
    }

    use super::*;

    /// A GPU restore's hugepage prefill starts as soon as the restore's Firecracker is known,
    /// before the GPU checks, the early reset and the clone's setup (its name, volume servers
    /// and network), and the memory backend waits for that prefill instead of starting one.
    #[test]
    fn the_prefill_starts_before_the_clone_setup() {
        let code = include_str!("snapshot.rs");
        let code = &code[..code.find("#[cfg(test)]\nmod tests {").unwrap()];
        let run = &code[code
            .find("async fn cmd_snapshot_run_inner(")
            .expect("no restore")..];
        let at = |needle: &str| run.find(needle).unwrap_or_else(|| panic!("no `{needle}`"));
        let runtime = at("snapshot_restore_runtime_config(");
        let prefill = at("early_prefill = Some(EarlyPrefill::start(");
        let checks = at("crate::gpu::check_host_device(");
        let reset = at("crate::gpu::reset::EarlyReset::start(");
        let setup = at("let mut setup = CloneSetupResources::new(");
        let volumes = at("spawn_volume_servers_with_tables(");
        let network = at("\"network configured for clone\"");
        let waited = at("let prefilled = match early_prefill.take() {");
        assert!(
            runtime < prefill
                && prefill < checks
                && prefill < reset
                && prefill < setup
                && prefill < volumes,
            "the prefill must start before the checks and the clone's setup"
        );
        assert!(
            network < waited,
            "the backend must wait for the prefill after the network"
        );
        assert_eq!(
            run.matches("prepare_prefilled_memory(").count(),
            0,
            "the restore must not start a second prefill"
        );
        // A setup that fails after the backend took the memory gives its pool slot back
        // (review of #1875); one that fails before drops the EarlyPrefill, which does.
        let funnel = &run[at("macro_rules! setup_try {")..];
        let funnel = &funnel[..funnel.find("return Err(error);").unwrap()];
        assert!(funnel.contains("if let Some(gate) = prefilled_restore.take() {"));
        assert!(at("let mut prefilled_restore") < at("macro_rules! setup_try {"));
    }

    /// Refills the tests start, by node, instead of a `fcvm gpu spares fill` process.
    static TEST_REFILLS: std::sync::Mutex<Vec<Option<u32>>> = std::sync::Mutex::new(Vec::new());

    fn record_refill(refill: &PrefillRefill) {
        TEST_REFILLS.lock().unwrap().push(refill.node);
    }

    fn refills() -> usize {
        TEST_REFILLS.lock().unwrap().len()
    }

    fn test_refill() -> PrefillRefill {
        PrefillRefill {
            node: Some(0),
            mib: 6144,
        }
    }

    /// A prefill takes a spare only while the restore still wants it, and a spare the restore
    /// gives up is refilled once (review of #1875).
    #[test]
    fn a_dropped_prefill_takes_no_spare_or_gives_back_the_one_it_took() {
        TEST_REFILLS.lock().unwrap().clear();
        // Given up first: the claim never runs and nothing is refilled.
        let gate = ClaimGate::new(record_refill);
        gate.give_up();
        let mut ran = false;
        let claimed = gate
            .claim(test_refill(), || {
                ran = true;
                Ok(Some(1))
            })
            .unwrap();
        assert!(claimed.is_none() && !ran);
        assert_eq!(refills(), 0);
        // The pool had none and the restore gave the memory up: nothing is owed.
        let gate = ClaimGate::new(record_refill);
        assert_eq!(
            gate.claim(test_refill(), || Ok(None::<u8>)).unwrap(),
            Some(None)
        );
        gate.give_up();
        gate.released();
        assert_eq!(refills(), 0);
        // The pool had none and the clone runs on the memory: the pool is filled, once, so
        // restores warm a cold pool (review of #1884).
        let gate = ClaimGate::new(record_refill);
        gate.claim(test_refill(), || Ok(None::<u8>)).unwrap();
        gate.settle();
        gate.give_up();
        gate.released();
        assert_eq!(refills(), 1, "a cold pool is not filled after a restore");
        TEST_REFILLS.lock().unwrap().clear();
        // The clone kept the memory: settled once, and a later release or give-up adds none.
        let gate = ClaimGate::new(record_refill);
        assert_eq!(
            gate.claim(test_refill(), || Ok(Some(1))).unwrap(),
            Some(Some(1))
        );
        gate.settle();
        gate.give_up();
        gate.released();
        assert_eq!(refills(), 1);
    }

    /// #1880: a spare the restore gives up is refilled only after its memory is freed, so on a
    /// fixed hugepage pool the refill has the pages a cancelled copy was still holding; and
    /// memory freed before the give-up is refilled at the give-up.
    #[test]
    fn a_given_up_spare_is_refilled_after_its_memory_is_freed() {
        TEST_REFILLS.lock().unwrap().clear();
        let gate = ClaimGate::new(record_refill);
        let claimed = gate.claim(test_refill(), || Ok(Some(()))).unwrap();
        assert_eq!(claimed, Some(Some(())));
        let memory = PrefillMemory {
            file: Some(tempfile::tempfile().unwrap()),
            gate: gate.clone(),
        };
        gate.give_up();
        assert_eq!(refills(), 0, "refilled while the memory is still held");
        drop(memory);
        assert_eq!(refills(), 1, "not refilled once the memory was freed");
        gate.give_up();
        assert_eq!(refills(), 1, "refilled twice");

        // A copy that failed after it took the spare frees its memory before the give-up.
        let gate = ClaimGate::new(record_refill);
        gate.claim(test_refill(), || Ok(Some(()))).unwrap();
        drop(PrefillMemory {
            file: Some(tempfile::tempfile().unwrap()),
            gate: gate.clone(),
        });
        assert_eq!(refills(), 1);
        gate.give_up();
        assert_eq!(refills(), 2);
    }

    /// Dropping an EarlyPrefill gives the spare up before its task's output (the memory) is
    /// dropped with the task, so freeing that memory finds the refill owed.
    #[tokio::test]
    async fn dropping_an_early_prefill_refills_after_the_memory_it_holds() {
        TEST_REFILLS.lock().unwrap().clear();
        let gate = ClaimGate::new(record_refill);
        gate.claim(test_refill(), || Ok(Some(()))).unwrap();
        let memory = PrefillMemory {
            file: Some(tempfile::tempfile().unwrap()),
            gate: gate.clone(),
        };
        let backing = PrefilledBacking {
            file: std::sync::Arc::new(memory),
            gate: gate.clone(),
        };
        let task = tokio::spawn(async move { Some(backing) });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        let early = EarlyPrefill {
            started: std::time::Instant::now(),
            task: Some(task),
            gate,
        };
        drop(early);
        assert_eq!(refills(), 1);
    }

    #[test]
    fn the_serve_binds_its_socket_before_it_writes_the_ready_record() {
        let code = include_str!("snapshot.rs");
        let code = &code[..code.find("#[cfg(test)]\nmod tests {").unwrap()];
        let bind = code
            .find("server.bind().context(\"binding the memory server socket\")")
            .expect("cmd_snapshot_serve never binds the socket before the record");
        let record = code.find("&serve_ready_record(").expect("no ready record");
        let spawn = code
            .find("server.run(server_cancel_clone)")
            .expect("no run spawn");
        let state = code
            .find(".save_state(&serve_state)")
            .expect("no serve state save");
        assert!(
            bind < state && bind < record && record < spawn,
            "the socket must be bound before the serve state and the ready record name it"
        );
    }

    #[test]
    fn a_restore_takes_every_clean_token() {
        let code = include_str!("snapshot.rs");
        let code = &code[..code.find("#[cfg(test)]\nmod tests {").unwrap()];
        let handoff = code
            .find("begin_handoff(&state_dir, &gpus)")
            .expect("no handoff");
        let take = code
            .find("take_clean_token(&state_dir, sbdf, lease, handoff)")
            .expect("no take");
        let load = code
            .find("super::common::restore_from_snapshot(")
            .expect("no load");
        let document = code
            .find("gpus_reset_confirmed: gpu_open.as_ref()")
            .expect("the guest is not told whether the reset was confirmed");
        let released = code
            .find("drop(gpu_handoff);")
            .expect("the handoff is never released");
        assert!(
            handoff < take && take < load && load < released,
            "the handoff must cover the token through the load that opens the GPU"
        );
        assert!(
            code[..take].contains(
                "tokio::task::spawn_blocking(move || crate::gpu::scrub::begin_handoff(&state_dir, &gpus))"
            ),
            "the handoff's wait must run on a blocking thread"
        );
        // The handoff and the tokens come before the clone's setup owns anything, so a plain
        // `?` there leaves nothing behind; everything after goes through setup_try!.
        let setup = code
            .find("let mut setup = CloneSetupResources::new(")
            .expect("no setup");
        assert!(
            take < setup,
            "the tokens are taken after the setup owns resources"
        );
        let reset = code
            .find("crate::gpu::reset::EarlyReset::start(")
            .expect("no early reset");
        let declared = |name: &str| code.find(name).unwrap_or_else(|| panic!("no `{name}`"));
        assert!(
            declared("let mut _gpu_leases") < declared("let mut gpu_handoff")
                && declared("let mut gpu_handoff") < declared("let mut gpu_reset"),
            "the early reset must be dropped (and waited for) before the handoff and the leases"
        );
        let joined = code
            .find("let prepared = task.finish();")
            .expect("the reset is not joined");
        let restored = code
            .find("drop(gpu_open);")
            .expect("the reset method is not restored");
        assert!(
            take < reset
                && reset < setup
                && joined < document
                && document < load
                && load < restored
                && restored < released,
            "the early reset must start before the setup, be joined before the load, and its \
             guard dropped after the load and before the handoff"
        );
        let rest = &code[take..];
        let collect = rest
            .find(".collect();")
            .expect("the takes are not collected");
        let all = rest
            .find(".all(|&says| says == crate::gpu::scrub::Vouched::Cleared)")
            .expect("no decision");
        assert!(collect < all, "the decision short-circuits the takes");
    }

    /// A GPU restore that falls back to the File backend says so, naming the Firecracker the
    /// host's config pins and the one this build pins, and the fix.
    #[test]
    fn the_prefilled_fallback_names_both_firecrackers_and_the_fix() {
        let stale = prefilled_fallback_message(
            fallback_transport(DirectRestoreMemory::File).1,
            "phone",
            Some("69894de0"),
            Some("4fc14097"),
        );
        for needle in [
            "File backend",
            "69894de0",
            "4fc14097",
            "--generate-config",
            "--kernel-profile phone",
        ] {
            assert!(stale.contains(needle), "no `{needle}` in: {stale}");
        }
        let old_snapshot = prefilled_fallback_message(
            fallback_transport(DirectRestoreMemory::File).1,
            "phone",
            Some("4fc14097"),
            Some("4fc14097"),
        );
        assert!(
            old_snapshot.contains("Remake the snapshot"),
            "{old_snapshot}"
        );
        assert!(!old_snapshot.contains("--generate-config"));
        // A hugepage snapshot falls back to the implicit UFFD server, not the File backend,
        // and the warning and its backend field say so, in the restored record's names.
        let hugepages = fallback_transport(DirectRestoreMemory::ImplicitUffd(
            ImplicitUffdReason::Hugepages,
        ));
        assert_eq!(hugepages.0, "uffd-file");
        let message = prefilled_fallback_message(hugepages.1, "phone", None, None);
        assert!(message.contains("implicit UFFD server") && !message.contains("File backend"));
        assert_eq!(fallback_transport(DirectRestoreMemory::File).0, "file");
        let code = include_str!("snapshot.rs");
        let body = &code[code.find("fn restore_vmm_accepts_prefilled(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(
            body.contains("warn!("),
            "the fallback is not a warning: {body}"
        );
    }

    /// The host image's acceptance check (fleet/ami/host/warm-phone.sh) reads the clone's
    /// restored record as this build prints it: the keys come out sorted, so the record does
    /// not start with `status`. It passes a prefilled restore, also when the record lands
    /// after the check started (fcvm prints it after the guest's ACK, which can come after
    /// the first scene frame), and fails a File fallback and a clone that exited without one
    /// (also with jq 1.6, which the CI container has and which exits 0 for `-e` on empty
    /// input).
    #[test]
    fn the_warm_phone_check_reads_the_restored_record_this_build_prints() {
        let script = include_str!("../../fleet/ami/host/warm-phone.sh");
        let function = &script[script.find("clone_record() {").expect("no clone_record")..];
        let function = &function[..function.find("\n}\n").expect("clone_record does not end") + 3];
        let line = |start: &str| {
            script
                .lines()
                .find(|l| l.starts_with(start))
                .unwrap_or_else(|| panic!("warm-phone.sh has no line starting `{start}`"))
                .to_string()
        };
        let check = format!(
            "{function}{}\n{}\necho \"ok=$ok\"\n",
            line("restored=$(clone_record $cp)"),
            line(r#"[ -n "$restored" ] && echo "$restored" | jq -e"#)
        );
        let record = |backend| {
            restored_record("c", "phone-warm", "v", backend, "firecracker", 1, None).to_string()
        };
        // Lines before the clone's: an earlier record and a line that is not JSON.
        let earlier = format!("{}\n{{not json\n", record("hugepage-prefilled"));
        // jq as 1.6 behaves on empty input (`-e` exits 0), whichever jq this host has.
        let real_jq = std::process::Command::new("bash")
            .args(["-c", "command -v jq"])
            .output()
            .expect("bash");
        let real_jq = String::from_utf8_lossy(&real_jq.stdout).trim().to_string();
        assert!(!real_jq.is_empty(), "the check needs jq");
        let shim = tempfile::tempdir().unwrap();
        let shim_jq = shim.path().join("jq");
        std::fs::write(
            &shim_jq,
            format!(
                "#!/bin/bash\ninput=$(cat)\n[ -n \"$input\" ] || exit 0\nprintf '%s\\n' \"$input\" | exec {real_jq} \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(
            &shim_jq,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let path = format!(
            "{}:{}",
            shim.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let run = |log_now: &str, later: Option<String>, clone_runs: bool| {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("warm-phone.log");
            std::fs::write(&log, format!("{earlier}{log_now}")).unwrap();
            let mut clone = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            if !clone_runs {
                clone.kill().unwrap();
                clone.wait().unwrap();
            }
            let check = std::process::Command::new("bash")
                .env("PATH", &path)
                .arg("-c")
                .arg(format!(
                    "set -u\nLOG={}\nbefore=2\nok=1\ncp={}\n{check}",
                    log.display(),
                    clone.id()
                ))
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("bash");
            if let Some(line) = later {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let mut text = std::fs::read_to_string(&log).unwrap();
                text.push_str(&format!("{line}\n"));
                std::fs::write(&log, text).unwrap();
            }
            let out = check.wait_with_output().unwrap();
            let _ = clone.kill();
            let _ = clone.wait();
            let stdout = String::from_utf8_lossy(&out.stdout).to_string();
            stdout.lines().last().unwrap_or_default().to_string()
        };
        let line_of = |backend| format!("{}\n", record(backend));
        assert_eq!(run(&line_of("hugepage-prefilled"), None, true), "ok=1");
        assert_eq!(run(&line_of("file"), None, true), "ok=0");
        assert_eq!(run("", Some(record("hugepage-prefilled")), true), "ok=1");
        assert_eq!(run("", None, false), "ok=0");
    }

    #[test]
    fn a_binary_names_the_prefilled_backend_by_its_greeting() {
        assert!(binary_names_prefilled(
            b"\x7fELF...FCVM_PREFILLED_MEMORY..."
        ));
        assert!(!binary_names_prefilled(
            b"\x7fELF...FCVM_UFFD_MINOR_BACKING..."
        ));
    }

    /// Only a GPU restore takes prefilled hugepage memory, from a transport it can replace:
    /// the File backend, or the UFFD server a hugepage snapshot would otherwise need.
    #[test]
    fn a_gpu_restore_takes_prefilled_memory() {
        let gpu = vec!["0000:18:00.0".to_string()];
        assert!(prefill_gpu_memory(&gpu, DirectRestoreMemory::File, false));
        assert!(prefill_gpu_memory(
            &gpu,
            DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Hugepages),
            false
        ));
        assert!(!prefill_gpu_memory(&[], DirectRestoreMemory::File, false));
        assert!(
            !prefill_gpu_memory(&gpu, DirectRestoreMemory::File, true),
            "free page reporting"
        );
        assert!(!prefill_gpu_memory(
            &gpu,
            DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Nv2),
            false
        ));
    }

    /// A snapshot whose fc-agent predates `--guest-thp` ignores the mode a restore sends
    /// and reports the restore done, so a restore asking it for a mode is refused, and one
    /// asking for none still runs. A cold boot's snapshot records that its fc-agent applies
    /// the mode, and a clone carries that on to a snapshot of its own.
    #[test]
    fn a_mode_is_refused_for_a_snapshot_whose_agent_ignores_it() {
        let mut json = serde_json::to_value(metadata_fixture()).unwrap();
        json.as_object_mut().unwrap().remove("guest_thp_restore");
        let old: crate::storage::SnapshotMetadata = serde_json::from_value(json).unwrap();
        assert!(!old.guest_thp_restore, "an older config.json has no marker");
        let never = Some("never".to_string());
        let error = restorable_thp_mode(&never, old.guest_thp_restore, "old").unwrap_err();
        assert!(
            format!("{error:#}").contains("does not apply --guest-thp"),
            "{error:#}"
        );
        restorable_thp_mode(&None, old.guest_thp_restore, "old").unwrap();

        let mut vm_state =
            crate::state::VmState::new("vm-thp".to_string(), "alpine:latest".to_string(), 1, 512);
        vm_state.config.guest_thp_restore = true;
        vm_state.config.source_vsock_socket_path =
            Some(std::path::PathBuf::from("/run/test-vsock/vsock.sock"));
        let dir = tempfile::tempdir().unwrap();
        let config = super::super::common::build_snapshot_config(
            &vm_state,
            "thp",
            crate::storage::SnapshotType::User,
            dir.path(),
            Vec::new(),
            Vec::new(),
            None,
        )
        .unwrap();
        assert!(config.metadata.guest_thp_restore);
        let round: crate::storage::SnapshotConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        restorable_thp_mode(&never, round.metadata.guest_thp_restore, "new").unwrap();
    }

    /// A snapshot whose fc-agent predates `--hold-wall-clock` has no marker, and a restore
    /// that asks for it is refused. A cold boot's marker reaches its snapshot.
    #[test]
    fn a_clock_hold_is_refused_for_a_snapshot_whose_agent_steps_it() {
        let old: crate::storage::SnapshotMetadata =
            serde_json::from_value(serde_json::to_value(metadata_fixture()).unwrap()).unwrap();
        assert!(
            !old.clock_hold_restore,
            "an older config.json has no marker"
        );
        let error = holdable_clock(true, old.clock_hold_restore, "old").unwrap_err();
        assert!(
            format!("{error:#}").contains("does not know --hold-wall-clock"),
            "{error:#}"
        );
        holdable_clock(false, old.clock_hold_restore, "old").unwrap();

        let mut vm_state =
            crate::state::VmState::new("vm-clock".to_string(), "alpine".to_string(), 1, 512);
        vm_state.config.booted_this_fcvms_agent();
        vm_state.config.source_vsock_socket_path =
            Some(std::path::PathBuf::from("/run/test-vsock/vsock.sock"));
        let config = super::super::common::build_snapshot_config(
            &vm_state,
            "clock",
            crate::storage::SnapshotType::User,
            std::path::Path::new("/snapshots/clock"),
            Vec::new(),
            Vec::new(),
            None,
        )
        .unwrap();
        let round: crate::storage::SnapshotConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        holdable_clock(true, round.metadata.clock_hold_restore, "new").unwrap();
    }

    /// A clone that reboots in place cold-boots this fcvm's fc-agent in the clone's own
    /// mode (its run's override, not the snapshot's recorded one), and a snapshot of it
    /// then records an fc-agent that applies the mode. Pinned at the source: the reboot
    /// path resolves a kernel and an initrd and launches a VMM.
    #[test]
    fn a_rebooted_clone_boots_in_its_own_mode_and_records_a_capable_agent() {
        let source = include_str!("snapshot.rs");
        let call = source.find("match build_clone_reboot_plan(").unwrap();
        let args = &source[call..call + source[call..].find(".await").unwrap()];
        assert!(
            args.contains("vm_state.config.guest_thp.clone(),"),
            "{args}"
        );
        let relaunched = source.find("bootplan_handle = relaunch_bootplan;").unwrap();
        let after =
            &source[relaunched..relaunched + source[relaunched..].find("continue;").unwrap()];
        assert_eq!(
            after.matches("config.booted_this_fcvms_agent();").count(),
            2,
            "the relaunch must mark the clone, in memory and in its state file: {after}"
        );
        // What a clone of an older snapshot without maps can hold.
        let mut state = crate::state::VmState::new("vm-1".into(), "alpine".into(), 1, 512);
        state.config.guest_thp_restore = false;
        state.config.clock_hold_restore = false;
        state
            .config
            .guest_protocols
            .as_mut()
            .unwrap()
            .insert("volumes".to_string(), 1);
        state.config.booted_this_fcvms_agent();
        assert!(state.config.guest_thp_restore && state.config.clock_hold_restore);
        assert_eq!(
            state.config.guest_protocols,
            Some(crate::guest_protocols::ours())
        );
    }

    /// A snapshot directory holding a `mem_len`-byte memory image and the given config bytes.
    fn working_set_fixture(root: &Path, name: &str, mem_len: u64, config: &[u8]) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("memory.bin"), vec![0u8; mem_len as usize]).unwrap();
        std::fs::write(dir.join("config.json"), config).unwrap();
        dir
    }

    /// `snapshot create` records a write set with a probe only for a memory image that got no
    /// set from its parent: no parent set means record, a parent set means inherit. Never for a
    /// disk-only or Cloud Hypervisor snapshot (no memory image published), hugepage memory, a
    /// GPU-warm snapshot, or a create whose GPU recovery failed.
    #[test]
    fn the_create_records_a_write_set_only_without_a_parent_set() {
        assert!(create_records_write_set(
            true, false, false, false, false, false, false
        ));
        assert!(!create_records_write_set(
            true, true, false, false, false, false, false
        ));
        assert!(!create_records_write_set(
            false, false, false, false, false, false, false
        ));
        assert!(!create_records_write_set(
            true, false, true, false, false, false, false
        ));
        assert!(!create_records_write_set(
            true, false, false, false, true, false, false
        ));
        assert!(!create_records_write_set(
            true, false, false, false, false, true, false
        ));
    }

    /// One generation of the snapshot `tag` in `dir`: a 16-page memory image and a config
    /// naming it, with a generation id of its own.
    fn write_set_generation(dir: &Path, tag: &str, fill: u8) {
        std::fs::create_dir_all(dir).unwrap();
        let memory = dir.join("memory.bin");
        std::fs::write(&memory, vec![fill; 16 * 4096]).unwrap();
        let config: crate::storage::snapshot::SnapshotConfig =
            serde_json::from_value(serde_json::json!({
                "name": tag,
                "vm_id": "vm",
                "generation_id": uuid::Uuid::new_v4(),
                "network_boundary_version": crate::storage::snapshot::SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                "container_start_version": crate::storage::snapshot::SNAPSHOT_CONTAINER_START_VERSION,
                "source_vsock_socket_path": "/source/vsock.sock",
                "memory_path": memory,
                "vmstate_path": dir.join("vmstate.bin"),
                "disk_path": dir.join("disk.raw"),
                "created_at": "2026-12-11T00:00:00Z",
                "snapshot_type": "User",
                "kind": "Full",
                "metadata": {
                    "image": "alpine",
                    "vcpu": 1,
                    "memory_mib": 256,
                    "network_config": {"tap_device": "tap", "guest_mac": "00:00:00:00:00:00"}
                }
            }))
            .unwrap();
        std::fs::write(
            dir.join("config.json"),
            serde_json::to_vec_pretty(&config).unwrap(),
        )
        .unwrap();
    }

    /// A snapshot with neither a memory image nor memory that arrives, run with --memory-base, is
    /// refused by naming --memory-base, the option given (#2774: it named --memory-from). One with
    /// its image on this host is what `snapshot hold` keeps, so it runs.
    #[test]
    fn a_memory_base_refusal_names_memory_base() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("plain");
        write_set_generation(&dir, "plain", 1);
        let config = std::fs::read(dir.join("config.json")).unwrap();
        let config: crate::storage::SnapshotConfig = serde_json::from_slice(&config).unwrap();
        check_memory_base(&config, "plain").unwrap();
        let error = format!(
            "{:#}",
            arriving_memory_runs(&config, "plain", "--memory-from").unwrap_err()
        );
        assert!(error.starts_with("--memory-from is for"), "{error}");
        std::fs::remove_file(dir.join("memory.bin")).unwrap();
        let error = format!("{:#}", check_memory_base(&config, "plain").unwrap_err());
        assert_eq!(
            error,
            "--memory-base is for a snapshot imported with --memory-arrives, and plain is not"
        );
    }

    /// An overlay has no memory that could be sent, and is told from a snapshot whose memory is.
    #[test]
    fn an_overlay_is_not_taken_for_a_snapshot_whose_memory_arrives() {
        use crate::storage::memory_runs::list_of;
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("changed");
        write_set_generation(&dir, "changed", 1);
        std::fs::remove_file(dir.join("memory.bin")).unwrap();
        std::fs::write(dir.join("memory.runs"), list_of(256 << 20, &[])).unwrap();
        let config = std::fs::read(dir.join("config.json")).unwrap();
        let mut config: crate::storage::SnapshotConfig = serde_json::from_slice(&config).unwrap();
        arriving_memory_runs(&config, "changed", "--memory-from").unwrap();
        config.overlay_of = Some(crate::storage::snapshot::OverlayOf {
            generation: uuid::Uuid::new_v4(),
            files: Default::default(),
            on_disks: false,
        });
        let refused = arriving_memory_runs(&config, "changed", "--memory-from").unwrap_err();
        assert!(
            refused.to_string().contains("--memory-base FILE"),
            "{refused}"
        );
    }

    /// A create into the tag its VM was restored from (a potato player's sleep) replaces the
    /// generation it reads its parent's write set from. The create reads that set before it
    /// publishes and gives it to the new generation after, so the new generation starts with
    /// it and the create runs no write-set probe (#2482). A parent with no set still leaves the
    /// create to probe.
    #[test]
    fn a_create_into_the_tag_it_was_restored_from_gives_the_parents_write_set() {
        use crate::storage::write_set::Target;
        let tmp = tempfile::TempDir::new().unwrap();
        let tag = tmp.path().join("potato-0");
        let target = |dir: &Path| {
            Target::at_restore(dir, &dir.join("memory.bin"), &dir.join("config.json")).unwrap()
        };

        for parent_has_a_set in [true, false] {
            let _ = std::fs::remove_dir_all(&tag);
            write_set_generation(&tag, "potato-0", 1);
            let text = format!("0 {}\n{} {}\n", 2 * 4096, 9 * 4096, 4096);
            if parent_has_a_set {
                std::fs::write(target(&tag).sidecar(), &text).unwrap();
            }

            // The create: the parent's set is read while the parent generation is the one at
            // the tag, then the new generation replaces it as `atomic_replace_dir` does.
            let parent = read_parent_write_set(&tag, "potato-0");
            let creating = crate::commands::common::snapshot_sibling(&tag, "creating");
            write_set_generation(&creating, "potato-0", 2);
            crate::utils::rename_exchange(&creating, &tag).unwrap();
            std::fs::remove_dir_all(&creating).unwrap();
            let inherited =
                give_parent_write_set(parent.as_ref(), &tag, &tag.join("memory.bin"), "potato-0");

            let child = target(&tag);
            assert_eq!(inherited, parent_has_a_set);
            assert_eq!(
                create_records_write_set(true, inherited, false, false, false, false, false),
                !parent_has_a_set,
                "parent_has_a_set={parent_has_a_set}"
            );
            assert_eq!(child.recorded(), None);
            assert_eq!(
                std::fs::read_to_string(child.provisional()).ok(),
                parent_has_a_set.then(|| text.clone()),
                "parent_has_a_set={parent_has_a_set}"
            );
        }

        // Both creates read the parent's set before the core that publishes the new generation
        // and give it after; a read after the publish reads the generation it replaced.
        let create = include_str!("snapshot.rs");
        let create = &create[create.find("async fn cmd_snapshot_create(").unwrap()..];
        let cache = include_str!("podman/snapshot.rs");
        for (name, body, core) in [
            (
                "snapshot create",
                create,
                "super::common::create_snapshot_core(",
            ),
            (
                "the podman cache",
                cache,
                "crate::commands::common::create_snapshot_core(",
            ),
        ] {
            let read = body.find("read_parent_write_set(").unwrap_or(usize::MAX);
            let core = body.find(core).unwrap();
            let give = body.find("give_parent_write_set(").unwrap();
            assert!(
                read < core && core < give,
                "{name} reads the parent's write set after the new generation is published"
            );
        }
    }

    /// A TTY snapshot's restore never makes the output handshake, and a clone whose output
    /// never connected records nothing, so a probe of one would restore a VM for nothing.
    #[test]
    fn the_create_runs_no_write_set_probe_for_a_tty_snapshot() {
        assert!(!create_records_write_set(
            true, false, false, true, false, false, false
        ));
    }

    /// `--no-probe`: the create of a snapshot that would get a probe runs none.
    #[test]
    fn the_create_runs_no_write_set_probe_when_told_not_to() {
        let probes =
            |no_probe| create_records_write_set(true, false, false, false, false, false, no_probe);
        assert!(probes(false));
        assert!(!probes(true));
    }

    /// `serve`'s recording clone runs no hook another run left in the snapshot, and keeps the
    /// snapshot's limit on what of the host it may reach.
    #[test]
    fn a_recording_clone_runs_no_recorded_hook_and_keeps_the_host_limit() {
        let mut meta = metadata_fixture();
        meta.network_mode = FcNetworkMode::Rootless;
        meta.restore_hook = Some("true".to_string());
        meta.host_loopback_ports = Some("80".parse().unwrap());
        let mut args = snapshot_runtime_args_without_overrides();
        args.inherit_recorded_hook = true;
        args.rootless_stack = crate::cli::RootlessStack::Tun;
        assert_eq!(clone_restore_hook(&args, &meta).as_deref(), Some("true"));
        args.record_write_set = true;
        assert_eq!(clone_restore_hook(&args, &meta), None);
        assert_eq!(
            clone_host_loopback_ports(&args, &meta).unwrap(),
            meta.host_loopback_ports
        );
    }

    /// A clone gets the snapshot's --host-loopback-ports unless its caller lists its own, so
    /// `snapshot run` with no option never widens a recorded limit. A cache hit takes the
    /// run's, none included: the pre-start key does not hold it. Where the clone's network
    /// cannot keep the limit, the restore is refused.
    #[test]
    fn a_clone_keeps_the_recorded_host_loopback_limit_unless_it_is_given_one() {
        use crate::cli::RootlessStack;
        let limit = |ports: &str| Some(ports.parse::<crate::network::HostLoopbackPorts>().unwrap());
        let clone = |given: Option<&str>, recorded: Option<&str>, inherit, stack| {
            let mut args = snapshot_runtime_args_without_overrides();
            args.host_loopback_ports = given.and_then(limit);
            args.inherit_recorded_hook = inherit;
            args.rootless_stack = stack;
            let mut meta = metadata_fixture();
            meta.network_mode = FcNetworkMode::Rootless;
            meta.host_loopback_ports = recorded.and_then(limit);
            // As the restore reads it: from the snapshot's config.json.
            let meta = serde_json::from_value(serde_json::to_value(meta).unwrap()).unwrap();
            clone_host_loopback_ports(&args, &meta)
        };
        let tun = RootlessStack::Tun;
        for (given, recorded, inherit, gets) in [
            (None, Some("80,81"), true, limit("80,81")),
            (None, Some(""), true, limit("")),
            (Some("80"), Some("80,81"), true, limit("80")),
            (Some("80,82"), Some("80"), true, limit("80,82")),
            (Some("80"), None, true, limit("80")),
            (None, None, true, None),
            (Some("80"), Some("81"), false, limit("80")),
            (None, Some("81"), false, None),
        ] {
            assert_eq!(
                clone(given, recorded, inherit, tun).unwrap(),
                gets,
                "given {given:?}, recorded {recorded:?}, inherit {inherit}"
            );
        }
        let pasta = RootlessStack::Pasta;
        for (given, recorded) in [(None, Some("80")), (Some("80"), None)] {
            let error = format!("{:#}", clone(given, recorded, true, pasta).unwrap_err());
            assert!(error.contains("needs --rootless-stack tun"), "{error}");
        }
        assert_eq!(clone(None, None, true, pasta).unwrap(), None);
        assert_eq!(clone(None, Some("80"), false, pasta).unwrap(), None);
    }

    /// A rebooting clone boots with its host's resolvers of that moment, so its plan is refused
    /// when the clone's own limit, which may not be the snapshot's, keeps the guest from them.
    #[tokio::test]
    async fn a_reboot_that_leaves_a_limited_clone_without_a_resolver_is_refused() {
        let plan = |recorded: &str, own: &str| {
            let mut meta = metadata_fixture();
            meta.network_mode = FcNetworkMode::Rootless;
            meta.host_loopback_ports = Some(recorded.parse().unwrap());
            let own: crate::network::HostLoopbackPorts = own.parse().unwrap();
            async move {
                build_clone_reboot_plan(
                    &meta,
                    &[],
                    "clone",
                    1,
                    256,
                    None,
                    false,
                    None,
                    None,
                    None,
                    &crate::network::NetworkConfig::default(),
                    &RuntimeConfig::default(),
                    Path::new("/disk.raw"),
                    Path::new("/vm/vsock.sock"),
                    None,
                    host_inputs(&[(&["10.0.2.2"], &[])]),
                    Some(&own),
                )
                .await
                .err()
                .map(|error| format!("{error:#}"))
                .unwrap_or_default()
            }
        };
        let refused = "add 53 to the list";
        let error = plan("53,8080", "8080").await;
        assert!(error.contains(refused), "{error}");
        // Past the check, the plan needs a kernel, which a unit test's host may not have.
        let error = plan("8080", "53,8080").await;
        assert!(!error.contains(refused), "{error}");

        let source = include_str!("snapshot.rs");
        let call = source.find("match build_clone_reboot_plan(").unwrap();
        let call = &source[call..call + source[call..].find(".await").unwrap()];
        assert!(
            call.contains("args.host_loopback_ports.as_ref(),"),
            "{call}"
        );
    }

    /// A clone can run for days before it reboots, and its host's name servers can change
    /// meanwhile. The reboot reads them again instead of using those of the restore. Pinned
    /// at the source, because the reboot path launches a VMM.
    #[test]
    fn a_rebooted_clone_is_given_the_name_servers_its_host_has_then() {
        let source = include_str!("snapshot.rs");
        let plan = source.find("let reboot_plan = if").unwrap();
        let end = source.find("match build_clone_reboot_plan(").unwrap();
        let before = &source[plan..end];
        assert!(before.contains("GuestBootInputs::resolve("), "{before}");
    }

    /// The guest of a snapshot keeps the relays its source set up, so a list that leaves out
    /// one of their ports is refused, whichever kind of snapshot it is: the check runs before
    /// the disk-only clone takes its own path.
    #[test]
    fn a_clones_list_without_a_forwarded_port_is_refused() {
        let mut args = snapshot_runtime_args_without_overrides();
        args.rootless_stack = crate::cli::RootlessStack::Tun;
        let mut meta = metadata_fixture();
        meta.network_mode = FcNetworkMode::Rootless;
        meta.forward_localhost = vec![8080, 9099];
        args.host_loopback_ports = Some("8080,9099".parse().unwrap());
        clone_host_loopback_ports(&args, &meta).unwrap();
        args.host_loopback_ports = Some("8080".parse().unwrap());
        let error = format!("{:#}", clone_host_loopback_ports(&args, &meta).unwrap_err());
        assert!(error.contains("--forward-localhost 9099"), "{error}");
        assert!(error.contains("Add 9099 to the list or restore"), "{error}");
    }

    /// The probe keeps the source's confinement and publishes no host port: the source still
    /// holds its listeners, and a probe that inherited them would fail to bind.
    #[test]
    fn the_write_set_probe_is_confined_like_its_source_and_publishes_nothing() {
        for confine in [false, true] {
            // A limit goes with the confinement here only to cover both values of each.
            let limited = confine;
            let command =
                write_set_probe_command(Path::new("/fcvm"), "tag", "probe", confine, limited);
            let args: Vec<_> = command
                .as_std()
                .get_args()
                .map(|arg| arg.to_str().unwrap().to_string())
                .collect();
            assert!(args.contains(&"--write-set-probe".to_string()), "{args:?}");
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["--publish", PUBLISH_NONE]),
                "the probe inherits the source's host ports: {args:?}"
            );
            assert_eq!(
                args.contains(&"--confine".to_string()),
                confine,
                "confine={confine}: {args:?}"
            );
            assert_eq!(
                args.windows(2)
                    .any(|pair| pair == ["--rootless-stack", "tun"]),
                limited,
                "a limited snapshot restores on the TUN stack alone: {args:?}"
            );
        }
    }

    /// A disk-only or raw snapshot cannot be recorded by the probe; `snapshot run` refuses the
    /// flag for them before either dispatch, so neither runs an ordinary workload.
    #[test]
    fn the_write_set_probe_is_refused_before_the_disk_only_and_raw_dispatches() {
        use crate::storage::SnapshotKind;
        assert!(refuse_write_set_probe(true, SnapshotKind::DiskOnly, true, "t").is_err());
        assert!(refuse_write_set_probe(true, SnapshotKind::Full, false, "t").is_err());
        assert!(refuse_write_set_probe(true, SnapshotKind::Full, true, "t").is_ok());
        assert!(refuse_write_set_probe(false, SnapshotKind::DiskOnly, false, "t").is_ok());
        let source = include_str!("snapshot.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        let inner = &code[code.find("async fn cmd_snapshot_run_inner(").unwrap()..];
        let refused = inner
            .find("refuse_write_set_probe(")
            .expect("cmd_snapshot_run_inner does not refuse the probe");
        for dispatch in ["cmd_snapshot_run_disk_only(", "cmd_snapshot_run_raw("] {
            assert!(
                refused < inner.find(dispatch).unwrap(),
                "the probe is refused after {dispatch}"
            );
        }
    }

    /// The write set of `serve`'s recording clone holds what a command run in it wrote (#3176),
    /// and is the one read before the command when that fails or hangs.
    #[tokio::test(start_paused = true)]
    async fn a_recorded_write_set_holds_what_a_command_that_succeeded_wrote() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let after = crate::storage::write_set::RECORD_AFTER;
        let live = tokio_util::sync::CancellationToken::new();
        let read = |written: &mut Arc<AtomicU32>| Ok(written.load(Ordering::SeqCst));
        for (takes, succeeds, set, ends) in [
            (Duration::ZERO, true, 1, after),
            (after / 2, true, 1, after + after / 2),
            (Duration::ZERO, false, 0, after),
            (after * 100, true, 0, after * 2),
        ] {
            let written = Arc::new(AtomicU32::new(0));
            let command = async {
                written.store(1, Ordering::SeqCst);
                tokio::time::sleep(takes).await;
                succeeds
            };
            let started = tokio::time::Instant::now();
            let recorded = read_write_set(written.clone(), read, after, &live, Some(command)).await;
            let case = format!("a command of {takes:?}, succeeds: {succeeds}");
            assert_eq!(recorded.unwrap().unwrap().1, set, "{case}");
            assert_eq!(started.elapsed(), ends, "{case}");
        }

        let stopped = tokio_util::sync::CancellationToken::new();
        stopped.cancel();
        let none = None::<std::future::Ready<bool>>;
        let recorded = read_write_set(Arc::default(), read, after, &stopped, none).await;
        assert!(recorded.is_none(), "a stopped clone's set was read");
    }

    /// The recording restore holds `serve`'s one recording turn until it exits, and it exits
    /// only once its blocking threads are done. A command that cannot reach the guest must not
    /// leave one of them retrying the connect for longer than the command was given.
    #[test]
    fn a_recorded_command_that_cannot_connect_stops_retrying() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("vsock.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let connects = Arc::new(AtomicU32::new(0));
        let counted = connects.clone();
        std::thread::spawn(move || {
            // Closed at once: the guest's exec server is not there.
            for stream in listener.incoming() {
                counted.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let command = recorded_command(true).unwrap();
        assert!(!runtime.block_on(run_recorded_command(&command, &socket, "example-vm")));
        // Waits for the blocking threads, as the restore's exit does.
        drop(runtime);
        let connects = connects.load(Ordering::SeqCst);
        // 41 is every attempt of the connect's ladder.
        assert!(connects < 41, "{connects} connect attempts");
    }

    /// Only `serve`'s own recording clone runs one: any other clone that records is somebody's.
    #[test]
    fn only_the_servers_recording_clone_runs_a_command() {
        assert_eq!(recorded_command(true).unwrap(), ["sh", "-c", "echo"]);
        assert_eq!(recorded_command(false), None);
        let source = include_str!("snapshot.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        for step in [
            "recorded_command(args.record_write_set)",
            "run_recorded_command(command, vsock, vm_id)",
            "RECORD_AFTER,\n                        &cancel,\n                        command,",
        ] {
            assert!(code.contains(step), "the recording clone lost `{step}`");
        }
    }

    /// The podman snapshot cache's creates never run the write-set probe: its 2 s would land on
    /// the miss path, which a first `podman run` waits on. They give a parent's set and nothing
    /// else.
    #[test]
    fn the_podman_miss_path_never_records_a_write_set() {
        let flat = |source: &str| source.split_whitespace().collect::<String>();
        let cache = flat(include_str!("podman/snapshot.rs"));
        let podman = flat(include_str!("podman/mod.rs"));
        for probe in [
            "record_write_set_by_probe",
            "--write-set-probe",
            "write_set_probe:true",
        ] {
            assert!(
                !cache.contains(probe) && !podman.contains(probe),
                "the podman snapshot cache runs the write-set probe ({probe})"
            );
        }
        assert!(
            cache.contains("give_parent_write_set("),
            "the podman snapshot cache no longer gives a parent's set, so this check reads the \
             wrong file"
        );
    }

    #[test]
    fn inherit_working_set_gives_the_child_the_parents_recorded_set() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mem_len = 64 * 4096;
        let parent_dir = working_set_fixture(tmp.path(), "parent", mem_len, b"parent");
        let child_dir = working_set_fixture(tmp.path(), "child", mem_len, b"child");
        let (recording, _) = open_snapshot_working_set(&parent_dir).unwrap();
        let mut observed = recording.recorder();
        observed.insert_range(3 * 4096, 5 * 4096);
        observed.insert_range(40 * 4096, 4096);
        recording.merge_and_persist(&observed).unwrap();

        // What the create does: open the parent from disk, then inherit into the child.
        let (parent, parent_len) = open_snapshot_working_set(&parent_dir).unwrap();
        assert_eq!(
            inherit_working_set(&parent, parent_len, &child_dir).unwrap(),
            (6, 6 * 4096)
        );

        // A serve of the child loads the sidecar the inherit wrote, keyed to the child's image.
        let (child, _) = open_snapshot_working_set(&child_dir).unwrap();
        assert_eq!(child.to_prefetch(), observed);
    }

    /// `snapshot create` writes the inherited set while it holds the new snapshot's
    /// generation lock exclusively, so the write must not wait on that lock, and a serve that
    /// opens the snapshot once the create gives the lock back must find the set.
    #[test]
    fn inherit_working_set_runs_while_the_create_holds_the_snapshot_lock() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mem_len = 64 * 4096;
        let parent_dir = working_set_fixture(tmp.path(), "parent", mem_len, b"parent");
        let child_dir = working_set_fixture(tmp.path(), "child", mem_len, b"child");
        let (recording, _) = open_snapshot_working_set(&parent_dir).unwrap();
        let mut observed = recording.recorder();
        observed.insert_range(3 * 4096, 5 * 4096);
        recording.merge_and_persist(&observed).unwrap();
        let (parent, parent_len) = open_snapshot_working_set(&parent_dir).unwrap();

        let held = std::fs::File::create(crate::commands::common::snapshot_sibling(
            &child_dir, "lock",
        ))
        .unwrap();
        held.try_lock().unwrap();

        let (done, finished) = std::sync::mpsc::channel();
        let child = child_dir.clone();
        std::thread::spawn(move || {
            let result = inherit_working_set(&parent, parent_len, &child);
            done.send(result.map_err(|error| format!("{error:#}"))).ok();
        });
        let inherited = finished
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("inherit_working_set did not finish within 30 s while the create held the generation lock");
        assert_eq!(inherited.unwrap(), (5, 5 * 4096));

        held.unlock().unwrap();
        let (served, _) = open_snapshot_working_set(&child_dir).unwrap();
        assert_eq!(served.to_prefetch(), observed);
    }

    #[test]
    fn inherit_working_set_refuses_an_image_of_another_size() {
        let tmp = tempfile::TempDir::new().unwrap();
        let parent_dir = working_set_fixture(tmp.path(), "parent", 64 * 4096, b"parent");
        let child_dir = working_set_fixture(tmp.path(), "child", 32 * 4096, b"child");
        let (recording, _) = open_snapshot_working_set(&parent_dir).unwrap();
        let mut observed = recording.recorder();
        observed.insert_range(0, 4096);
        recording.merge_and_persist(&observed).unwrap();

        let (parent, parent_len) = open_snapshot_working_set(&parent_dir).unwrap();
        let error = inherit_working_set(&parent, parent_len, &child_dir).unwrap_err();
        assert!(
            format!("{error:#}").contains("do not name the same guest pages"),
            "{error:#}"
        );
        let sidecar = crate::uffd::WorkingSetStore::path_for(
            &child_dir.join("memory.bin"),
            &crate::uffd::WorkingSetKey::UNKEYED,
        );
        assert!(
            !sidecar.exists(),
            "a refused inherit wrote {}",
            sidecar.display()
        );
    }

    /// What counts as in use is the lock a reader holds on the memory file (#1067). The
    /// pass used to ask fcvm's state directory, which names a snapshot a running VM was only
    /// created from, and which a server writes to after it has started reading.
    #[test]
    fn in_use_is_decided_by_the_memory_files_lock_and_not_by_fcvms_states() {
        let source = include_str!("snapshot.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let from = code
            .find("fn release_idle_snapshot_memory(")
            .expect("the function that starts the release pass");
        let body = &code[from..from + code[from..].find("\n}\n").expect("its end")];
        assert!(body.contains("release_idle_snapshots(&snapshot_dir, &serving)"));
        for asked in ["StateManager", "list_vms", "snapshot_name", "pid"] {
            assert!(
                !body.contains(asked),
                "the release pass reads {asked} to decide what is in use: a server that has \
                 not published its state yet, or a VM that only names a snapshot as its diff \
                 base, is judged wrongly that way"
            );
        }
    }

    /// The implicit memory server of a restore binds its socket in the VM's own runtime
    /// directory under the short private name, not the shared one with the server's pid and
    /// start time, which the runtime directory's socket budget does not cover.
    ///
    /// RED ON THE PREVIOUS TREE: the implicit server bound
    /// `uffd-implicit-<pid>-<start>.sock` there, 110 bytes under the container lane's runtime
    /// base, and the prepare's recording restore failed on it (no working set recorded).
    #[test]
    fn the_implicit_memory_server_binds_the_private_name_in_the_vm_runtime_directory() {
        let source = include_str!("snapshot.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let start = code
            .find("\"starting implicit UFFD server for snapshot restore\"")
            .expect("the implicit server's start");
        let call = &code[start..];
        let call = &call[call.find("UffdServer::new(").expect("its UffdServer::new")..];
        let call = &call[..call
            .find(".context(\"creating implicit UFFD server\")")
            .unwrap()];
        assert!(
            call.contains("SocketAt::Private(&data_dir)"),
            "the implicit memory server does not bind the private name in the VM's runtime \
             directory:\n{call}"
        );
    }

    /// Both places that build a memory server release idle snapshots first (#1066): the
    /// `snapshot serve` command and the implicit server inside `snapshot run`.
    #[test]
    fn every_memory_server_is_built_after_idle_snapshots_were_released() {
        let source = include_str!("snapshot.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let servers: Vec<usize> = code
            .match_indices("UffdServer::new(")
            .map(|(at, _)| at)
            .collect();
        assert_eq!(
            servers.len(),
            2,
            "this file builds a memory server in {} places, not the two this test knows",
            servers.len()
        );
        let mut from = 0;
        for at in servers {
            assert!(
                code[from..at].contains("release_idle_snapshot_memory(&"),
                "a memory server is built with no release of idle snapshots before it: without \
                 one, a restore that follows another snapshot's reads its recorded pages \
                 several times over"
            );
            from = at;
        }
    }
    /// `snapshot create`'s probe does not drop other snapshots' memory files from the page
    /// cache; every other implicit server does, as `snapshot serve` does.
    #[test]
    fn only_the_create_probe_leaves_idle_snapshots_cached() {
        assert!(!ImplicitUffdReason::WriteSetProbe.releases_idle_snapshots());
        for reason in [
            ImplicitUffdReason::Hugepages,
            ImplicitUffdReason::Nv2,
            ImplicitUffdReason::Forced,
        ] {
            assert!(reason.releases_idle_snapshots(), "{reason}");
        }
    }

    /// The implicit server's release pass is gated on the restore's reason, so the create's
    /// probe skips it.
    ///
    /// RED ON THE PREVIOUS TREE: the probe's implicit server ran the pass, so each create
    /// dropped every other idle snapshot's memory file, and the next File-backend burst of one
    /// of them read it from disk (0.30 against 0.15 CPU-s a start).
    #[test]
    fn the_implicit_servers_release_pass_is_gated_on_its_reason() {
        let source = include_str!("snapshot.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let start = code
            .find("\"starting implicit UFFD server for snapshot restore\"")
            .expect("the implicit server's start");
        let rest = &code[start..];
        let call = rest
            .find("release_idle_snapshot_memory(&snapshot_name);")
            .expect("the implicit server's release pass");
        let gate = rest[..call]
            .rfind("if reason.releases_idle_snapshots() {")
            .expect("the implicit server releases idle snapshots without asking its reason");
        assert!(
            !rest[gate..call].contains('}'),
            "the release pass is not inside the reason's gate:\n{}",
            &rest[gate..call]
        );
    }

    use crate::storage::snapshot::SnapshotVolumeConfig;
    use crate::storage::SnapshotKind;

    #[test]
    fn snapshot_lineage_retries_are_bounded() {
        let mut retries = 0;
        for _ in 1..SNAPSHOT_LINEAGE_RETRY_LIMIT {
            record_snapshot_lineage_retry(&mut retries).unwrap();
        }
        let error = record_snapshot_lineage_retry(&mut retries)
            .expect_err("continuously-changing lineage must not wait forever");
        assert_eq!(retries, SNAPSHOT_LINEAGE_RETRY_LIMIT);
        assert!(
            error.to_string().contains("did not stabilize after 64"),
            "unexpected error: {error:#}"
        );
    }

    /// A routed clone's network is in restore mode and carries this host's
    /// resolver, the snapshot's forwarded localhost ports and the prefix this run
    /// was given. Without the mode, `RoutedNetwork::setup` probes the AWS VPC
    /// resolver, a 2 s timeout on every host outside such a VPC, whenever the
    /// host names no IPv6 resolver.
    #[test]
    fn a_routed_restore_carries_this_hosts_resolver() {
        let mut meta = metadata_fixture();
        meta.network_config.dns_server = Some("2001:db8:a::53".to_string());
        meta.forward_localhost = vec![3300, 4026];
        let net = routed_network_for_restore(
            "vm-restore".to_string(),
            "tap-vm-resto".to_string(),
            Vec::new(),
            &meta,
            Some("2001:db8::53".to_string()),
            Some("2001:db8:1::/64".to_string()),
            Some("2001:db8:1::7".parse().unwrap()),
        );
        assert!(
            net.is_restore(),
            "a clone's network must be in restore mode"
        );
        assert_eq!(
            net.ipv6_dns(),
            Some("2001:db8::53"),
            "the restore's network must carry this host's resolver, not the snapshot's"
        );
        assert_eq!(net.forward_localhost(), &[3300, 4026]);
        assert_eq!(net.ipv6_prefix(), Some("2001:db8:1::/64"));
        assert_eq!(
            net.ipv6_address(),
            Some("2001:db8:1::7".parse().unwrap()),
            "the restore's network must carry the clone's --ipv6-address"
        );
    }

    /// #1079: a disk-only routed clone boots under the prefix `snapshot run` was given, and
    /// without one detects the host's /64 as `podman run` does. The prefix the snapshot
    /// recorded is never used. A rootless clone has none.
    #[test]
    fn run_args_from_metadata_take_the_restore_prefix() {
        let recorded = "2001:db8:aaaa:1::/112".to_string();
        let given = "2001:db8:bbbb:2::/112".to_string();
        let mut routed = metadata_fixture();
        routed.image = "localhost/app:latest".to_string();
        routed.vcpu = 1;
        routed.memory_mib = 512;
        routed.username = None;
        routed.user = None;
        routed.network_mode = crate::firecracker::FcNetworkMode::Routed;
        routed.ipv6_prefix = Some(recorded);
        routed.kernel_profile = None;
        routed.image_mode = None;
        routed.image_disk_path = None;
        let boot = |meta: &crate::storage::SnapshotMetadata, given: Option<&String>| {
            run_args_from_snapshot_metadata(
                meta,
                &[],
                "c".to_string(),
                1,
                512,
                None,
                false,
                None,
                given,
                None,
                None,
                None,
                None,
            )
            .ipv6_prefix
        };
        assert_eq!(
            boot(&routed, Some(&given)),
            Some(given.clone()),
            "a routed clone takes the given prefix"
        );
        assert_eq!(
            boot(&routed, None),
            None,
            "without one the host's own /64 is detected, never the snapshot's prefix"
        );
        let mut rootless = routed.clone();
        rootless.network_mode = crate::firecracker::FcNetworkMode::Rootless;
        assert_eq!(
            boot(&rootless, Some(&given)),
            None,
            "a rootless clone has no prefix, whatever the snapshot recorded"
        );
    }

    /// #1540: a clone whose backend reports no resolver (rootless) records the one its
    /// snapshot baked, so a snapshot of the clone carries it on; a resolver the
    /// backend did report is kept.
    #[test]
    fn a_clone_keeps_the_resolver_its_snapshot_baked() {
        let saved = crate::network::NetworkConfig {
            dns_server: Some("10.0.2.2".to_string()),
            dns_search: Some("corp.example".to_string()),
            ..Default::default()
        };
        let mut rootless = crate::network::NetworkConfig::default();
        keep_baked_resolver(&mut rootless, &saved);
        assert_eq!(rootless.dns_server.as_deref(), Some("10.0.2.2"));
        assert_eq!(rootless.dns_search.as_deref(), Some("corp.example"));

        let mut reported = crate::network::NetworkConfig {
            dns_server: Some("192.0.2.53".to_string()),
            ..Default::default()
        };
        keep_baked_resolver(&mut reported, &saved);
        assert_eq!(reported.dns_server.as_deref(), Some("192.0.2.53"));

        let source = include_str!("snapshot.rs");
        let setup = source.find(".context(\"setting up network\"));").unwrap();
        assert!(
            source[setup..]
                .trim_start_matches(|c| c != '\n')
                .trim_start()
                .starts_with("keep_baked_resolver(&mut network_config, saved_network);"),
            "snapshot run must record the baked resolver right after network setup"
        );
    }

    /// A snapshot records the host kernel when its profile runs KVM in the guest, and a
    /// restore checks it right after loading the snapshot, before anything is set up.
    #[test]
    fn a_restore_checks_the_recorded_host_kernel_before_it_sets_anything_up() {
        let source = include_str!("snapshot.rs");
        let body = &source[source.find("async fn cmd_snapshot_run_inner(").unwrap()..];
        let check = body
            .find("snapshot_config.metadata.check_host_kernel(")
            .expect("no host kernel check");
        assert!(body.find("load_snapshot_for_restore(").unwrap() < check);
        assert!(check < body.find("clone_volumes(").unwrap());
        assert!(check < body.find("SnapshotRestoreConfig {").unwrap());
        let builder = include_str!("common.rs");
        assert!(builder.contains("host_kernel: crate::setup::rootfs::guest_kvm_host_kernel("));
        // The CPU of an AMD host is recorded, keyed and checked at the same places.
        let cpu = body
            .find(".check_host_cpu(&snapshot_name,")
            .expect("no host CPU check");
        assert!(body.find("load_snapshot_for_restore(").unwrap() < cpu);
        assert!(cpu < body.find("clone_volumes(").unwrap());
        assert!(builder.contains("host_cpu: crate::utils::amd_host_cpu(),"));
        assert!(
            include_str!("podman/snapshot.rs").contains("host_cpu: crate::utils::amd_host_cpu(),")
        );
    }

    /// A snapshot's metadata, for the tests that read it back.
    fn metadata_fixture() -> crate::storage::SnapshotMetadata {
        crate::storage::SnapshotMetadata {
            image: "localhost/myapp:latest".to_string(),
            vcpu: 2,
            memory_mib: 1024,
            network_config: crate::network::NetworkConfig::default(),
            volumes: vec![],
            health_check_url: None,
            health_check_timeout: 5,
            restore_hook: None,
            guest_thp: None,
            guest_thp_restore: false,
            clock_hold_restore: false,
            dns_override: Some(None),
            hugepages: false,
            host_thp: false,
            extra_disks: vec![],
            pmem_devices: vec![],
            nfs_shares: vec![],
            username: Some("ubuntu".to_string()),
            user: Some("1000:1000".to_string()),
            port_mappings: vec![],
            published_guest_ports: None,
            forward_localhost: vec![],
            host_loopback_ports: None,
            network_mode: crate::firecracker::FcNetworkMode::Rootless,
            ipv6_prefix: None,
            tty: false,
            interactive: false,
            kernel_profile: Some("btrfs".to_string()),
            image_mode: Some("overlay".to_string()),
            image_disk_path: Some(std::path::PathBuf::from("/cache/img.storage-v2.img")),
            image_disk_identity: None,
            image_disk_pmem: false,
            hypervisor: Default::default(),
            firecracker_bin: None,
            firecracker_version: None,
            cloud_hypervisor_version: None,
            balloon_mib: None,
            balloon_free_page_reporting: false,
            drive_queues: None,
            page_reporting_order: None,
            parked_gpus: 0,
            guest: Default::default(),
            health_port: None,
            firmware: None,
            host_kernel: None,
            host_cpu: None,
        }
    }

    /// The synthesized RunArgs must carry the recorded boot-plan metadata:
    /// kernel profile (a btrfs disk needs a btrfs kernel), image mode + device
    /// (overlay layers live on a separate read-only disk), and the USER env
    /// (fc-agent maps the rootless username from it — without it a --user clone
    /// would diverge from the captured passwd entry).
    #[test]
    fn run_args_from_metadata_carries_boot_plan_fields() {
        let meta = metadata_fixture();
        let args = run_args_from_snapshot_metadata(
            &meta,
            &[],
            "clone".to_string(),
            2,
            1024,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(args.kernel_profile.as_deref(), Some("btrfs"));
        assert_eq!(args.image_mode, Some(crate::cli::ImageMode::Overlay));
        assert_eq!(
            args.image_disk_override.as_deref(),
            Some(std::path::Path::new("/cache/img.storage-v2.img"))
        );
        assert_eq!(args.env, vec!["USER=ubuntu".to_string()]);
        assert_eq!(args.user.as_deref(), Some("1000:1000"));

        // The drives get the source's queues, no more than the boot has vCPUs, and one where
        // the snapshot records none, as every snapshot from before the option.
        let queues = |recorded, cpu| {
            let mut meta = meta.clone();
            meta.drive_queues = recorded;
            run_args_from_snapshot_metadata(
                &meta,
                &[],
                "clone".to_string(),
                cpu,
                1024,
                None,
                false,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .drive_queues
        };
        assert_eq!(queues(Some(8), 8), Some(8));
        assert_eq!(queues(Some(8), 2), Some(2));
        assert_eq!(queues(None, 8), Some(1));

        // Without a recorded user there must be no USER env.
        let mut meta2 = meta.clone();
        meta2.user = None;
        meta2.username = None;
        let args2 = run_args_from_snapshot_metadata(
            &meta2,
            &[],
            "c".to_string(),
            1,
            512,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert!(args2.env.is_empty());

        // The source's --dns survives into a cold boot; a resolver the source
        // took from its host does not, so the cold boot gives the guest this
        // host's, as a restore does.
        let mut meta_dns = meta.clone();
        meta_dns.network_config.dns_server = Some("192.0.2.53".to_string());
        let synth = |meta: &crate::storage::SnapshotMetadata| {
            run_args_from_snapshot_metadata(
                meta,
                &[],
                "c".to_string(),
                1,
                512,
                None,
                false,
                None,
                None,
                None,
                None,
                None,
                None,
            )
        };
        assert_eq!(synth(&meta_dns).dns, None);
        meta_dns.dns_override = Some(Some("192.0.2.53".to_string()));
        assert_eq!(synth(&meta_dns).dns.as_deref(), Some("192.0.2.53"));

        // The clone's own port mappings come back out of the specs written here,
        // host address included: a disk-only clone sets its network up from them.
        let own = [
            crate::network::PortMapping::parse("[::]:80:80").unwrap(),
            crate::network::PortMapping::parse("127.0.0.1:5300:53/udp").unwrap(),
        ];
        let args_own = run_args_from_snapshot_metadata(
            &meta,
            &own,
            "c".to_string(),
            1,
            512,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            args_own.publish,
            vec![
                "[::]:80:80/tcp".to_string(),
                "127.0.0.1:5300:53/udp".to_string()
            ]
        );

        // Recorded NFS shares must survive into the cold-boot RunArgs (a
        // disk-only clone of an NFS VM used to silently lose its shares).
        let mut meta3 = meta.clone();
        meta3.nfs_shares = vec![
            crate::state::types::NfsShare {
                host_path: "/srv/data".to_string(),
                mount_path: "/mydata".to_string(),
                read_only: true,
            },
            crate::state::types::NfsShare {
                host_path: "/srv/rw".to_string(),
                mount_path: "/rw".to_string(),
                read_only: false,
            },
        ];
        let args3 = run_args_from_snapshot_metadata(
            &meta3,
            &[],
            "c".to_string(),
            1,
            512,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            args3.nfs,
            vec![
                "/srv/data:/mydata:ro".to_string(),
                "/srv/rw:/rw".to_string()
            ]
        );
    }

    /// The synthesized cold-boot RunArgs must launch under the SAME backend that created
    /// the snapshot — a CH disk-only/reboot clone launched under Firecracker would mis-boot
    /// (and fail outright on a CH-only host). Regression for the hard-coded Firecracker.
    #[test]
    fn run_args_from_metadata_propagates_backend() {
        let mut base = metadata_fixture();
        base.image = "localhost/app:latest".to_string();
        base.vcpu = 1;
        base.memory_mib = 512;
        base.username = None;
        base.user = None;
        base.kernel_profile = None;
        base.image_mode = None;
        base.image_disk_path = None;
        base.hypervisor = crate::hypervisor::Backend::CloudHypervisor;
        let args = run_args_from_snapshot_metadata(
            &base,
            &[],
            "c".to_string(),
            1,
            512,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            args.hypervisor,
            crate::cli::args::Hypervisor::CloudHypervisor
        );

        let mut fc = base.clone();
        fc.hypervisor = crate::hypervisor::Backend::Firecracker;
        let args_fc = run_args_from_snapshot_metadata(
            &fc,
            &[],
            "c".to_string(),
            1,
            512,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            args_fc.hypervisor,
            crate::cli::args::Hypervisor::Firecracker
        );
    }

    /// A cold boot attaches a balloon device only when its RunArgs name a target.
    /// The synthesized args said None whatever the source VM had, so a disk-only
    /// clone and a rebooted clone of a --balloon VM had no balloon device (#1052).
    #[test]
    fn run_args_from_metadata_carry_the_balloon() {
        let meta: crate::storage::SnapshotMetadata = serde_json::from_str(
            r#"{
                "image": "x", "vcpu": 1, "memory_mib": 1024, "page_reporting_order": 2,
                "network_config": { "tap_device": "t", "guest_mac": "AA:BB:CC:DD:EE:FF" }
            }"#,
        )
        .unwrap();
        use crate::firecracker::BalloonDevice;
        let device = |free_page_reporting| {
            Some(BalloonDevice {
                target_mib: 512,
                free_page_reporting,
            })
        };
        for (balloon, target, reporting) in [
            (device(true), Some(512), true),
            (device(false), Some(512), false),
            (None, None, false),
        ] {
            let args = run_args_from_snapshot_metadata(
                &meta,
                &[],
                "c".to_string(),
                1,
                1024,
                balloon,
                false,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            assert_eq!(args.balloon, target, "{balloon:?}");
            assert_eq!(args.free_page_reporting, reporting, "{balloon:?}");
            let kib = reporting.then_some(16);
            assert_eq!(args.free_page_reporting_kib, kib, "{balloon:?}");
        }
    }

    fn published(specs: &[&str]) -> Vec<crate::network::PortMapping> {
        specs
            .iter()
            .map(|spec| crate::network::PortMapping::parse(spec).unwrap())
            .collect()
    }

    fn requested(specs: &[&str]) -> Vec<String> {
        specs.iter().map(|spec| spec.to_string()).collect()
    }

    /// A rootless snapshot that published `specs`.
    /// The guest shows the clients of such a port to its programs as local ones.
    #[test]
    fn a_loopback_port_is_not_restored_to_a_proxy() {
        let restore = |spec: &str, proxy: &[&str]| {
            let mut args = snapshot_runtime_args_without_overrides();
            args.proxy = proxy.iter().map(|proxy| proxy.to_string()).collect();
            let mut meta = publishing(&[spec]);
            meta.network_mode = FcNetworkMode::Rootless;
            crate::commands::proxy::apply_to_restore(&mut args, &mut meta)
        };
        restore("8080:80", &["proxy:7443"]).unwrap();
        restore("8080:80/loopback", &[]).unwrap();
        let refused = restore("8080:80/loopback", &["proxy:7443"]).unwrap_err();
        assert!(refused.to_string().contains("/loopback"), "{refused}");

        let mut args = snapshot_runtime_args_without_overrides();
        args.proxy = vec!["proxy:7443".to_string()];
        let mut meta = publishing(&[]);
        meta.network_mode = FcNetworkMode::Rootless;
        meta.forward_localhost = vec![9099];
        let refused = crate::commands::proxy::apply_to_restore(&mut args, &mut meta).unwrap_err();
        assert!(
            refused.to_string().contains("--forward-localhost"),
            "{refused}"
        );
    }

    fn publishing(specs: &[&str]) -> crate::storage::SnapshotMetadata {
        let mut meta = metadata_fixture();
        meta.port_mappings = published(specs);
        meta
    }

    fn volume(
        host: &std::path::Path,
        guest: &str,
        read_only: bool,
        port: u32,
    ) -> crate::storage::snapshot::SnapshotVolumeConfig {
        crate::storage::snapshot::SnapshotVolumeConfig {
            host_path: host.to_path_buf(),
            guest_path: guest.to_string(),
            read_only,
            vsock_port: port,
            portable: true,
        }
    }

    /// A moved read-only volume whose new directory lacks a file the snapshot's guest holds
    /// (a path in the volume's inode table) is found before anything starts: a restore
    /// would serve EIO for that inode. A volume that is not moved, or a directory that holds
    /// the whole tree, finds nothing (#2239).
    #[test]
    fn a_moved_volume_whose_directory_lacks_a_held_path_is_found() {
        let snap = tempfile::tempdir().unwrap();
        let recorded = tempfile::tempdir().unwrap();
        let here = tempfile::tempdir().unwrap();
        std::fs::write(
            snap.path().join(crate::volume::inode_table_file_name(5000)),
            r#"{"handle_base":3,"paths":{"1":"","77":"sub/held","78":"kept"},"gone":{"79":"old"}}"#,
        )
        .unwrap();
        std::fs::write(here.path().join("kept"), "").unwrap();
        let snapshot = vec![
            volume(recorded.path(), "/var/creds", true, 5000),
            volume(recorded.path(), "/data", false, 5001),
        ];
        let moved = format!("{}:/var/creds:ro", here.path().display());
        assert_eq!(
            moved_volumes_missing_paths(&snapshot, &requested(&[moved.as_str()]), snap.path()),
            [("/var/creds".to_string(), "sub/held".to_string())]
        );
        assert!(moved_volumes_missing_paths(&snapshot, &[], snap.path()).is_empty());
        let unmoved = format!("{}:/var/creds:ro", recorded.path().display());
        assert!(
            moved_volumes_missing_paths(&snapshot, &requested(&[unmoved.as_str()]), snap.path())
                .is_empty(),
            "a volume served from the directory the snapshot recorded is not moved"
        );
        std::fs::create_dir(here.path().join("sub")).unwrap();
        std::fs::write(here.path().join("sub/held"), "").unwrap();
        assert!(
            moved_volumes_missing_paths(&snapshot, &requested(&[moved.as_str()]), snap.path())
                .is_empty()
        );
    }

    /// The two restores that move a read-only volume check its directory before they start
    /// anything: `snapshot run --map` refuses, between choosing the volumes and choosing the
    /// ports, and a pre-start cache hit checks before it restores, so it can boot cold
    /// instead (#2239).
    #[test]
    fn moved_volumes_are_checked_before_anything_starts() {
        let source = include_str!("snapshot.rs");
        let body = &source[source.find("async fn cmd_snapshot_run_inner(").unwrap()..];
        let check = body
            .find("moved_volumes_missing_paths(")
            .expect("snapshot run does not check a moved volume's directory");
        assert!(body.find("clone_volumes(").unwrap() < check);
        assert!(check < body.find("clone_port_mappings(").unwrap());

        let podman = include_str!("podman/mod.rs");
        let hit = podman
            .find("\"Pre-start snapshot hit! Restoring from cached snapshot\"")
            .unwrap();
        let branch = &podman[..hit];
        let branch = &branch[branch.rfind("if restores_pre_start(").unwrap()..];
        assert!(
            branch.contains("moved_volumes_missing_paths("),
            "a pre-start hit does not check its moved volumes before it restores"
        );
    }

    /// Without --map a clone serves the snapshot's host directories. With it, a requested
    /// directory replaces only the host side of the snapshot's mapping of that guest path.
    #[test]
    fn a_clone_serves_the_snapshots_directories_or_the_requested_host_side() {
        let recorded = tempfile::tempdir().unwrap();
        let here = tempfile::tempdir().unwrap();
        let snapshot = vec![
            volume(recorded.path(), "/var/creds", true, 5000),
            volume(recorded.path(), "/data", false, 5001),
        ];
        assert_eq!(clone_volumes(&snapshot, &[]).unwrap(), snapshot);

        let spec = format!("{}:/var/creds:ro", here.path().display());
        let chosen = clone_volumes(&snapshot, &requested(&[spec.as_str()])).unwrap();
        assert_eq!(
            chosen[0],
            volume(here.path(), "/var/creds", true, 5000),
            "only the host side moves"
        );
        assert_eq!(
            chosen[1], snapshot[1],
            "an unnamed mapping keeps the snapshot's directory"
        );
    }

    /// A restore whose NFS renewal failed is visible on the host: the guest reports it in its
    /// ACK telemetry, and the host warns (#1737).
    #[test]
    fn a_failed_nfs_renewal_in_the_ack_is_seen() {
        assert!(guest_nfs_renew_failed(Some(
            r#"{"nfs_ms":10.0,"nfs_renew_failed":true}"#
        )));
        assert!(!guest_nfs_renew_failed(Some(
            r#"{"nfs_renew_failed":false}"#
        )));
        assert!(!guest_nfs_renew_failed(Some(r#"{"nfs_ms":1.0}"#)));
        assert!(!guest_nfs_renew_failed(None));
    }

    /// --map cannot add a mount, change one's read-only flag, move a read-write map, or
    /// name one twice.
    #[test]
    fn a_map_the_snapshot_cannot_serve_is_refused() {
        let recorded = tempfile::tempdir().unwrap();
        let here = tempfile::tempdir().unwrap();
        let snapshot = vec![volume(recorded.path(), "/var/creds", true, 5000)];
        let h = here.path().display();
        let unknown =
            clone_volumes(&snapshot, &requested(&[&format!("{h}:/elsewhere:ro")])).unwrap_err();
        assert!(
            format!("{unknown:#}").contains("did not map /elsewhere (it mapped /var/creds)"),
            "{unknown:#}"
        );
        let flag = clone_volumes(&snapshot, &requested(&[&format!("{h}:/var/creds")])).unwrap_err();
        assert!(format!("{flag:#}").contains("read-only"), "{flag:#}");
        let writable = vec![volume(recorded.path(), "/data", false, 5001)];
        for spec in [format!("{h}:/data"), format!("{h}:/data:ro")] {
            let rw = clone_volumes(&writable, &requested(&[&spec])).unwrap_err();
            assert!(
                format!("{rw:#}").contains("only a read-only map can be moved"),
                "{spec}: {rw:#}"
            );
        }
        let twice = clone_volumes(
            &snapshot,
            &requested(&[&format!("{h}:/var/creds:ro"), &format!("{h}:/var/creds:ro")]),
        )
        .unwrap_err();
        assert!(format!("{twice:#}").contains("given twice"), "{twice:#}");
        let missing =
            clone_volumes(&snapshot, &requested(&["/no/such/dir:/var/creds:ro"])).unwrap_err();
        assert!(
            format!("{missing:#}").contains("does not exist"),
            "{missing:#}"
        );
    }

    /// Without --publish a clone has the snapshot's mappings. With it the clone has the
    /// requested ones and nothing else, on the host addresses and ports they name.
    #[test]
    fn a_clone_inherits_the_snapshots_mappings_or_uses_exactly_the_requested_ones() {
        let snapshot = publishing(&["127.0.0.1:8080:80", "8443:443", "5300:53/udp"]);
        assert_eq!(
            clone_port_mappings(&snapshot, &[], false).unwrap(),
            snapshot.port_mappings
        );
        assert!(clone_port_mappings(&publishing(&[]), &[], false)
            .unwrap()
            .is_empty());

        // Guest port 80 twice on different host sockets, 53/udp moved, 443 dropped.
        let chosen = clone_port_mappings(
            &snapshot,
            &requested(&["[::]:80:80", "127.0.0.1:8081:80/tcp", "53:53/udp"]),
            false,
        )
        .unwrap();
        assert_eq!(
            chosen,
            published(&["[::]:80:80", "127.0.0.1:8081:80", "53:53/udp"])
        );
    }

    /// A guest restored from memory has the TCP ports published when it booted, so its
    /// clone cannot publish another TCP guest port, the same port under TCP included.
    #[test]
    fn a_clone_cannot_publish_a_guest_port_the_snapshot_did_not() {
        let snapshot = publishing(&["8080:80", "8443:443", "5300:53/udp"]);
        let refusal = |specs: &[&str]| {
            clone_port_mappings(&snapshot, &requested(specs), false)
                .expect_err("must be refused")
                .to_string()
        };

        let error = refusal(&["8080:80", "9090:81"]);
        assert!(
            error.contains("9090:81") && error.contains("guest port 81/tcp"),
            "{error}"
        );
        assert!(error.contains("53/udp, 80/tcp, 443/tcp"), "{error}");

        // The same port number as a UDP port the snapshot published, under TCP.
        let error = refusal(&["5300:53"]);
        assert!(error.contains("guest port 53/tcp"), "{error}");

        // A spec that does not parse is reported by name.
        let error = refusal(&["[::]:80"]);
        assert!(error.contains("[::]:80"), "{error}");

        // One host address and port cannot go to two guest ports.
        let error = refusal(&["8080:80", "8080:443"]);
        assert!(
            error.contains("8080:80/tcp") && error.contains("8080:443/tcp"),
            "{error}"
        );

        // A snapshot that published nothing has nothing a clone could publish.
        let error = clone_port_mappings(&publishing(&[]), &requested(&["8080:80"]), false)
            .expect_err("must be refused")
            .to_string();
        assert!(error.contains("published no ports"), "{error}");
    }

    /// Two cases need no guest-side setup and may add a guest port (#1025): a UDP
    /// mapping, and any mapping of a clone of a disk-only snapshot, which cold-boots and
    /// sets up its own list. A TCP port of a memory clone still must be the snapshot's.
    #[test]
    fn a_udp_port_or_a_cold_booted_clone_may_add_a_guest_port() {
        let snapshot = publishing(&["8080:80"]);
        assert_eq!(
            clone_port_mappings(&snapshot, &requested(&["8080:80", "5300:53/udp"]), false).unwrap(),
            published(&["8080:80", "5300:53/udp"])
        );
        assert_eq!(
            clone_port_mappings(&snapshot, &requested(&["9090:81", "8080:80/udp"]), true).unwrap(),
            published(&["9090:81", "8080:80/udp"])
        );
        assert!(clone_port_mappings(&snapshot, &requested(&["9090:81"]), false).is_err());
    }

    /// A memory clone keeps how its guest set a port up: a loopback-client port stays
    /// one, on any loopback host address, and a plain port stays plain (#1034).
    #[test]
    fn a_memory_clone_keeps_a_ports_loopback_client_setup() {
        let snapshot = publishing(&["8097:80/loopback", "8443:443"]);
        assert_eq!(
            clone_port_mappings(
                &snapshot,
                &requested(&["127.0.0.2:9097:80/loopback"]),
                false
            )
            .unwrap(),
            published(&["127.0.0.2:9097:80/loopback"])
        );
        let error = clone_port_mappings(&snapshot, &requested(&["9097:80"]), false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("80/tcp/loopback"), "{error}");
        assert!(clone_port_mappings(&snapshot, &requested(&["9443:443/loopback"]), false).is_err());
    }

    /// `--publish none` publishes nothing, whatever the snapshot published, and is
    /// refused beside any other spec (#1024).
    #[test]
    fn publish_none_publishes_nothing_and_stands_alone() {
        let snapshot = publishing(&["[::]:80:80", "5300:53/udp"]);
        assert!(clone_port_mappings(&snapshot, &requested(&["none"]), false)
            .unwrap()
            .is_empty());
        assert!(
            clone_port_mappings(&publishing(&[]), &requested(&["none"]), false)
                .unwrap()
                .is_empty()
        );
        for specs in [
            &["none", "8080:80"][..],
            &["8080:80", "none"][..],
            &["none", "none"][..],
        ] {
            let error = clone_port_mappings(&snapshot, &requested(specs), false)
                .expect_err("none stands alone")
                .to_string();
            assert!(
                error.contains("--publish none") && error.contains(&specs.join(",")),
                "{specs:?}: {error}"
            );
        }
    }

    /// A snapshot of a clone records the guest's published ports, not the clone's host
    /// mappings (#1025): a clone that publishes nothing, snapshotted, still lets that
    /// snapshot's clones publish the guest ports the guest set up at boot.
    #[test]
    fn a_snapshot_of_a_clone_that_publishes_none_keeps_the_guests_ports() {
        let snapshot = publishing(&["8080:80", "8443:443"]);
        // The clone's state as cmd_snapshot_run records it.
        let mut clone = crate::state::VmState::new("vm-clone".into(), "img".into(), 2, 1024);
        clone.config.port_mappings =
            clone_port_mappings(&snapshot, &requested(&["none"]), false).unwrap();
        clone.config.published_guest_ports = Some(snapshot.guest_ports());
        clone.config.source_vsock_socket_path =
            Some(std::path::PathBuf::from("/runtime/vm-clone/vsock.sock"));
        let next = super::super::common::build_snapshot_config(
            &clone,
            "next",
            crate::storage::SnapshotType::User,
            Path::new("/snapshots/next"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        assert!(next.metadata.port_mappings.is_empty());
        assert_eq!(
            next.metadata.guest_ports(),
            crate::network::GuestPort::of(&published(&["1:80", "1:443"]))
        );
        assert_eq!(
            clone_port_mappings(&next.metadata, &requested(&["9090:80"]), false).unwrap(),
            published(&["9090:80"])
        );
        // The recorded set survives the round trip through config.json.
        let reread: crate::storage::SnapshotMetadata =
            serde_json::from_value(serde_json::to_value(&next.metadata).unwrap()).unwrap();
        assert_eq!(reread.guest_ports(), next.metadata.guest_ports());
    }

    /// A snapshot or a VM state written before the guest ports were recorded reads them
    /// from its port mappings.
    #[test]
    fn a_record_without_guest_ports_reads_them_from_its_mappings() {
        let meta = publishing(&["8080:80", "[::]:80:80", "5300:53/udp"]);
        let mut json = serde_json::to_value(&meta).unwrap();
        json.as_object_mut()
            .unwrap()
            .remove("published_guest_ports");
        let old: crate::storage::SnapshotMetadata = serde_json::from_value(json).unwrap();
        assert_eq!(old.published_guest_ports, None);
        assert_eq!(
            old.guest_ports()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["53/udp", "80/tcp"]
        );

        let mut state = crate::state::VmState::new("vm-old".into(), "img".into(), 2, 1024);
        state.config.port_mappings = published(&["8443:443"]);
        let mut json = serde_json::to_value(&state).unwrap();
        json["config"]
            .as_object_mut()
            .unwrap()
            .remove("published_guest_ports");
        let old: crate::state::VmState = serde_json::from_value(json).unwrap();
        assert_eq!(
            old.config.guest_ports(),
            crate::network::GuestPort::of(&published(&["8443:443"]))
        );
    }

    /// Where each VM's guest set comes from: a cold boot's and a rebooted clone's own
    /// mappings, a memory clone's snapshot, and a snapshot's VM state.
    #[test]
    fn every_vm_records_the_guest_ports_its_guest_set_up() {
        // Compared without whitespace, so formatting does not decide the result.
        let flat = |source: &str| -> String { source.split_whitespace().collect() };
        let snapshot_rs = include_str!("snapshot.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let run = &snapshot_rs[snapshot_rs
            .find("async fn cmd_snapshot_run_inner(")
            .unwrap()..];
        let run = flat(&run[..run.find("\n}\n").unwrap()]);
        for (needle, what) in [
            (
                "vm_state.config.published_guest_ports = Some(snapshot_config.metadata.guest_ports());",
                "a memory clone does not record its snapshot's guest ports",
            ),
            (
                "state.config.published_guest_ports = Some(rebooted_ports.clone());",
                "a rebooted clone does not record the guest ports of its own mappings",
            ),
        ] {
            assert!(run.contains(&flat(needle)), "{what}");
        }
        assert!(
            flat(include_str!("podman/mod.rs")).contains(&flat(
                "vm_state.config.published_guest_ports = Some(crate::network::GuestPort::of(&port_mappings));"
            )),
            "a cold boot does not record the guest ports of its mappings"
        );
        assert!(
            flat(include_str!("common.rs")).contains(&flat(
                "published_guest_ports: Some(vm_state.config.guest_ports()),"
            )),
            "a snapshot does not record its VM's guest ports"
        );
    }

    /// A clone's --publish is checked under the snapshot's network mode, before anything
    /// of the clone exists (#1039): a wildcard beside a specific address on one port is
    /// refused where both cannot be bound.
    #[test]
    fn a_clone_refuses_publish_mappings_that_cannot_both_bind_in_its_mode() {
        use crate::firecracker::FcNetworkMode;
        let mut meta = metadata_fixture();
        meta.port_mappings = published(&["8080:80", "8443:443"]);
        let overlapping = requested(&["[::]:8080:80", "127.0.0.1:8080:443"]);
        meta.network_mode = FcNetworkMode::Rootless;
        clone_port_mappings(&meta, &overlapping, false).unwrap();
        meta.network_mode = FcNetworkMode::Routed;
        let error = clone_port_mappings(&meta, &overlapping, false)
            .expect_err("routed's [::] holds the IPv4 port")
            .to_string();
        assert!(
            error.contains("[::]:8080:80/tcp and 127.0.0.1:8080:443/tcp"),
            "{error}"
        );
        // Bridged listens on the veth address whatever HOSTIP says.
        meta.network_mode = FcNetworkMode::Bridged;
        let error = clone_port_mappings(
            &meta,
            &requested(&["127.0.0.1:8080:80", "127.0.0.2:8080:443"]),
            false,
        )
        .expect_err("one veth address and port")
        .to_string();
        assert!(error.contains("veth address"), "{error}");
        // A snapshot whose own mappings collide is refused for a clone that inherits them.
        meta.network_mode = FcNetworkMode::Rootless;
        meta.port_mappings = published(&["0.0.0.0:8080:80", "8080:443"]);
        let error = clone_port_mappings(&meta, &[], false)
            .expect_err("0.0.0.0 holds the clone's loopback address")
            .to_string();
        assert!(
            error.contains("0.0.0.0:8080:80/tcp and 8080:443/tcp"),
            "{error}"
        );
    }

    /// A disk that is whole by the time the guest answers went through the page cache as well, and
    /// the locks that keep a disk and its table together are given back after the restore.
    #[test]
    fn a_clones_arriving_disks_are_found_before_it_runs() {
        let source = include_str!("snapshot.rs");
        let body = &source[source.find("async fn cmd_snapshot_run_inner(").unwrap()..];
        let at = |text: &str| body.find(text).unwrap_or_else(|| panic!("no {text}"));
        let found = at("arriving_disks_of(");
        assert!(at("lock_incomplete_image_disk(") < found);
        assert!(found < at("super::common::restore_from_snapshot("));
        assert!(at("drop(image_disk_lock)") < at("drop_from_cache("));
        let holds = &source[source.find("async fn snapshot_to_hold(").unwrap()..];
        let holds = &holds[..holds.find("cancel.cancelled().await").unwrap()];
        let at = |text: &str| {
            holds
                .find(text)
                .unwrap_or_else(|| panic!("no {text} in hold"))
        };
        assert!(at("lock_incomplete_image_disk") < at("arriving_disks_of("));
        assert!(at("arriving_disks_of(") < at("drop_from_cache("));
    }

    /// While a tag is replaced, its config and its list of memory can be of two generations.
    #[tokio::test]
    async fn a_hold_reads_no_snapshot_that_is_being_replaced() {
        let root = tempfile::tempdir().unwrap();
        let snapshots = root.path().to_path_buf();
        let replaces =
            crate::commands::common::acquire_snapshot_dir_lock(&snapshots.join("base"), true)
                .await
                .unwrap();
        let early = tokio::time::timeout(
            Duration::from_millis(500),
            snapshot_to_hold(snapshots.clone(), "base", Some(Path::new("/from"))),
        )
        .await;
        assert!(early.is_err(), "read beside the writer: {early:?}");
        drop(replaces);
        // Only the lock kept it: there is no such snapshot.
        let error = snapshot_to_hold(snapshots, "base", Some(Path::new("/from")))
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("loading snapshot configuration"),
            "{error:#}"
        );
    }

    /// Whoever writes the snapshot may keep its lock for minutes, or forever when it hangs.
    #[tokio::test]
    async fn a_hold_that_waits_for_the_snapshots_lock_can_be_stopped() {
        let root = tempfile::tempdir().unwrap();
        let snapshots = root.path().to_path_buf();
        let _writer =
            crate::commands::common::acquire_snapshot_dir_lock(&snapshots.join("base"), true)
                .await
                .unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            stop.cancel();
        });
        let ends = async {
            for from in [None, Some(Path::new("/from"))] {
                let to_hold = snapshot_to_hold(snapshots.clone(), "base", from);
                assert!(unless_cancelled(&cancel, to_hold).await.unwrap().is_none());
            }
        };
        tokio::time::timeout(Duration::from_secs(10), ends)
            .await
            .expect("the hold waits on after it was told to stop");

        // Both ways to hold a snapshot wait for its lock that way.
        let source = include_str!("snapshot.rs");
        let hold = &source[source.find("async fn hold_until(").unwrap()..];
        let hold = &hold[..hold.find("cancel.cancelled().await").unwrap()];
        let waits = &hold[hold.find("snapshot_to_hold(").unwrap()..];
        let end = waits.find("unless_cancelled(cancel, to_hold)").unwrap();
        assert!(!waits[..end].contains(".await"));
    }

    /// A snapshot `base` of 1 MiB of memory, as files that say nothing.
    fn a_snapshot(snapshots: &Path) -> crate::storage::SnapshotConfig {
        let dir = snapshots.join("base");
        std::fs::create_dir_all(dir.join("disk")).unwrap();
        let config: crate::storage::SnapshotConfig = serde_json::from_value(serde_json::json!({
            "name": "base",
            "vm_id": "vm",
            "generation_id": uuid::Uuid::new_v4(),
            "network_boundary_version":
                crate::storage::snapshot::SNAPSHOT_NETWORK_BOUNDARY_VERSION,
            "container_start_version": crate::storage::snapshot::SNAPSHOT_CONTAINER_START_VERSION,
            "guest_protocols": crate::guest_protocols::ours(),
            "source_vsock_socket_path": "/source/vsock.sock",
            "memory_path": dir.join("memory.bin"),
            "vmstate_path": dir.join("vmstate.bin"),
            "disk_path": dir.join("disk/disk.raw"),
            "created_at": "2026-12-20T00:00:00Z",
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
        .unwrap();
        std::fs::write(
            dir.join("config.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        std::fs::write(&config.vmstate_path, "state").unwrap();
        std::fs::write(&config.memory_path, vec![1; 1 << 20]).unwrap();
        std::fs::write(&config.disk_path, vec![1; 1 << 20]).unwrap();
        config
    }

    /// A tag can be replaced once the hold has its memory. A list with the wrong generation's identity
    /// is refused by each VM, and keeps every later hold from making one.
    #[tokio::test]
    async fn a_hold_lists_no_pages_of_a_snapshot_that_replaced_its_own() {
        let root = tempfile::tempdir().unwrap();
        let snapshots = root.path().to_path_buf();
        let config = a_snapshot(&snapshots);
        let list = snapshots
            .join("base")
            .join(crate::storage::prefault_list::FILE);
        let lists = |of| {
            let written = Some("0 65536\n".to_string());
            list_written_pages(snapshots.clone(), "base", of, 1 << 20, written)
        };
        lists(uuid::Uuid::new_v4()).await.unwrap();
        assert!(!list.exists(), "a list in another generation");

        let dir = snapshots.join("base");
        let replaces = crate::commands::common::acquire_snapshot_dir_lock(&dir, true);
        let replaces = replaces.await.unwrap();
        let early = tokio::time::timeout(Duration::from_millis(500), lists(config.generation_id));
        assert!(early.await.is_err(), "listed beside the writer");
        drop(replaces);
        lists(config.generation_id).await.unwrap();
        assert!(list.exists());
    }

    /// A snapshot on this host comes with no write set: the hold reads the one beside its memory.
    #[tokio::test]
    async fn a_hold_reads_the_write_set_of_a_snapshot_on_this_host() {
        let root = tempfile::tempdir().unwrap();
        let snapshots = root.path().to_path_buf();
        let config = a_snapshot(&snapshots);
        let dir = snapshots.join("base");
        let set = crate::storage::write_set::Target::at_restore(
            &dir,
            &config.memory_path,
            &dir.join("config.json"),
        )
        .unwrap();
        std::fs::write(set.provisional(), "0 65536\n").unwrap();
        list_written_pages(snapshots, "base", config.generation_id, 1 << 20, None)
            .await
            .unwrap();
        let list = dir.join(crate::storage::prefault_list::FILE);
        assert!(list.exists(), "the snapshot's write set was not read");
    }

    /// A list that was made from the set a create or a pack gave the snapshot is replaced once a
    /// VM of the snapshot has recorded its own set: the first lists far more than VMs write.
    #[tokio::test]
    async fn a_hold_replaces_a_provisional_list_once_a_set_is_recorded() {
        // The set is beside the memory, or came with the snapshot's manifest.
        for came_with in [None, Some("0 65536\n".to_string())] {
            let root = tempfile::tempdir().unwrap();
            let snapshots = root.path().to_path_buf();
            let config = a_snapshot(&snapshots);
            let dir = snapshots.join("base");
            let set = crate::storage::write_set::Target::at_restore(
                &dir,
                &config.memory_path,
                &dir.join("config.json"),
            )
            .unwrap();
            if came_with.is_none() {
                std::fs::write(set.provisional(), "0 65536\n").unwrap();
            }
            let holds = |written| {
                let snapshots = snapshots.clone();
                list_written_pages(snapshots, "base", config.generation_id, 1 << 20, written)
            };
            let list = dir.join(crate::storage::prefault_list::FILE);
            holds(came_with.clone()).await.unwrap();
            let listed = || crate::storage::prefault_list::pages(&list).unwrap();
            assert_eq!(listed(), [(0, 65536)]);

            std::fs::write(set.sidecar(), "0 4096\n").unwrap();
            holds(came_with).await.unwrap();
            assert_eq!(listed(), [(0, 4096)], "the provisional list stayed");
        }
    }

    /// `snapshot prefault-list` puts its list in place of the one that is there.
    #[tokio::test]
    async fn a_hold_keeps_a_recorded_list_when_a_set_is_recorded() {
        let root = tempfile::tempdir().unwrap();
        let snapshots = root.path().to_path_buf();
        let config = a_snapshot(&snapshots);
        let dir = snapshots.join("base");
        let set = crate::storage::write_set::Target::at_restore(
            &dir,
            &config.memory_path,
            &dir.join("config.json"),
        )
        .unwrap();
        std::fs::write(set.provisional(), "0 65536\n").unwrap();
        let holds = || {
            let snapshots = snapshots.clone();
            list_written_pages(snapshots, "base", config.generation_id, 1 << 20, None)
        };
        holds().await.unwrap();

        let recorded = crate::storage::prefault_list::list_of(&[(65536, 4096)]);
        std::fs::write(dir.join("new"), &recorded).unwrap();
        let list = dir.join(crate::storage::prefault_list::FILE);
        std::fs::rename(dir.join("new"), &list).unwrap();
        std::fs::write(set.sidecar(), "0 4096\n").unwrap();
        holds().await.unwrap();
        assert_eq!(std::fs::read(&list).unwrap(), recorded, "it was replaced");
    }

    #[tokio::test]
    async fn a_hold_says_when_its_snapshot_has_no_write_set() {
        let root = tempfile::tempdir().unwrap();
        let snapshots = root.path().to_path_buf();
        let config = a_snapshot(&snapshots);
        let log = snapshots.join("log");
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(std::fs::File::create(&log).unwrap())
            .finish();
        let logged = tracing::subscriber::set_default(subscriber);
        list_written_pages(snapshots, "base", config.generation_id, 1 << 20, None)
            .await
            .unwrap();
        drop(logged);
        let said = std::fs::read_to_string(&log).unwrap();
        assert!(said.contains("no write set"), "nothing was said: {said:?}");
    }

    /// A hold of a snapshot whose memory image is on this host finds the disks that arrive with it,
    /// as a hold of memory that arrives does, and both drop them from the page cache at one place:
    /// a VM may be asked for long after they are whole (#2843).
    #[tokio::test]
    async fn a_hold_of_either_memory_drops_the_snapshots_arriving_disks() {
        use crate::storage::arrival::{table_of, WANTED};
        let root = tempfile::tempdir().unwrap();
        let snapshots = root.path().to_path_buf();
        let config = a_snapshot(&snapshots);
        let table = [(1u32 << 20).to_ne_bytes(), WANTED.to_ne_bytes()].concat();
        std::fs::write(table_of(&config.disk_path), table).unwrap();

        let to_hold = snapshot_to_hold(snapshots, "base", None).await.unwrap();
        assert!(matches!(to_hold.memory, MemoryToHold::Image(_)));
        assert_eq!(
            to_hold.disks.len(),
            1,
            "the hold leaves the arriving root disk in the page cache"
        );

        let source = include_str!("snapshot.rs");
        let hold = &source[source.find("async fn hold_until(").unwrap()..];
        let hold = &hold[..hold.find("cancel.cancelled().await").unwrap()];
        assert_eq!(hold.matches("drop_from_cache(").count(), 1);
        assert!(hold.find("drop_from_cache(disks)").unwrap() < hold.find("match memory").unwrap());
    }

    /// Two creates that ask to consume one parent ask one after the other: the first one's
    /// question takes the lock its VM reads the parent under away for a moment.
    #[tokio::test]
    async fn a_create_asks_for_a_parent_only_while_no_other_does() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(parent.join("memory.bin"), b"memory").unwrap();
        let reader = std::fs::File::open(parent.join("memory.bin")).unwrap();
        reader.try_lock_shared().unwrap();
        let pid = std::process::id();
        let other = crate::commands::common::acquire_snapshot_dir_lock(&parent, true)
            .await
            .unwrap();
        let asked =
            tokio::time::timeout(Duration::from_millis(500), ensure_sole_reader(pid, &parent))
                .await;
        assert!(asked.is_err(), "asked beside another create: {asked:?}");
        drop(other);
        ensure_sole_reader(pid, &parent).await.unwrap();
    }

    /// The probe's memory server marks the new snapshot's memory file in use, which waits for
    /// the create's exclusive proof when the file was the parent's.
    #[test]
    fn a_create_gives_up_its_proof_before_it_probes() {
        let source = include_str!("snapshot.rs");
        let create = &source[source.find("async fn cmd_snapshot_create(").unwrap()..];
        let order = [
            "drop(sole_reader_proof);",
            "drop(_generation_locks);",
            "record_write_set_by_probe(",
        ]
        .map(|step| create.find(step).unwrap_or_else(|| panic!("no {step}")));
        assert!(order.is_sorted(), "{order:?}");
    }

    /// The parent's memory file is taken over from the VM that alone reads it, and not while
    /// another command holds the parent's generation, nor from a clone of a separate serve.
    #[test]
    fn a_parent_is_taken_over_only_when_it_is_the_vms_alone() {
        let root = tempfile::tempdir().unwrap();
        let (parent, file) = (root.path().join("parent"), root.path().join("memory-file"));
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(&file, b"memory").unwrap();
        std::os::unix::fs::symlink(&file, parent.join("memory.bin")).unwrap();
        // This process stands in for the VM's fcvm, which holds the in-use mark.
        let mark = std::fs::File::open(&file).unwrap();
        mark.try_lock_shared().unwrap();
        let mut vm = crate::state::VmState::new("vm".into(), "image".into(), 1, 512);
        vm.pid = Some(std::process::id());

        parent_to_take_over(&vm, Some(&parent), true).unwrap();
        let refused = |vm: &crate::state::VmState, parent, exclusive, why: &str| {
            let error = format!(
                "{:#}",
                parent_to_take_over(vm, parent, exclusive).unwrap_err()
            );
            assert!(error.contains(why), "{error}");
        };
        refused(&vm, None, true, "made from no snapshot");
        refused(&vm, Some(&parent), false, "another command is using");
        vm.config.serve_pid = Some(4242);
        refused(&vm, Some(&parent), true, "a clone of a separate");
        mark.unlock().unwrap();
    }

    /// A clone of a separate `snapshot serve` is refused with the serve's PID, and before the
    /// create waits for the parent's generation lock, which the serve holds for its whole life
    /// (#2723).
    #[test]
    fn a_clone_of_a_separate_serve_is_refused_before_the_parents_lock_is_asked_for() {
        refuse_a_clone_of_a_separate_serve(None, "parent").unwrap();
        let error = format!(
            "{:#}",
            refuse_a_clone_of_a_separate_serve(Some(4242), "parent").unwrap_err()
        );
        assert!(
            error.contains("`snapshot serve` (PID 4242)") && error.contains("'parent'"),
            "{error}"
        );
        assert!(error.contains("FCVM_UFFD_MODE=copy"), "{error}");
        let code = include_str!("snapshot.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let body = &code[code.find("async fn cmd_snapshot_create_and_stop(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("cmd_snapshot_create_and_stop has no `{needle}`"))
        };
        let refused = at("refuse_a_clone_of_a_separate_serve(vm_state.config.serve_pid");
        assert!(refused < at("ensure_sole_reader(") && refused < at("StopOnDrop {"));
    }

    /// `--stop --consume-parent` asks whether the parent can be consumed before it arms the
    /// guard that stops the VM, so a VM whose memory maps a file is refused and left running
    /// (#2722).
    #[test]
    fn a_parent_that_cannot_be_consumed_is_refused_before_the_vm_is_stopped() {
        let code = include_str!("snapshot.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let body = &code[code.find("async fn cmd_snapshot_create_and_stop(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("cmd_snapshot_create_and_stop has no `{needle}`"))
        };
        assert!(at("ensure_vm_parent_can_be_consumed(") < at("StopOnDrop {"));
    }

    /// A warm GPU snapshot that was published while the source did not get its GPUs
    /// back is still recorded as the VM's diff parent before the failure is returned:
    /// the VMM reset its dirty pages against it, so a later diff over the older parent
    /// would miss every page written in between.
    #[test]
    fn a_warm_snapshot_whose_source_recovery_failed_is_recorded_before_the_error() {
        let code = include_str!("snapshot.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let body = &code[code.find("async fn cmd_snapshot_create(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("cmd_snapshot_create has no `{needle}`"))
        };
        assert!(
            !body.contains("Some(published?)"),
            "a failed source recovery returns before the snapshot is recorded"
        );
        let kept = at("gpu_recovery_failure = warm.recovery;");
        let recorded = at("record_diff_parent(&state_manager, &vm_state.vm_id, Some(parent))");
        let returned = at("Some(error) => Err(error),");
        assert!(kept < recorded && recorded < returned);
    }

    #[test]
    fn a_gpu_vm_refuses_a_plain_memory_snapshot_but_not_a_disk_only_or_warm_one() {
        let gpus = vec!["0000:01:00.0".to_string()];
        let err = format!(
            "{:#}",
            ensure_gpu_snapshot_mode(&gpus, false, false).unwrap_err()
        );
        assert!(err.contains("passthrough GPU(s) 0000:01:00.0"), "{err}");
        assert!(err.contains("--gpu-warm"), "{err}");
        assert!(ensure_gpu_snapshot_mode(&gpus, true, false).is_ok());
        assert!(ensure_gpu_snapshot_mode(&gpus, false, true).is_ok());
        assert!(ensure_gpu_snapshot_mode(&[], false, false).is_ok());
        let err = format!(
            "{:#}",
            ensure_gpu_snapshot_mode(&[], false, true).unwrap_err()
        );
        assert!(err.contains("has none attached"), "{err}");
    }

    #[test]
    fn a_warm_gpu_snapshot_restores_only_with_as_many_gpus_as_it_parked() {
        let one = vec!["0000:01:00.0".to_string()];
        assert!(check_parked_gpus(0, &[]).is_ok());
        assert!(check_parked_gpus(0, &one).is_ok());
        assert!(check_parked_gpus(1, &one).is_ok());
        let err = format!("{:#}", check_parked_gpus(1, &[]).unwrap_err());
        assert!(
            err.contains("parked 1 GPU(s)") && err.contains("--gpu"),
            "{err}"
        );
        let two = vec!["0000:01:00.0".to_string(), "0000:02:00.0".to_string()];
        assert!(check_parked_gpus(1, &two).is_err());
    }

    #[test]
    fn a_disk_only_clone_refuses_gpus() {
        let mut args = snapshot_runtime_args_without_overrides();
        args.gpu = vec!["0000:01:00.0".to_string()];
        let err = format!("{:#}", ensure_disk_only_run_supports(&args).unwrap_err());
        assert!(
            err.contains("--gpu is not supported for disk-only clones"),
            "{err}"
        );
    }

    #[test]
    fn ensure_not_disk_only_rejects_disk_only_and_allows_full() {
        // Memory-restore paths must refuse a disk-only tag (no memory image)...
        assert!(ensure_not_disk_only(SnapshotKind::DiskOnly, "snapshot serve").is_err());
        assert!(
            ensure_not_disk_only(SnapshotKind::DiskOnly, "snapshot run --pid/--snapshot").is_err()
        );
        // ...but full snapshots pass through unchanged.
        assert!(ensure_not_disk_only(SnapshotKind::Full, "snapshot serve").is_ok());
    }

    /// `--no-swap` is applied to the VM's cgroup before any VMM starts (`crate::cgroup`),
    /// so a disk-only clone's cold boot honours it like a restore does.
    #[test]
    fn a_disk_only_run_accepts_no_swap() {
        let mut args = snapshot_runtime_args_without_overrides();
        args.no_swap = true;
        assert!(ensure_disk_only_run_supports(&args).is_ok());
    }

    /// A disk-only clone boots, and the boot sets the clock.
    #[test]
    fn a_disk_only_run_refuses_to_hold_the_wall_clock() {
        let mut args = snapshot_runtime_args_without_overrides();
        args.hold_wall_clock = true;
        let message = format!("{:#}", ensure_disk_only_run_supports(&args).unwrap_err());
        assert!(
            message.contains("--hold-wall-clock needs a snapshot with memory"),
            "{message}"
        );
    }

    /// A disk-only snapshot has no memory image to restore: it cold-boots on its
    /// kernel profile's Firecracker, so an explicit binary would be silently dropped.
    #[test]
    fn a_disk_only_run_refuses_an_explicit_firecracker_bin() {
        let mut args = snapshot_runtime_args_without_overrides();
        args.firecracker_bin = Some("/opt/firecracker-under-review".to_string());
        let error = ensure_disk_only_run_supports(&args)
            .expect_err("a disk-only run must refuse --firecracker-bin");
        let message = format!("{error:#}");
        assert!(
            message.contains("--firecracker-bin does not apply")
                && message.contains("cold-boot on the kernel profile's Firecracker"),
            "{message}"
        );
    }

    #[test]
    fn test_volume_state_from_snapshot_rebuilds_specs_and_portable_flag() {
        let volumes = vec![
            SnapshotVolumeConfig {
                host_path: PathBuf::from("/data/shared"),
                guest_path: "/mnt/shared".to_string(),
                read_only: false,
                vsock_port: 5000,
                portable: true,
            },
            SnapshotVolumeConfig {
                host_path: PathBuf::from("/data/config"),
                guest_path: "/etc/app".to_string(),
                read_only: true,
                vsock_port: 5001,
                portable: true,
            },
        ];

        let (specs, portable) = volume_state_from_snapshot(&volumes);
        // Specs must round-trip through the HOST:GUEST[:ro] parser used by `snapshot create`.
        assert_eq!(
            specs,
            vec![
                "/data/shared:/mnt/shared".to_string(),
                "/data/config:/etc/app:ro".to_string(),
            ]
        );
        assert!(portable);

        let parts: Vec<&str> = specs[1].split(':').collect();
        assert_eq!(parts[0], "/data/config");
        assert_eq!(parts[1], "/etc/app");
        assert_eq!(parts.get(2).map(|s| *s == "ro"), Some(true));
    }

    #[test]
    fn test_volume_state_from_snapshot_empty() {
        let (specs, portable) = volume_state_from_snapshot(&[]);
        assert!(specs.is_empty());
        assert!(!portable);
    }

    #[tokio::test]
    async fn test_snapshot_restore_runtime_config_preserves_firecracker_overrides() {
        let args = SnapshotRunArgs {
            pid: None,
            snapshot: Some("snap".to_string()),
            from: None,
            fetch_connections: 64,
            name: Some("clone".to_string()),
            rootless_stack: crate::cli::RootlessStack::Pasta,
            proxy: Vec::new(),
            proxy_tls: None,
            host_loopback_ports: None,
            allow_host_metadata: false,
            exec: None,
            startup_snapshot_base_key: None,
            cpu: None,
            label: vec![],
            mem: None,
            balloon: None,
            firecracker_bin: Some("/opt/firecracker-profile".to_string()),
            firecracker_args: Some("--enable-nv2".to_string()),
            hugepages: None,
            non_blocking_output: false,
            on_restore: None,
            hold_wall_clock: false,
            inherit_recorded_hook: true,
            write_set_probe: false,
            record_write_set: false,
            memory_from: None,
            memory_base: None,
            prefault_map: false,
            record_disk_reads: None,
            guest_thp: None,
            health_check: None,
            prepare: None,
            no_dirty_tracking: false,
            take_cached_disk: false,
            no_swap: false,
            confine: false,
            vsock_dir: None,
            publish: vec![],
            publish_limit_per_source: None,
            map: vec![],
            ipv6_prefix: None,
            ipv6_address: None,
            host_ipv6: None,
            gpu: vec![],
        };

        let (runtime, choice) = snapshot_restore_runtime_config_with(
            &args,
            Some("nested"),
            None,
            |_name| {
                Ok(Some(crate::setup::KernelProfile {
                    firecracker_args: Some("--from-the-profile".to_string()),
                    ..profile_with_a_newer_firecracker()
                }))
            },
            |_profile, _name| async { panic!("an explicit binary must not be resolved") },
        )
        .await
        .unwrap();
        assert_eq!(choice, FirecrackerChoice::Requested);
        assert_eq!(
            runtime.firecracker_bin,
            Some(PathBuf::from("/opt/firecracker-profile"))
        );
        assert_eq!(runtime.firecracker_args, Some("--enable-nv2".to_string()));
    }

    /// `snapshot create` decides whether a restored VM may be snapshotted on the state it
    /// re-reads under the per-VM snapshot lock, once that state is tied to the process it
    /// is about to snapshot, and before anything that reaches the VM's guest or its VMM
    /// (issue 2138). It also refuses before it waits for any lock, and `--stop` refuses
    /// before it arms the guard that stops the VM, so a refused clone is left running.
    ///
    /// RED BEFORE THE FIX: `snapshot create` made no such check.
    #[test]
    fn snapshot_create_refuses_an_unacknowledged_restore_before_it_reaches_the_vm() {
        let source = include_str!("snapshot.rs");
        let function = |name: &str| {
            let body = &source[source.find(name).unwrap_or_else(|| panic!("no {name}"))..];
            &body[..body.find("\n}\n").expect("the function ends")]
        };
        let create = function("async fn cmd_snapshot_create(");
        let at = |what: &str| {
            create
                .find(what)
                .unwrap_or_else(|| panic!("cmd_snapshot_create has no {what}"))
        };
        let early = at("await_restore_acknowledged(");
        assert!(
            early < at("acquire_snapshot_create_generation_locks("),
            "the refusal waits for the snapshot's generation locks"
        );
        let checked = at("ensure_restore_acknowledged(&fresh_state)");
        assert!(
            at("acquire_vm_snapshot_lock_for_create(") < at("validate_snapshot_vm_identity(")
                && at("validate_snapshot_vm_identity(") < checked,
            "the restore is not checked on the state of the locked, identified VM"
        );
        for reaches_the_vm in [
            "create_disk_only_snapshot_core(",
            "capture_remote_inode_tables(",
            "record_diff_parent(",
            "FirecrackerClient::new(",
            "create_snapshot_core(",
            "create_snapshot_ch(",
        ] {
            assert!(
                checked < at(reaches_the_vm),
                "{reaches_the_vm} comes before the restore is checked"
            );
        }

        let stop = function("async fn cmd_snapshot_create_and_stop(");
        let refused = stop
            .find("await_restore_acknowledged(")
            .expect("--stop does not check the restore");
        let armed = stop.find("StopOnDrop {").expect("--stop arms no guard");
        assert!(
            refused < armed,
            "--stop arms the guard that stops the VM before it checks the restore"
        );
    }

    /// The rule a caller of `snapshot run` can follow: once the restored record is printed,
    /// `snapshot create` takes the clone. `snapshot run` records the acknowledgement on the
    /// VM's state after it has the guest's acknowledgement of this restore and before it
    /// prints that record, and a failure to record it fails the restore. A prepare's
    /// disposable VM is not recorded. `lifecycle_ready`, which admits a state from before
    /// the acknowledgement was recorded, is published later still.
    ///
    /// RED BEFORE THE FIX: the only record of the acknowledgement was `lifecycle_ready`,
    /// written after the restored record, the output handshake and the port check, so a
    /// create issued when the record appeared was refused.
    #[test]
    fn the_acknowledgement_is_recorded_before_the_restored_record_is_printed() {
        let source = include_str!("snapshot.rs");
        let body = &source[source
            .find("async fn cmd_snapshot_run_inner(")
            .expect("no cmd_snapshot_run_inner")..];
        let body = &body[..body
            .find("\nasync fn restored_prepare(")
            .expect("restored_prepare no longer follows cmd_snapshot_run_inner")];
        let at = |what: &str| {
            body.find(what)
                .unwrap_or_else(|| panic!("cmd_snapshot_run_inner has no {what}"))
        };
        let waited = at("= wait_for_restore_completion(");
        let recorded = at("publish_restore_acknowledged(&state_manager, &mut vm_state)");
        assert!(
            waited < recorded,
            "the acknowledgement is recorded before it is waited for"
        );
        let printed = at("cloned from snapshot '{snapshot_name}'");
        assert!(
            recorded < printed && recorded < at("&restored_record("),
            "the restored record is printed before the acknowledgement is recorded"
        );
        let guard = &body[waited..recorded];
        assert!(
            guard.contains("Ok(RestoreAck::Acked { guest_phases }) if args.prepare.is_none() =>"),
            "the acknowledgement is recorded for something other than an acknowledged \
             restore that is not a prepare's"
        );
        assert!(
            body[recorded..printed].contains(".map(|()| RestoreAck::Acked { guest_phases })"),
            "a failure to record the acknowledgement does not fail the restore"
        );
        let publications: Vec<usize> = body
            .match_indices("lifecycle_gate.publish(")
            .map(|(at, _)| at)
            .collect();
        assert!(
            !publications.is_empty() && publications.iter().all(|at| *at > recorded),
            "lifecycle readiness is published before the acknowledgement is recorded"
        );
    }

    /// The owner of a restored clone holds the per-VM snapshot lock from before it records
    /// the acknowledgement until it has published the lifecycle or recorded that the
    /// restore failed, so a `snapshot create` asked for when the restored record appears
    /// waits and cannot pause the guest under the owner's output handshake and port check
    /// (a pause longer than the port check's 5 s failed the check and tore down the VM
    /// being saved). The lock is given back before the owner's own snapshots, which take
    /// it themselves, and before the supervise loop; a restore that failed says so in the
    /// state before it gives the lock back.
    ///
    /// RED BEFORE THE FIX: the owner took no lock.
    #[test]
    fn the_owner_holds_the_snapshot_lock_from_the_acknowledgement_to_publication() {
        let source = include_str!("snapshot.rs");
        let body = &source[source
            .find("async fn cmd_snapshot_run_inner(")
            .expect("no cmd_snapshot_run_inner")..];
        let body = &body[..body
            .find("\nasync fn restored_prepare(")
            .expect("restored_prepare no longer follows cmd_snapshot_run_inner")];
        // The code without its comments and its whitespace.
        let code: String = body
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(str::split_whitespace)
            .collect();
        let at = |what: &str| {
            code.find(what)
                .unwrap_or_else(|| panic!("cmd_snapshot_run_inner has no {what}"))
        };
        const RELEASE: &str = "drop(publication_lock.take());";
        const FAILED: &str = "super::common::record_restore_failed(&state_manager,&vm_id).await;";
        let publications: Vec<usize> = code
            .match_indices("lifecycle_gate.publish(")
            .map(|(at, _)| at)
            .collect();
        assert_eq!(
            publications.len(),
            2,
            "a publication site was added or removed"
        );
        let (exec_publication, publication) = (publications[0], publications[1]);

        // Taken before the acknowledgement is recorded, and held across the test hold, the
        // output handshake and the port check, to the publication.
        let steps = [
            at("super::common::acquire_vm_snapshot_lock(&data_dir)"),
            at("publish_restore_acknowledged(&state_manager,&mutvm_state)"),
            at("failpoint::hit_async(\"restore.acked_pre_verify\")"),
            at("wait_for_restored_output("),
            at("network.verify_port_forwarding()"),
            publication,
        ];
        assert!(
            steps.windows(2).all(|pair| pair[0] < pair[1]),
            "the lock, the acknowledgement, the checks and the publication are out of order: \
             {steps:?}"
        );

        // The four places it is given back, and no other.
        let not_acknowledged = at(&format!(
            "ifrestore_completion_result.is_err(){{{FAILED}{RELEASE}}}"
        ));
        let after_exec_publication = exec_publication
            + code[exec_publication..]
                .find(RELEASE)
                .expect("the --exec path never gives the lock back");
        let not_verified = at(&format!(
            "ifverify_result.is_err(){{{FAILED}}}ifkilled_in_handshake||verify_result.is_err(){{{RELEASE}}}"
        ));
        let after_publication = at(&format!("ifclone_failure.is_some(){{{FAILED}}}{RELEASE}"));
        assert_eq!(
            code.matches(RELEASE).count(),
            4,
            "the publication lock is given back somewhere this test does not know"
        );
        assert!(
            steps[1] < not_acknowledged && not_acknowledged < steps[2],
            "a restore that is not acknowledged does not give the lock back at once"
        );
        assert!(
            after_exec_publication < at("letexec_result:Result<i32>="),
            "the --exec path runs its command with the lock held"
        );
        assert!(
            steps[4] < not_verified && not_verified < publication,
            "a restore whose port check failed keeps the lock, or gives it back early"
        );
        assert!(
            publication < after_publication
                && after_publication < at("letrestored=restored_prepare(")
                && after_publication < at("whileargs.prepare.is_none()"),
            "the lock is still held when the owner snapshots or supervises the clone"
        );

        // The create takes the same lock, with the bound for an owner that never publishes.
        let create = &source[source.find("async fn cmd_snapshot_create(").unwrap()..];
        let create = &create[..create.find("\n}\n").unwrap()];
        assert!(
            create.contains("acquire_vm_snapshot_lock_for_create(")
                && create.contains("super::common::RESTORE_PUBLICATION_LIMIT"),
            "snapshot create does not wait for the owner's publication with a bound"
        );
    }

    /// A disk-only `snapshot create` reads the VM's balloon from Firecracker once it
    /// holds the per-VM snapshot lock. A memory snapshot of the same VM holds that
    /// lock for as long as Firecracker writes the memory file, so a create waits for
    /// its turn at the lock and sends the read when Firecracker is free to answer.
    /// A memory snapshot reads the balloon inside `create_snapshot_core`, under the
    /// same lock. The order is pinned by the source.
    #[test]
    fn snapshot_create_reads_the_balloon_under_the_vm_snapshot_lock() {
        let source = include_str!("snapshot.rs");
        let start = source
            .find("async fn cmd_snapshot_create(")
            .expect("no cmd_snapshot_create");
        let end = source[start..]
            .find("\nfn ensure_not_disk_only(")
            .expect("ensure_not_disk_only no longer follows cmd_snapshot_create");
        let body = &source[start..start + end];
        let locked = body
            .find("acquire_vm_snapshot_lock_for_create(")
            .expect("snapshot create takes no per-VM snapshot lock");
        let read = body
            .find("snapshot_config.metadata.record_balloon(")
            .expect("snapshot create does not read the VM's balloon");
        assert!(
            locked < read,
            "snapshot create reads the VM's balloon before it holds the per-VM snapshot lock"
        );
    }

    /// Both restore transports carry the restoring host's identity: the restore-only
    /// vsock document, written before the listener that serves it starts, and the
    /// Firecracker MMDS mirror, written before it is put.
    #[test]
    fn both_restore_documents_carry_the_restoring_hosts_identity() {
        let snapshot = include_str!("snapshot.rs");
        let written = snapshot
            .find("identity: &restore_identity,")
            .expect("the vsock restore document no longer carries the host identity");
        let served = snapshot
            .find("super::podman::spawn_bootplan_listener(\n        &bootplan_socket,\n        &restore_latest")
            .expect("the restore boot-plan listener is no longer spawned");
        assert!(written < served, "written={written} served={served}");

        let common = include_str!("common.rs");
        let mirrored = common
            .find("identity.write_into(&mut mmds_latest);")
            .expect("the MMDS mirror no longer carries the host identity");
        let put = common[mirrored..]
            .contains(".put_mmds(serde_json::json!({ \"latest\": mmds_latest }))");
        assert!(
            put,
            "the MMDS mirror must be put after the identity is written"
        );
    }

    /// Both restore transports carry the guest MTU, under the key fc-agent's
    /// `LatestMetadata` reads, before the vsock document is served and before the
    /// MMDS mirror is put.
    #[test]
    fn both_restore_documents_carry_the_guest_mtu_under_the_agents_key() {
        let agent = include_str!("../../fc-agent/src/types.rs");
        assert!(agent.contains("#[serde(rename = \"guest-mtu\", default)]"));

        let snapshot = include_str!("snapshot.rs");
        let written = snapshot
            .find("guest_mtu: network_config.guest_mtu,\n        gateway_through")
            .expect("the vsock restore document no longer carries the guest MTU");
        let served = snapshot
            .find("super::podman::spawn_bootplan_listener(\n        &bootplan_socket,\n        &restore_latest")
            .expect("the restore boot-plan listener is no longer spawned");
        assert!(written < served, "written={written} served={served}");

        let common = include_str!("common.rs");
        let mirrored = common
            .find("mmds_latest[\"guest-mtu\"] = serde_json::json!(mtu);")
            .expect("the MMDS mirror no longer carries the guest MTU");
        assert!(common[mirrored..]
            .contains(".put_mmds(serde_json::json!({ \"latest\": mmds_latest }))"));
    }

    /// Both restore transports carry the gateway route under the key fc-agent's
    /// `LatestMetadata` reads, so a restore under either rootless stack routes gateway TCP
    /// as its namespace needs.
    #[test]
    fn both_restore_documents_carry_the_gateway_route_under_the_agents_key() {
        let agent = include_str!("../../fc-agent/src/types.rs");
        assert!(agent.contains("#[serde(rename = \"gateway-through-egress-proxy\", default)]"));
        let snapshot = include_str!("snapshot.rs");
        let written = snapshot
            .find("gateway_through_egress_proxy: network_config.gateway_through_egress_proxy,\n        restore_hook")
            .expect("the vsock restore document no longer carries the gateway route");
        let served = snapshot
            .find("super::podman::spawn_bootplan_listener(\n        &bootplan_socket,\n        &restore_latest")
            .expect("the restore boot-plan listener is no longer spawned");
        assert!(written < served, "written={written} served={served}");
        let common = include_str!("common.rs");
        let mirrored = common
            .find(
                "mmds_latest[\"gateway-through-egress-proxy\"] = serde_json::json!(through_proxy);",
            )
            .expect("the MMDS mirror no longer carries the gateway route");
        assert!(common[mirrored..]
            .contains(".put_mmds(serde_json::json!({ \"latest\": mmds_latest }))"));
    }

    fn host_inputs(groups: &[(&[&str], &[&str])]) -> crate::commands::podman::GuestBootInputs {
        crate::commands::podman::GuestBootInputs {
            dns: groups
                .iter()
                .map(|(servers, search)| crate::network::ResolverGroup {
                    servers: servers.iter().map(|s| s.to_string()).collect(),
                    search_domains: search.iter().map(|s| s.to_string()).collect(),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn dns(servers: &[&str], search: &[&str]) -> crate::commands::podman::GuestDns {
        crate::commands::podman::GuestDns {
            servers: servers.iter().map(|s| s.to_string()).collect(),
            search: search.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// A restore gives the guest the resolvers a boot on the restoring host would:
    /// bridged mode's first host resolver with its search domains, routed mode's
    /// first IPv6 one, and in rootless mode every one. The snapshot's resolvers
    /// are the preparing host's and appear nowhere.
    #[test]
    fn a_restore_gives_the_guest_this_hosts_resolvers() {
        let inputs = || {
            host_inputs(&[
                (&["10.9.0.2"], &["restore.example"]),
                (&["2001:db8:9::53"], &["v6.example"]),
            ])
        };
        let guest_dns = |mode: FcNetworkMode| {
            restore_resolvers(mode, None, inputs().for_launch(mode, &[])).guest_dns(mode)
        };
        assert_eq!(
            guest_dns(FcNetworkMode::Bridged),
            Some(dns(&["10.9.0.2"], &["restore.example"]))
        );
        assert_eq!(
            guest_dns(FcNetworkMode::Routed),
            Some(dns(&["2001:db8:9::53"], &["v6.example"]))
        );
        assert_eq!(
            guest_dns(FcNetworkMode::Rootless),
            Some(dns(
                &["10.9.0.2", "2001:db8:9::53"],
                &["restore.example", "v6.example"]
            ))
        );
    }

    /// A rootless restore goes on while the host's name servers are asked, and its document
    /// still leaves out the silent one. A restore whose network is given a server, or whose
    /// servers are checked before the network is made, waits for the answers first.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rootless_restore_does_not_wait_for_the_name_servers() {
        let asked = |mode: FcNetworkMode| {
            let (answer, answers) = std::sync::mpsc::channel::<()>();
            let inputs = host_inputs(&[(&["10.9.0.2", "10.9.0.3"], &["restore.example"])]);
            let asked = inputs.asking(mode, move |_| {
                answers.recv().unwrap();
                vec!["10.9.0.2".to_string()]
            });
            (answer, asked)
        };
        let soon = Duration::from_millis(200);
        let document_dns = |resolvers: AskedResolvers, mode| async move {
            match resolvers.for_document(&metadata_fixture(), mode) {
                (known, None) => known,
                (None, Some(late)) => late.await,
                both => panic!("two answers: {both:?}"),
            }
        };

        // Nothing has answered: a restore that waits here never gets its resolvers.
        let rootless = FcNetworkMode::Rootless;
        let (answer, inputs) = asked(rootless);
        let resolvers = tokio::time::timeout(
            Duration::from_secs(20),
            AskedResolvers::of(rootless, None, inputs, false),
        )
        .await
        .expect("a rootless restore waited for the name servers");
        assert_eq!(resolvers.mode_server(), None);
        answer.send(()).unwrap();
        assert_eq!(
            document_dns(resolvers, rootless).await,
            Some(dns(&["10.9.0.3"], &["restore.example"]))
        );

        for (mode, checked) in [(FcNetworkMode::Bridged, false), (rootless, true)] {
            let (answer, inputs) = asked(mode);
            let mut waiting = Box::pin(AskedResolvers::of(mode, None, inputs, checked));
            assert!(tokio::time::timeout(soon, &mut waiting).await.is_err());
            answer.send(()).unwrap();
            let resolvers = waiting.await;
            assert!(resolvers.known().is_some());
            let given = document_dns(resolvers, mode).await.unwrap();
            assert_eq!(given.servers, ["10.9.0.3"]);
        }
    }

    /// The servers are asked before the restore's own work, so that their time runs beside it.
    #[test]
    fn the_name_servers_are_asked_before_the_restore_does_its_work() {
        let source = include_str!("snapshot.rs");
        let restore = &source[source.find("async fn cmd_snapshot_run_inner(").unwrap()..];
        let at = |what: &str| restore.find(what).unwrap_or_else(|| panic!("no {what}"));
        assert!(at("GuestBootInputs::ask(") < at("crate::reclaim::reclaim_abandoned_if_due()"));
    }

    /// A cold boot of a snapshot (a disk-only clone, and the relaunch of a
    /// memory-restored clone whose guest rebooted) gives the guest the restoring
    /// host's identity address as its `HOST_IPV6`, as a memory restore does, and
    /// none when the run names none.
    #[test]
    fn cold_boot_plans_carry_the_restoring_hosts_identity() {
        let mut meta = metadata_fixture();
        meta.user = Some("1000:1000".to_string());
        meta.username = Some("builder".to_string());
        let synth = |host_ipv6: Option<std::net::Ipv6Addr>| {
            run_args_from_snapshot_metadata(
                &meta,
                &[],
                "c".to_string(),
                1,
                512,
                None,
                false,
                None,
                None,
                None,
                None,
                None,
                host_ipv6,
            )
            .env
        };
        assert_eq!(
            synth(Some("2001:db8:b::1".parse().unwrap())),
            ["USER=builder", "HOST_IPV6=2001:db8:b::1"]
        );
        assert_eq!(synth(None), ["USER=builder"]);

        let code: String = {
            let source = include_str!("snapshot.rs");
            source[..source.find("\n#[cfg(test)]\nmod tests {").unwrap()]
                .split_whitespace()
                .collect()
        };
        let body = |start: &str, end: &str| -> String {
            let at = code
                .find(start)
                .unwrap_or_else(|| panic!("{start} is gone"));
            code[at..at + code[at..].find(end).unwrap()].to_string()
        };
        assert!(
            body("letrun_args=run_args_from_snapshot_metadata(", ");").ends_with("args.host_ipv6,"),
            "a disk-only clone no longer cold-boots with this run's host identity"
        );
        assert!(
            body("matchbuild_clone_reboot_plan(", "&network_config,")
                .ends_with("args.ipv6_address,args.host_ipv6,"),
            "a clone's reboot plan no longer carries this run's host identity"
        );
        assert!(
            body("letsynth_args=run_args_from_snapshot_metadata(", ");").ends_with("host_ipv6,"),
            "build_clone_reboot_plan no longer passes its host identity on"
        );
    }

    /// The source's --dns names the guest's resolver on every host, and a routed
    /// host with no IPv6 resolver leaves resolv.conf alone rather than probe.
    #[test]
    fn a_restore_keeps_the_sources_dns_override_and_never_probes() {
        let overridden = restore_resolvers(
            FcNetworkMode::Bridged,
            Some("192.0.2.53"),
            crate::commands::podman::GuestBootInputs::default(),
        );
        assert_eq!(overridden.mode_server.as_deref(), Some("192.0.2.53"));
        assert_eq!(
            overridden.guest_dns(FcNetworkMode::Bridged),
            Some(dns(&["192.0.2.53"], &[]))
        );
        let v4_only = host_inputs(&[(&["10.9.0.2"], &["restore.example"])])
            .for_launch(FcNetworkMode::Routed, &[]);
        let routed = restore_resolvers(FcNetworkMode::Routed, None, v4_only);
        assert_eq!(routed.mode_server, None);
        assert_eq!(routed.guest_dns(FcNetworkMode::Routed), None);
    }

    /// A routed host in a VPC whose resolv.conf names only an IPv4 server gives the guest
    /// the VPC's IPv6 resolver and its own region's zone, not the zone of the region the
    /// snapshot was made in.
    #[test]
    fn a_routed_restore_in_a_vpc_gives_the_guest_this_regions_zone() {
        let inputs = host_inputs(&[(&["10.9.0.2"], &["ec2.internal", "corp.example"])])
            .for_launch(FcNetworkMode::Routed, &[]);
        assert_eq!(
            restore_resolvers(FcNetworkMode::Routed, None, inputs).guest_dns(FcNetworkMode::Routed),
            Some(dns(
                &[crate::network::AWS_VPC_IPV6_RESOLVER],
                &["ec2.internal"]
            ))
        );
    }

    /// A snapshot made before `dns_override` was recorded names its resolver only in
    /// `network_config.dns_server`, which held the source's --dns when it had one (a
    /// rootless golden made with `--dns 10.0.2.2` among them). It keeps that
    /// resolver, as every restore did before, so its pasta still turns off the DNS
    /// special case and its guest's resolv.conf is left alone. A snapshot that
    /// records the field, null included, is read as recorded.
    #[test]
    fn a_snapshot_made_before_dns_override_was_recorded_keeps_its_resolver() {
        let mut fixture = metadata_fixture();
        fixture.network_mode = FcNetworkMode::Rootless;
        fixture.network_config.dns_server = Some("10.0.2.2".to_string());
        let mut document = serde_json::to_value(&fixture).unwrap();
        let read = |document: &serde_json::Value| -> crate::storage::SnapshotMetadata {
            serde_json::from_value(document.clone()).unwrap()
        };

        document.as_object_mut().unwrap().remove("dns_override");
        let legacy = read(&document);
        assert_eq!(legacy.source_dns_override(), Some("10.0.2.2"));
        // A legacy rootless snapshot's recorded resolver is its --dns: pasta reports
        // none of its own. A clone of it records that, so a snapshot of the clone,
        // whose pasta reports no resolver either, keeps it.
        assert_eq!(legacy.known_dns_override(), Some(Some("10.0.2.2")));
        let code: String = {
            let source = include_str!("snapshot.rs");
            source[..source.find("\n#[cfg(test)]\nmod tests {").unwrap()]
                .split_whitespace()
                .collect()
        };
        assert!(
            code.contains(
                "vm_state.config.dns_override=snapshot_config.metadata.known_dns_override()"
            ),
            "a clone no longer records what its snapshot knows of the source's --dns"
        );
        let resolvers = restore_resolvers(
            FcNetworkMode::Rootless,
            legacy.source_dns_override(),
            crate::commands::podman::GuestBootInputs::default(),
        );
        assert_eq!(resolvers.mode_server.as_deref(), Some("10.0.2.2"));

        document["dns_override"] = serde_json::Value::Null;
        assert_eq!(read(&document).source_dns_override(), None);
        document["dns_override"] = serde_json::json!("192.0.2.53");
        assert_eq!(read(&document).source_dns_override(), Some("192.0.2.53"));

        // The restore leaves a legacy snapshot's resolv.conf alone, as restores did
        // when it was made, even on a bridged host whose resolver would differ.
        let host = || {
            host_inputs(&[(&["10.9.0.2"], &["restore.example"])])
                .for_launch(FcNetworkMode::Bridged, &[])
        };
        let mut bridged = legacy.clone();
        bridged.network_mode = FcNetworkMode::Bridged;
        assert_eq!(bridged.known_dns_override(), None);
        assert_eq!(bridged.source_dns_override(), Some("10.0.2.2"));
        let given = |meta: &crate::storage::SnapshotMetadata| {
            let resolvers = restore_resolvers(
                FcNetworkMode::Bridged,
                meta.source_dns_override(),
                if meta.source_dns_override().is_some() {
                    crate::commands::podman::GuestBootInputs::default()
                } else {
                    host()
                },
            );
            restore_document_dns(meta, &resolvers, FcNetworkMode::Bridged)
        };
        assert_eq!(given(&bridged), None);
        bridged.dns_override = Some(None);
        assert_eq!(
            given(&bridged),
            Some(dns(&["10.9.0.2"], &["restore.example"])),
            "a snapshot that records no --dns takes this host's resolvers"
        );

        // Written back, a recorded none stays recorded.
        fixture.dns_override = Some(None);
        let written = serde_json::to_value(&fixture).unwrap();
        assert_eq!(written["dns_override"], serde_json::Value::Null);
        assert_eq!(read(&written).dns_override, Some(None));
    }

    /// A raw clone (no fc-agent) runs none of the Linux restore's fc-agent steps: no
    /// status, boot-plan, output or restore-completion listener, no restore epoch, no wait
    /// for the guest's acknowledgement or its output connection, no console watchdog. It
    /// is dispatched before the Linux restore sets any of them up, and it starts its clock
    /// line through the restore.
    #[test]
    fn a_raw_restore_never_waits_for_fc_agent() {
        let source = include_str!("snapshot.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let body = &code[code.find("async fn cmd_snapshot_run_raw(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        for absent in [
            "run_status_listener",
            "spawn_bootplan_listener",
            "spawn_restore_completion_listener",
            "wait_for_restore_completion",
            "wait_for_restored_output",
            "run_output_listener",
            "new_restore_epoch",
            "console_line_counter",
            "egress_proxy",
            "spawn_volume_servers",
        ] {
            assert!(!body.contains(absent), "the raw restore calls `{absent}`");
        }
        assert!(body.contains("raw_ns_helper: Some(&mut ns_helper)"));
        assert!(body.contains("PastaNetwork::isolated("));
        assert!(!body.contains(concat!("PastaNetwork", "::new(")));
        assert!(body.contains("restore_from_snapshot_ch("));

        let inner = &code[code.find("async fn cmd_snapshot_run_inner(").unwrap()..];
        let inner = &inner[..inner.find("\n}\n").unwrap()];
        let dispatched = inner
            .find("return cmd_snapshot_run_raw(")
            .expect("cmd_snapshot_run_inner does not dispatch raw snapshots");
        for later in [
            "run_status_listener(",
            "spawn_bootplan_listener(",
            "spawn_restore_completion_listener(",
            "generate_vm_id()",
        ] {
            let at = inner.find(later).unwrap_or_else(|| panic!("no `{later}`"));
            assert!(dispatched < at, "a raw snapshot reaches `{later}`");
        }
    }

    /// What a raw clone cannot do is refused before anything is allocated: each of these
    /// needs fc-agent, a memory server, a passthrough device or a routed address.
    #[test]
    fn a_raw_restore_refuses_what_needs_fc_agent() {
        let mut meta = metadata_fixture();
        meta.guest = crate::state::Guest::Windows;
        meta.hypervisor = crate::hypervisor::Backend::CloudHypervisor;
        meta.network_mode = FcNetworkMode::Rootless;
        ensure_raw_restore_supported(&snapshot_runtime_args_without_overrides(), &meta)
            .expect("a plain raw restore");
        type Refusal = (&'static str, fn(&mut SnapshotRunArgs));
        let refusals: [Refusal; 8] = [
            ("--proxy", |a| a.proxy = vec!["proxy:7443".to_string()]),
            ("--pid", |a| a.pid = Some(1)),
            ("--exec", |a| a.exec = Some("true".to_string())),
            ("--map", |a| a.map = vec!["/a:/b".to_string()]),
            ("--gpu", |a| a.gpu = vec!["0000:01:00.0".to_string()]),
            ("--on-restore", |a| a.on_restore = Some("true".to_string())),
            ("--hold-wall-clock", |a| a.hold_wall_clock = true),
            ("--vsock-dir", |a| a.vsock_dir = Some("/tmp/v".to_string())),
        ];
        for (flag, set) in refusals {
            let mut args = snapshot_runtime_args_without_overrides();
            set(&mut args);
            let error = ensure_raw_restore_supported(&args, &meta)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(flag) && error.contains("runs no fc-agent"),
                "{error}"
            );
        }
        let mut publish = snapshot_runtime_args_without_overrides();
        publish.publish = vec!["13389:3389".to_string()];
        let error = ensure_raw_restore_supported(&publish, &meta)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("--publish") && error.contains("rdp.sock"),
            "{error}"
        );
        meta.hypervisor = crate::hypervisor::Backend::Firecracker;
        assert!(
            ensure_raw_restore_supported(&snapshot_runtime_args_without_overrides(), &meta)
                .is_err()
        );
    }

    /// A create with a parent writes a difference over it unless `--full` or `--memory-dir`
    /// asks for the whole memory.
    #[test]
    fn full_and_memory_dir_take_no_diff_base() {
        use super::super::common::ParentMemory;
        use clap::Parser;
        let parent = Path::new("/s/parent");
        let base = |options: &[&str]| {
            let argv = ["fcvm", "snapshot", "create", "vm"].iter().chain(options);
            let crate::cli::Commands::Snapshot(args) =
                crate::cli::Cli::try_parse_from(argv).unwrap().cmd
            else {
                panic!("not a snapshot command");
            };
            let crate::cli::SnapshotCommands::Create(args) = args.cmd else {
                panic!("not a create");
            };
            assert_eq!(parent_memory(None, &args, true), ParentMemory::Unused);
            [true, false].map(|sole| parent_memory(Some(parent), &args, sole))
        };
        let full = [ParentMemory::Source(parent); 2];
        assert_eq!(base(&[]), [ParentMemory::DiffBase(parent); 2]);
        assert_eq!(base(&["--inherit-working-set"]), base(&[]));
        assert_eq!(base(&["--full"]), full);
        assert_eq!(base(&["--full", "--inherit-working-set"]), full);
        let dir = ["--memory-dir", "/dev/shm"];
        assert_eq!(base(&dir), [ParentMemory::Unused; 2]);
        // Only a parent that nothing else reads is written over.
        assert_eq!(
            base(&[&dir[..], &["--stop", "--consume-parent"]].concat()),
            [ParentMemory::TakenOver(parent), ParentMemory::Unused]
        );
        assert_eq!(
            base(&["--full", "--stop", "--consume-parent"]),
            [ParentMemory::Consumed(parent); 2]
        );
        let refused = |options: &[&str]| {
            let argv = ["fcvm", "snapshot", "create", "vm", "--stop"];
            let argv = argv.iter().chain(options);
            let crate::cli::Commands::Snapshot(args) =
                crate::cli::Cli::try_parse_from(argv).unwrap().cmd
            else {
                panic!("not a snapshot command");
            };
            let crate::cli::SnapshotCommands::Create(args) = args.cmd else {
                panic!("not a create");
            };
            refuse_a_whole_file_over_the_parents(&args).is_err()
        };
        assert!(refused(
            &[&dir[..], &["--full", "--consume-parent"]].concat()
        ));
        assert!(!refused(&[&dir[..], &["--consume-parent"]].concat()));
        assert!(!refused(&[&dir[..], &["--full"]].concat()));
        assert!(!refused(&["--full", "--consume-parent"]));
        for refused in [
            &["--stop", "--consume-parent"][..],
            &["--full", "--consume-parent"],
            &["--memory-dir", "/dev/shm", "--consume-parent"],
        ] {
            let argv = ["fcvm", "snapshot", "create", "vm"].iter().chain(refused);
            assert!(
                crate::cli::Cli::try_parse_from(argv).is_err(),
                "{refused:?}"
            );
        }
    }

    /// `snapshot create` of a raw VM is a Cloud Hypervisor memory snapshot only: the
    /// captures that go through fc-agent, and the Firecracker-only options, are refused.
    #[test]
    fn a_raw_snapshot_refuses_what_needs_fc_agent() {
        let create_args = || SnapshotCreateArgs {
            name: Some("w0".to_string()),
            pid: None,
            tag: Some("wtest".to_string()),
            disk_only: false,
            overlay: false,
            no_sync: false,
            copy_ahead: false,
            inherit_working_set: false,
            no_probe: false,
            full: false,
            consume_parent: false,
            gpu_warm: false,
            moves: false,
            stop: false,
            expect_vm_id: None,
            await_restore: 0,
            memory_dir: None,
        };
        let mut state = VmState::new("vm-raw".to_string(), "win.raw".to_string(), 2, 4096);
        state.config.guest = crate::state::Guest::Windows;
        state.config.hypervisor = crate::hypervisor::Backend::CloudHypervisor;
        ensure_raw_snapshot_supported(&state, &create_args()).expect("a memory snapshot");
        // --stop needs nothing of the guest: the source stays paused and its fcvm is stopped
        // (the fleet's Windows gold snapshot uses it).
        let mut stop = create_args();
        stop.stop = true;
        ensure_raw_snapshot_supported(&state, &stop).expect("--stop on a raw VM");
        type Refusal = (&'static str, fn(&mut SnapshotCreateArgs));
        let refusals: [Refusal; 4] = [
            ("--disk-only", |a| a.disk_only = true),
            ("--gpu-warm", |a| a.gpu_warm = true),
            ("--inherit-working-set", |a| a.inherit_working_set = true),
            ("--memory-dir", |a| a.memory_dir = Some("/dev/shm".into())),
        ];
        for (flag, set) in refusals {
            let mut args = create_args();
            set(&mut args);
            let error = ensure_raw_snapshot_supported(&state, &args)
                .unwrap_err()
                .to_string();
            assert!(error.contains(flag), "{error}");
        }
        // A Linux guest is unaffected.
        state.config.guest = crate::state::Guest::Linux;
        let mut disk_only = create_args();
        disk_only.disk_only = true;
        ensure_raw_snapshot_supported(&state, &disk_only).unwrap();
    }

    fn snapshot_runtime_args_without_overrides() -> SnapshotRunArgs {
        SnapshotRunArgs {
            pid: None,
            snapshot: Some("snap".to_string()),
            from: None,
            fetch_connections: 64,
            name: Some("clone".to_string()),
            rootless_stack: crate::cli::RootlessStack::Pasta,
            proxy: Vec::new(),
            proxy_tls: None,
            host_loopback_ports: None,
            allow_host_metadata: false,
            exec: None,
            startup_snapshot_base_key: None,
            cpu: None,
            label: vec![],
            mem: None,
            balloon: None,
            firecracker_bin: None,
            firecracker_args: None,
            hugepages: None,
            non_blocking_output: false,
            on_restore: None,
            hold_wall_clock: false,
            inherit_recorded_hook: true,
            write_set_probe: false,
            record_write_set: false,
            memory_from: None,
            memory_base: None,
            prefault_map: false,
            record_disk_reads: None,
            guest_thp: None,
            health_check: None,
            prepare: None,
            no_dirty_tracking: false,
            take_cached_disk: false,
            no_swap: false,
            confine: false,
            vsock_dir: None,
            publish: vec![],
            publish_limit_per_source: None,
            map: vec![],
            ipv6_prefix: None,
            ipv6_address: None,
            host_ipv6: None,
            gpu: vec![],
        }
    }

    /// #1079: a routed restore takes the prefix it is given, and without one detects the
    /// host's /64 as `podman run` does. Other network modes have none.
    #[test]
    fn a_routed_restore_takes_the_prefix_it_is_given() {
        let given = "2001:db8:bbbb:2::/112".to_string();
        assert_eq!(
            restore_ipv6_prefix(FcNetworkMode::Routed, Some(&given)).as_deref(),
            Some("2001:db8:bbbb:2::/112"),
            "the given prefix"
        );
        assert_eq!(
            restore_ipv6_prefix(FcNetworkMode::Routed, None),
            None,
            "without one the host's /64 is detected"
        );
        for mode in [FcNetworkMode::Bridged, FcNetworkMode::Rootless] {
            assert_eq!(
                restore_ipv6_prefix(mode, Some(&given)),
                None,
                "{mode:?} has no prefix"
            );
        }
    }

    #[tokio::test]
    async fn default_snapshot_requires_the_default_profile() {
        let args = snapshot_runtime_args_without_overrides();
        let error = snapshot_restore_runtime_config_with(
            &args,
            None,
            None,
            |_name| Ok(None),
            |_profile, _name| async { panic!("missing profiles must not be resolved") },
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("default"), "{error:#}");
    }

    #[tokio::test]
    async fn snapshot_profile_without_firecracker_requires_default_fallback_profile() {
        let args = snapshot_runtime_args_without_overrides();
        let error = snapshot_restore_runtime_config_with(
            &args,
            Some("btrfs"),
            None,
            |name| match name {
                "btrfs" => Ok(Some(crate::setup::KernelProfile::default())),
                "default" => Ok(None),
                _ => panic!("unexpected profile {name}"),
            },
            |_profile, _name| async { panic!("unconfigured profiles must not be resolved") },
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("default"), "{error:#}");
    }

    #[tokio::test]
    async fn configured_firecracker_resolution_error_reaches_snapshot_restore() {
        let args = snapshot_runtime_args_without_overrides();
        let profile = crate::setup::KernelProfile {
            firecracker_repo: Some("ejc3/firecracker".to_string()),
            firecracker_commit: Some("27305f49ab3a5d862dc56b5108713b6536d2baa7".to_string()),
            ..Default::default()
        };
        let error = snapshot_restore_runtime_config_with(
            &args,
            Some("nested"),
            None,
            move |name| {
                assert_eq!(name, "nested");
                Ok(Some(profile.clone()))
            },
            |_profile, _name| async { bail!("missing exact configured Firecracker artifact") },
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("missing exact configured Firecracker artifact"),
            "{error:#}"
        );
    }

    /// A profile whose Firecracker resolves to a different binary than the one a
    /// snapshot recorded: the state after rootfs-config.toml's [firecracker]
    /// section moves to a new build.
    fn profile_with_a_newer_firecracker() -> crate::setup::KernelProfile {
        crate::setup::KernelProfile {
            firecracker_repo: Some("ejc3/firecracker".to_string()),
            firecracker_branch: Some("newer-build".to_string()),
            ..Default::default()
        }
    }

    /// The nested profile: its Firecracker takes `--enable-nv2`.
    fn nv2_kernel_profile() -> crate::setup::KernelProfile {
        crate::setup::KernelProfile {
            firecracker_args: Some("--enable-nv2".to_string()),
            ..profile_with_a_newer_firecracker()
        }
    }

    #[tokio::test]
    async fn restore_runs_on_the_binary_the_snapshot_recorded() {
        let recorded = tempfile::NamedTempFile::new().unwrap();
        let resolved = std::sync::atomic::AtomicUsize::new(0);
        let (runtime, choice) = snapshot_restore_runtime_config_with(
            &snapshot_runtime_args_without_overrides(),
            None,
            Some(recorded.path()),
            |name| {
                assert_eq!(name, "default");
                Ok(Some(profile_with_a_newer_firecracker()))
            },
            |_profile, _name| {
                resolved.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Ok(Some(PathBuf::from("/fc/firecracker-default-newer.bin"))) }
            },
        )
        .await
        .unwrap();
        assert_eq!(runtime.firecracker_bin.as_deref(), Some(recorded.path()));
        assert_eq!(choice, FirecrackerChoice::Recorded);
        assert_eq!(
            resolved.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a recorded binary must not be resolved from the profile"
        );
    }

    /// Only `snapshot create`'s probe restores through a write-tracking server: every other
    /// restore keeps its memory backend, and a hugepage or NV2 probe keeps its own reason and is
    /// refused rather than served untracked.
    #[test]
    fn only_the_write_set_probe_restores_on_a_write_tracking_server() {
        let probe = DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::WriteSetProbe);
        for (hugepages, nv2, forced) in [
            (false, false, false),
            (false, false, true),
            (true, false, false),
            (false, true, false),
        ] {
            assert_ne!(
                direct_restore_memory(hugepages, nv2, forced, false, None),
                probe,
                "a restore that is not the probe chose the probe's server"
            );
        }
        assert_eq!(direct_restore_memory(false, false, true, true, None), probe);
        assert!(refuse_write_set_probe_memory(true, probe, "tag").is_ok());
        for (hugepages, nv2) in [(true, false), (false, true)] {
            let memory = direct_restore_memory(hugepages, nv2, false, true, None);
            assert_ne!(memory, probe);
            assert!(refuse_write_set_probe_memory(true, memory, "tag").is_err());
        }
        assert!(refuse_write_set_probe_memory(false, DirectRestoreMemory::File, "tag").is_ok());
    }

    /// Write-protection stays in the probe. `ServeShape::track_writes` is the one way a server
    /// registers it (`uffd::server`'s `register_write_tracking`), and in this file it is set
    /// in one place only: the implicit server's, from `write_tracker`, which is assigned only
    /// for the probe's reason. `snapshot serve` and every other restore pass None.
    #[test]
    fn write_tracking_is_set_only_for_the_write_set_probe() {
        let code = include_str!("snapshot.rs");
        let code = &code[..code.find("\n#[cfg(test)]").expect("the test module")];
        let set: Vec<&str> = code
            .lines()
            .filter(|line| line.trim_start().starts_with("track_writes:"))
            .map(str::trim)
            .collect();
        assert_eq!(
            set,
            [
                "track_writes: None,",
                "track_writes: write_tracker.clone(),"
            ],
            "a server outside the probe may track writes"
        );
        let serve = &code[code.find("async fn cmd_snapshot_serve(").unwrap()..];
        let serve = &serve[..serve.find("\n}\n").unwrap()];
        assert!(serve.contains("track_writes: None,"));
        let assigned: Vec<usize> = code
            .match_indices("write_tracker = Some(")
            .map(|(at, _)| at)
            .collect();
        assert_eq!(
            assigned.len(),
            1,
            "write_tracker is assigned outside the probe"
        );
        let before = &code[..assigned[0]];
        let gate = before.rfind("if probe {").expect("the probe's gate");
        assert!(
            before[..gate]
                .rfind("let probe = reason == ImplicitUffdReason::WriteSetProbe;")
                .is_some_and(|at| gate - at < 400),
            "write_tracker is not gated on the probe's reason"
        );
    }

    #[tokio::test]
    async fn restore_resolves_the_profile_binary_when_the_recorded_one_is_gone() {
        let gone = PathBuf::from("/nonexistent/firecracker-default-older.bin");
        let (runtime, choice) = snapshot_restore_runtime_config_with(
            &snapshot_runtime_args_without_overrides(),
            None,
            Some(&gone),
            |_name| Ok(Some(profile_with_a_newer_firecracker())),
            |_profile, _name| async {
                Ok(Some(PathBuf::from("/fc/firecracker-default-newer.bin")))
            },
        )
        .await
        .unwrap();
        assert_eq!(
            runtime.firecracker_bin,
            Some(PathBuf::from("/fc/firecracker-default-newer.bin"))
        );
        assert_eq!(choice, FirecrackerChoice::RecordedMissing(gone));
    }

    #[tokio::test]
    async fn explicit_firecracker_bin_wins_over_the_recorded_binary() {
        let recorded = tempfile::NamedTempFile::new().unwrap();
        let mut args = snapshot_runtime_args_without_overrides();
        args.firecracker_bin = Some("/opt/firecracker-under-review".to_string());
        let (runtime, choice) = snapshot_restore_runtime_config_with(
            &args,
            None,
            Some(recorded.path()),
            |_name| Ok(Some(profile_with_a_newer_firecracker())),
            |_profile, _name| async { panic!("an explicit binary must not be resolved") },
        )
        .await
        .unwrap();
        assert_eq!(
            runtime.firecracker_bin,
            Some(PathBuf::from("/opt/firecracker-under-review"))
        );
        assert_eq!(choice, FirecrackerChoice::Requested);
    }

    /// `--firecracker-bin` replaces only the binary. SnapshotRunArgs.firecracker_args
    /// has no CLI flag, so the snapshot's kernel profile is the only source of the
    /// args a nested snapshot needs, such as --enable-nv2.
    #[tokio::test]
    async fn explicit_firecracker_bin_keeps_the_profile_firecracker_args() {
        let mut args = snapshot_runtime_args_without_overrides();
        args.firecracker_bin = Some("/opt/firecracker-under-review".to_string());
        let (runtime, choice) = snapshot_restore_runtime_config_with(
            &args,
            Some("nested"),
            None,
            |name| {
                assert_eq!(name, "nested");
                Ok(Some(crate::setup::KernelProfile {
                    firecracker_args: Some("--enable-nv2".to_string()),
                    ..profile_with_a_newer_firecracker()
                }))
            },
            |_profile, _name| async { panic!("an explicit binary must not be resolved") },
        )
        .await
        .unwrap();
        assert_eq!(choice, FirecrackerChoice::Requested);
        assert_eq!(
            runtime.firecracker_bin,
            Some(PathBuf::from("/opt/firecracker-under-review"))
        );
        assert_eq!(
            runtime.firecracker_args.as_deref(),
            Some("--enable-nv2"),
            "--firecracker-bin must keep the snapshot profile's Firecracker args"
        );
    }

    /// An explicit binary never needed a configured profile, and still does not;
    /// the restore then runs with the args the caller passed.
    #[tokio::test]
    async fn explicit_firecracker_bin_restores_without_a_configured_profile() {
        let mut args = snapshot_runtime_args_without_overrides();
        args.firecracker_bin = Some("/opt/firecracker-under-review".to_string());
        let (runtime, choice) = snapshot_restore_runtime_config_with(
            &args,
            Some("nested"),
            None,
            |_name| Ok(None),
            |_profile, _name| async { panic!("an explicit binary must not be resolved") },
        )
        .await
        .unwrap();
        assert_eq!(choice, FirecrackerChoice::Requested);
        assert_eq!(
            runtime.firecracker_bin,
            Some(PathBuf::from("/opt/firecracker-under-review"))
        );
        assert_eq!(runtime.firecracker_args, None);
    }

    /// CI's SnapshotEnabled nested lane restores its L1 exactly this way: no serve
    /// process, no hugepages, no Firecracker overrides, a snapshot recorded under the
    /// NV2 profile on the binary it records. The restore's own Firecracker arguments
    /// carry `--enable-nv2`, and the plan pages memory in through UFFD.
    #[tokio::test]
    async fn nv2_snapshot_restore_pages_in_through_uffd() {
        let recorded = tempfile::NamedTempFile::new().unwrap();
        let (runtime, choice) = snapshot_restore_runtime_config_with(
            &snapshot_runtime_args_without_overrides(),
            Some("nested"),
            Some(recorded.path()),
            |name| {
                assert_eq!(name, "nested");
                Ok(Some(nv2_kernel_profile()))
            },
            |_profile, _name| async { panic!("a recorded binary must not be resolved") },
        )
        .await
        .unwrap();
        assert_eq!(choice, FirecrackerChoice::Recorded);
        let firecracker_args = runtime.effective_firecracker_args();
        assert_eq!(firecracker_args.as_deref(), Some("--enable-nv2"));

        let nv2 = firecracker_args
            .as_deref()
            .is_some_and(crate::setup::firecracker_args_enable_nv2);
        assert_eq!(
            direct_restore_memory(false, nv2, false, false, None),
            DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Nv2)
        );
    }

    /// `snapshot run --firecracker-bin` on an NV2 snapshot keeps the profile's
    /// `--enable-nv2`, so it pages in through UFFD too.
    #[tokio::test]
    async fn nv2_snapshot_on_an_explicit_firecracker_bin_pages_in_through_uffd() {
        let recorded = tempfile::NamedTempFile::new().unwrap();
        let mut args = snapshot_runtime_args_without_overrides();
        args.firecracker_bin = Some("/opt/firecracker-under-review".to_string());
        let (runtime, choice) = snapshot_restore_runtime_config_with(
            &args,
            Some("nested"),
            Some(recorded.path()),
            |name| {
                assert_eq!(name, "nested");
                Ok(Some(nv2_kernel_profile()))
            },
            |_profile, _name| async { panic!("an explicit binary must not be resolved") },
        )
        .await
        .unwrap();
        assert_eq!(choice, FirecrackerChoice::Requested);
        let nv2 = runtime
            .effective_firecracker_args()
            .as_deref()
            .is_some_and(crate::setup::firecracker_args_enable_nv2);
        assert_eq!(
            direct_restore_memory(false, nv2, false, false, None),
            DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Nv2)
        );
    }

    #[test]
    fn restores_that_are_not_nv2_keep_their_memory_transport() {
        assert_eq!(
            direct_restore_memory(false, false, false, false, None),
            DirectRestoreMemory::File
        );
        assert_eq!(
            direct_restore_memory(false, false, true, false, None),
            DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Forced)
        );
        // An NV2 hugepage snapshot reports the hugepage reason; uffd_backing_for still
        // pins it to copy mode.
        for nv2 in [false, true] {
            assert_eq!(
                direct_restore_memory(true, nv2, false, false, None),
                DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Hugepages)
            );
        }
        // Only the exact flag makes a restore NV2.
        assert!(!crate::setup::firecracker_args_enable_nv2("--no-seccomp"));
        assert!(!crate::setup::firecracker_args_enable_nv2("--enable-nv2x"));
        assert!(crate::setup::firecracker_args_enable_nv2(
            "--no-seccomp --enable-nv2"
        ));
    }

    const GIB_MIB: u32 = 1024;

    /// The worst case is one mapping per reported block of guest memory, plus the
    /// mappings the VMM holds anyway: the issue's table, 65,536 mappings for a 128 GiB
    /// guest at the default 2 MiB blocks and 8,388,608 at 16 KiB.
    #[test]
    fn free_page_reporting_mappings_are_guest_memory_over_the_block_size() {
        let base = FIRECRACKER_BASELINE_MAPPINGS;
        assert_eq!(
            free_page_reporting_mappings(128 * GIB_MIB, 9),
            65_536 + base
        );
        assert_eq!(
            free_page_reporting_mappings(128 * GIB_MIB, 2),
            8_388_608 + base
        );
        assert_eq!(free_page_reporting_mappings(GIB_MIB, 0), 262_144 + base);
        // A partial block at the end is a block.
        assert_eq!(free_page_reporting_mappings(3, 9), 2 + base);
    }

    #[test]
    fn free_page_reporting_shortfall_compares_the_count_with_the_sysctl() {
        let needed = free_page_reporting_mappings(128 * GIB_MIB, 9);
        // The kernel default is short for a 128 GiB guest at the default blocks.
        assert_eq!(
            free_page_reporting_shortfall(true, 128 * GIB_MIB, 9, 65_530),
            Some(MapCountShortfall {
                needed,
                max_map_count: 65_530,
                order: 9
            })
        );
        // Ubuntu 24.04's default holds it, and the exact count is enough.
        assert_eq!(
            free_page_reporting_shortfall(true, 128 * GIB_MIB, 9, 1_048_576),
            None
        );
        assert_eq!(
            free_page_reporting_shortfall(true, 128 * GIB_MIB, 9, needed),
            None
        );
        assert!(free_page_reporting_shortfall(true, 128 * GIB_MIB, 9, needed - 1).is_some());
        // At 16 KiB blocks even Ubuntu's default is short.
        assert!(free_page_reporting_shortfall(true, 128 * GIB_MIB, 2, 1_048_576).is_some());
        // A guest that does not report free pages adds no mappings.
        assert_eq!(
            free_page_reporting_shortfall(false, 128 * GIB_MIB, 0, 1),
            None
        );
    }

    /// A File-backend restore that free page reporting could take past vm.max_map_count
    /// restores through copy-mode UFFD instead, so a cache hit does not panic where its
    /// cold boot ran. An implicit minor-mode server becomes a copy-mode one, and only a
    /// minor-mode serve, whose clones have no other transport, is refused.
    #[test]
    fn a_restore_past_the_map_count_runs_in_copy_mode_or_is_refused() {
        let shortfall = MapCountShortfall {
            needed: 69_632,
            max_map_count: 65_530,
            order: 9,
        };
        assert_eq!(
            direct_restore_memory(false, false, false, false, Some(shortfall)),
            DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::MapCount(shortfall))
        );
        assert_eq!(
            direct_restore_memory(false, false, false, false, None),
            DirectRestoreMemory::File
        );
        // Restores that already page in through UFFD keep their reason.
        assert_eq!(
            direct_restore_memory(false, true, false, false, Some(shortfall)),
            DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Nv2)
        );
        assert_eq!(
            direct_restore_memory(false, false, true, false, Some(shortfall)),
            DirectRestoreMemory::ImplicitUffd(ImplicitUffdReason::Forced)
        );

        let minor = UffdBacking::Minor { hugepages: false };
        assert_eq!(
            backing_within_map_count(minor, Some(shortfall)),
            UffdBacking::Copy
        );
        assert_eq!(backing_within_map_count(minor, None), minor);
        assert_eq!(
            backing_within_map_count(UffdBacking::Copy, Some(shortfall)),
            UffdBacking::Copy
        );

        let error = ensure_minor_within_map_count(minor, Some(shortfall), "serve it in copy mode")
            .expect_err("a minor-mode restore past the sysctl must be refused")
            .to_string();
        for part in [
            "vm.max_map_count is 65530",
            "sysctl -w vm.max_map_count=69632",
            "page_reporting_order 9",
            "serve it in copy mode",
        ] {
            assert!(error.contains(part), "{part:?} missing from {error:?}");
        }
        ensure_minor_within_map_count(minor, None, "").unwrap();
        ensure_minor_within_map_count(UffdBacking::Copy, Some(shortfall), "").unwrap();
    }

    /// The sysctl is read only for a snapshot whose guest reports free pages, the recorded
    /// order is used, and a snapshot without one is taken to hold the default.
    #[test]
    fn restore_map_count_shortfall_uses_the_recorded_order() {
        let mut meta = metadata_fixture();
        meta.memory_mib = 128 * GIB_MIB;
        assert_eq!(
            restore_map_count_shortfall_with(&meta, meta.memory_mib, || panic!(
                "a guest without free page reporting needs no sysctl"
            ))
            .unwrap(),
            None
        );

        meta.balloon_free_page_reporting = true;
        let shortfall = restore_map_count_shortfall_with(&meta, meta.memory_mib, || Ok(65_530))
            .unwrap()
            .expect("the default order is short at the kernel default");
        assert_eq!(
            shortfall.order,
            crate::storage::snapshot::DEFAULT_PAGE_REPORTING_ORDER
        );
        assert_eq!(
            restore_map_count_shortfall_with(&meta, meta.memory_mib, || Ok(1_048_576)).unwrap(),
            None
        );

        meta.page_reporting_order = Some(2);
        let shortfall = restore_map_count_shortfall_with(&meta, meta.memory_mib, || Ok(1_048_576))
            .unwrap()
            .expect("16 KiB blocks are short at Ubuntu's default");
        assert_eq!(shortfall.order, 2);
        assert_eq!(
            shortfall.needed,
            free_page_reporting_mappings(128 * GIB_MIB, 2)
        );

        assert!(
            restore_map_count_shortfall_with(&meta, meta.memory_mib, || {
                anyhow::bail!("unreadable")
            })
            .is_err()
        );
    }

    /// Every restore that can split guest memory checks the map count before it chooses
    /// a transport: the direct restore before `direct_restore_memory`, whose choice and the
    /// implicit server's mode both take the result, a clone of a serve before it asks for
    /// the minor backend, and a minor-mode serve before it starts its server.
    #[test]
    fn restores_check_the_map_count_before_choosing_a_transport() {
        let source = include_str!("snapshot.rs");
        let body = |from: &str, to: &str| {
            let start = source.find(from).unwrap_or_else(|| panic!("no {from}"));
            let end = source[start..]
                .find(to)
                .unwrap_or_else(|| panic!("{to} no longer follows {from}"));
            &source[start..start + end]
        };
        let ordered = |body: &str, first: &str, then: &str| {
            let first_at = body.find(first).unwrap_or_else(|| panic!("no {first}"));
            let then_at = body.find(then).unwrap_or_else(|| panic!("no {then}"));
            assert!(first_at < then_at, "{first} must come before {then}");
        };

        let run = body(
            "async fn cmd_snapshot_run_inner(",
            "\n/// What a VMM exit means for the clone's report.",
        );
        let explicit = &run[run
            .find("else if let Some(ref uffd_socket_path) = uffd_socket")
            .expect("no explicit UFFD branch")..];
        ordered(
            explicit,
            "ensure_minor_within_map_count(",
            "MemoryBackend::UffdMinor {",
        );
        let direct = &explicit[explicit
            .find("let nv2 = runtime_config")
            .expect("no direct restore branch")..];
        ordered(
            direct,
            "restore_map_count_shortfall(",
            "direct_restore_memory(",
        );
        let choice = &direct[direct.find("direct_restore_memory(").unwrap()..];
        let call = &choice[..choice.find(");").unwrap()];
        assert!(
            call.contains("map_count"),
            "direct_restore_memory is not given the map count: {call}"
        );
        ordered(
            direct,
            "backing_within_map_count(backing, map_count)",
            "UffdServer::new(",
        );

        let serve = body("async fn cmd_snapshot_serve(", "\n/// ");
        ordered(serve, "ensure_minor_within_map_count(", "UffdServer::new(");
    }

    /// MINOR maps the snapshot memfd MAP_PRIVATE, which brings back the first-write
    /// copy-on-write, so an NV2 guest copies whatever mode was requested, with or
    /// without hugepages.
    #[test]
    fn nv2_restore_copies_even_when_minor_is_requested() {
        let minor = UffdBacking::Minor { hugepages: false };
        let huge_minor = UffdBacking::Minor { hugepages: true };
        assert_eq!(uffd_backing_for(minor, true), UffdBacking::Copy);
        assert_eq!(uffd_backing_for(huge_minor, true), UffdBacking::Copy);
        // Other guests keep the requested mode.
        assert_eq!(uffd_backing_for(minor, false), minor);
        assert_eq!(uffd_backing_for(huge_minor, false), huge_minor);
    }

    /// `snapshot serve --uffd-mode minor` on an NV2 snapshot would hand its clones a
    /// UffdMinor backend; it serves copy mode instead.
    #[test]
    fn nv2_snapshot_serve_copies_even_when_minor_is_requested() {
        let minor = UffdBacking::Minor { hugepages: false };
        let served = serve_uffd_backing(minor, Some("nested"), |name| {
            assert_eq!(name, "nested");
            Ok(Some(nv2_kernel_profile()))
        });
        assert_eq!(served.unwrap(), (UffdBacking::Copy, true));

        let served = serve_uffd_backing(minor, None, |name| {
            assert_eq!(name, "default");
            Ok(Some(crate::setup::KernelProfile::default()))
        });
        assert_eq!(served.unwrap(), (minor, false));
    }

    /// A clone of a snapshot whose profile defines neither a Firecracker of its own nor
    /// Firecracker arguments takes the default profile's arguments
    /// (`snapshot_restore_runtime_config_with`). When those carry `--enable-nv2` the
    /// clone is an NV2 guest, so `snapshot serve` has to serve it in copy mode too.
    #[test]
    fn a_profile_inheriting_nv2_arguments_from_default_is_served_in_copy_mode() {
        let minor = UffdBacking::Minor { hugepages: false };
        let served = serve_uffd_backing(minor, Some("btrfs"), |name| {
            Ok(Some(match name {
                "btrfs" => crate::setup::KernelProfile::default(),
                "default" => nv2_kernel_profile(),
                other => panic!("unexpected profile {other}"),
            }))
        });
        assert_eq!(served.unwrap(), (UffdBacking::Copy, true));
    }

    /// The VMM as the output handshake sees it, scripted.
    struct HandshakeFake {
        liveness: Box<dyn FnMut() -> Result<Option<std::process::ExitStatus>> + Send>,
        kills: usize,
    }

    impl crate::commands::podman::Killable for HandshakeFake {
        fn start_kill(&mut self) -> Result<()> {
            self.kills += 1;
            Ok(())
        }
    }

    impl super::HandshakeVmm for HandshakeFake {
        fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
            (self.liveness)()
        }
    }

    fn fake(
        liveness: impl FnMut() -> Result<Option<std::process::ExitStatus>> + Send + 'static,
    ) -> HandshakeFake {
        HandshakeFake {
            liveness: Box::new(liveness),
            kills: 0,
        }
    }

    fn idle_watchdog() -> crate::commands::podman::PoweroffWatchdog {
        crate::commands::podman::PoweroffWatchdog::new(
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            crate::commands::podman::GUEST_POWEROFF_DEADLINE,
        )
    }

    #[tokio::test]
    async fn restored_output_sender_drop_fails_the_handshake() {
        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        drop(sender);
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut liveness = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(60),
            Duration::from_secs(1),
        );
        let mut vmm =
            fake(|| panic!("liveness must not be polled before an already-dropped sender"));

        let error = wait_for_restored_output(
            "vm-test",
            &mut receiver,
            &cancel,
            &mut liveness,
            &mut idle_watchdog(),
            &mut vmm,
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("output listener ended before the restored guest connected"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn restored_output_handshake_fails_when_vmm_already_exited() {
        use std::os::unix::process::ExitStatusExt;

        let (_sender, mut receiver) = tokio::sync::oneshot::channel();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut liveness =
            tokio::time::interval_at(tokio::time::Instant::now(), Duration::from_secs(1));
        let mut vmm = fake(|| Ok(Some(std::process::ExitStatus::from_raw(1 << 8))));

        let error = wait_for_restored_output(
            "vm-test",
            &mut receiver,
            &cancel,
            &mut liveness,
            &mut idle_watchdog(),
            &mut vmm,
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("VM exited before fc-agent output connected"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn restored_output_handshake_fails_when_vmm_liveness_check_errors() {
        let (_sender, mut receiver) = tokio::sync::oneshot::channel();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut liveness =
            tokio::time::interval_at(tokio::time::Instant::now(), Duration::from_secs(1));
        let mut vmm = fake(|| Err(anyhow::anyhow!("pidfd unavailable")));

        let error = wait_for_restored_output(
            "vm-test",
            &mut receiver,
            &cancel,
            &mut liveness,
            &mut idle_watchdog(),
            &mut vmm,
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("checking VM liveness before fc-agent output connected"),
            "unexpected error: {error:#}"
        );
        assert!(format!("{error:#}").contains("pidfd unavailable"));
    }

    /// #1006: a container that exits before the output handshake completes, in a guest that
    /// then never powers off and never connects its output, does not hold the handshake for
    /// ever. The power-off watchdog's deadline passes, the VMM is killed once, and the wait
    /// reports that kill rather than a failure.
    #[tokio::test]
    async fn restored_output_handshake_ends_at_the_poweroff_deadline_after_the_container_exits() {
        let (_sender, mut receiver) = tokio::sync::oneshot::channel();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut liveness = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(50),
            Duration::from_millis(50),
        );
        // The guest is wedged: alive, never connecting.
        let mut vmm = fake(|| Ok(None));
        let exited = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut watchdog =
            crate::commands::podman::PoweroffWatchdog::new(exited, Duration::from_millis(300));

        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            wait_for_restored_output(
                "vm-test",
                &mut receiver,
                &cancel,
                &mut liveness,
                &mut watchdog,
                &mut vmm,
            ),
        )
        .await
        .expect(
            "the handshake waited past the power-off deadline for a guest whose container exited",
        )
        .unwrap();
        assert_eq!(outcome, super::OutputHandshake::WatchdogKilled);
        assert_eq!(vmm.kills, 1, "the VMM was not killed exactly once");
    }

    #[test]
    fn serve_ready_record_fields_are_a_stable_contract() {
        // Scripts poll serve stdout for this exact line; renaming or removing
        // a field breaks them silently. Adding fields is fine.
        let record = serve_ready_record(
            "warm-tested",
            4242,
            std::path::Path::new("/mnt/fcvm-btrfs/uffd-warm-tested-4242-77.sock"),
            "minor",
            true,
            Some((18979, 18979 * 4096)),
        );
        assert_eq!(record["status"], "serving");
        assert_eq!(record["snapshot"], "warm-tested");
        assert_eq!(record["serve_pid"], 4242);
        assert_eq!(record["uffd_mode"], "minor");
        assert_eq!(record["prefetch"], true);
        assert_eq!(record["working_set_pages"], 18979);
        assert_eq!(record["working_set_bytes"], 18979u64 * 4096);
        assert!(record["socket"].as_str().unwrap().ends_with(".sock"));

        // No recorded set (prefetch off or first serve): explicit nulls, not
        // absent keys, so consumers can distinguish "no set" from "old fcvm".
        let bare = serve_ready_record(
            "s",
            1,
            std::path::Path::new("/tmp/x.sock"),
            "copy",
            false,
            None,
        );
        assert!(bare["working_set_pages"].is_null());
        assert!(bare["working_set_bytes"].is_null());
    }

    #[test]
    fn restored_record_fields_are_a_stable_contract() {
        // Harnesses poll clone stdout for this exact line; renaming or
        // removing a field breaks them silently. Adding fields is fine.
        let record = restored_record(
            "clone1",
            "warm-tested",
            "vm-abc123",
            "uffd",
            "firecracker",
            407,
            Some(r#"{"total_ms":407,"exec_rebind_ms":12}"#),
        );
        assert_eq!(record["status"], "restored");
        assert_eq!(record["name"], "clone1");
        assert_eq!(record["snapshot"], "warm-tested");
        assert_eq!(record["vm_id"], "vm-abc123");
        // `backend` is the memory transport (the benchmark arm vocabulary);
        // `hypervisor` names the VMM, so a cloud-hypervisor file restore is
        // distinguishable from a firecracker one.
        assert_eq!(record["backend"], "uffd");
        assert_eq!(record["hypervisor"], "firecracker");
        assert_eq!(record["ack_ms"], 407);
        // Parseable telemetry embeds as JSON, so consumers index into it
        // without a second parse.
        assert_eq!(record["guest_phases"]["total_ms"], 407);

        // Unparseable telemetry is kept raw, not dropped: a lossy record
        // would hide the agent bug that produced it.
        let raw = restored_record(
            "c",
            "s",
            "v",
            "file",
            "cloud-hypervisor",
            1,
            Some("not json"),
        );
        assert_eq!(raw["guest_phases"], "not json");
        assert_eq!(raw["hypervisor"], "cloud-hypervisor");

        // No telemetry at all is null, distinguishable from a parse failure.
        let none = restored_record("c", "s", "v", "uffd-file", "firecracker", 1, None);
        assert!(none["guest_phases"].is_null());
    }

    #[tokio::test]
    async fn restore_completion_timeout_fails_with_generation_and_phase() {
        let (_sender, mut receiver) = tokio::sync::oneshot::channel::<Result<Option<String>>>();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut liveness = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(60),
            Duration::from_secs(1),
        );

        let error = wait_for_restore_completion(
            "vm-test",
            "expected-generation",
            &mut receiver,
            &cancel,
            Duration::ZERO,
            &mut liveness,
            None,
            || -> Result<Option<std::process::ExitStatus>> {
                panic!("liveness must not be polled before an immediate ACK timeout")
            },
        )
        .await
        .expect_err("a missing exact restore ACK must fail closed");
        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.contains("phase=await-ack"),
            "timeout must identify its phase: {diagnostic}"
        );
        assert!(
            diagnostic.contains("expected_epoch=expected-generation"),
            "timeout must identify the expected generation: {diagnostic}"
        );
        assert!(
            diagnostic.contains("observed_epoch=<none>"),
            "timeout must identify that no generation was observed: {diagnostic}"
        );
    }

    async fn assert_restore_consumer_waits_for_ack(consumer: &'static str) {
        let (sender, mut receiver) = tokio::sync::oneshot::channel::<Result<Option<String>>>();
        let cancel = tokio_util::sync::CancellationToken::new();
        let published = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let published_after_ack = published.clone();
        let (waiting_tx, waiting_rx) = tokio::sync::oneshot::channel();

        let waiter = tokio::spawn(async move {
            let mut liveness = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(60),
                Duration::from_secs(1),
            );
            waiting_tx
                .send(())
                .expect("test must observe the consumer enter the ACK gate");
            let acknowledged = wait_for_restore_completion(
                "vm-test",
                "restore-generation",
                &mut receiver,
                &cancel,
                Duration::from_secs(60),
                &mut liveness,
                None,
                || -> Result<Option<std::process::ExitStatus>> {
                    panic!("liveness must not run during an in-process ACK test")
                },
            )
            .await
            .expect("matching restore ACK should release the consumer");
            assert!(matches!(acknowledged, RestoreAck::Acked { .. }));
            published_after_ack.store(true, std::sync::atomic::Ordering::Release);
        });

        waiting_rx
            .await
            .expect("consumer task stopped before entering the ACK gate");
        tokio::task::yield_now().await;
        assert!(
            !published.load(std::sync::atomic::Ordering::Acquire),
            "{consumer} ran before the exact restore ACK"
        );
        sender
            .send(Ok(None))
            .expect("consumer must retain the restore ACK receiver");
        waiter.await.expect("consumer task panicked");
        assert!(
            published.load(std::sync::atomic::Ordering::Acquire),
            "{consumer} did not run after the exact restore ACK"
        );
    }

    #[tokio::test]
    async fn tty_lifecycle_publication_waits_for_exact_restore_ack() {
        assert_restore_consumer_waits_for_ack("TTY lifecycle publication").await;
    }

    #[tokio::test]
    async fn clone_exec_invocation_waits_for_exact_restore_ack() {
        assert_restore_consumer_waits_for_ack("clone --exec invocation").await;
    }
}

#[cfg(test)]
mod setup_failure_error_tests {
    use super::{setup_failure_error, CleanupFailure};

    const REASON: &str =
        "the VM's memory did not arrive: the VM has waited 60 s for the page at 25624576";

    /// #2783: the memory server's failure is the cause of a failed load, not a failed cleanup,
    /// and the load's error chain already carries it.
    #[test]
    fn a_memory_servers_failure_is_not_reported_as_a_cleanup_failure_or_twice() {
        let load = anyhow::anyhow!("loading snapshot: connection closed")
            .context(format!("the memory server killed this clone: {REASON}"));
        let cleanup = Err(CleanupFailure {
            server: Some(REASON.to_string()),
            steps: vec![],
        });
        let message = format!("{:#}", setup_failure_error(load, cleanup));
        assert!(!message.contains("cleanup also failed"), "{message}");
        assert_eq!(message.matches(REASON).count(), 1, "{message}");
    }

    /// A failed teardown step is still reported, apart from the cause.
    #[test]
    fn a_failed_teardown_step_is_still_reported_as_a_cleanup_failure() {
        let load = anyhow::anyhow!("loading snapshot failed");
        let cleanup = Err(CleanupFailure {
            server: None,
            steps: vec!["removing the VM's directories after failed clone setup: busy".into()],
        });
        let message = format!("{:#}", setup_failure_error(load, cleanup));
        assert!(
            message.contains("cleanup also failed: removing the VM's directories"),
            "{message}"
        );
    }

    /// A server failure the error does not carry is added once, as a cause.
    #[test]
    fn a_server_failure_the_error_lacks_is_added_once() {
        let load = anyhow::anyhow!("loading snapshot failed");
        let cleanup = Err(CleanupFailure {
            server: Some(REASON.to_string()),
            steps: vec![],
        });
        let message = format!("{:#}", setup_failure_error(load, cleanup));
        assert_eq!(message.matches(REASON).count(), 1, "{message}");
        assert!(!message.contains("cleanup also failed"), "{message}");
    }
}

#[cfg(test)]
mod watchdog_exit_classification_tests {
    use super::clone_failure_after_vmm_exit;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn killed() -> anyhow::Result<ExitStatus> {
        Ok(ExitStatus::from_raw(9)) // SIGKILL
    }

    /// The watchdog's own SIGKILL of a guest that would not power off is not a clone failure.
    #[test]
    fn a_vmm_the_watchdog_killed_is_not_a_failure() {
        assert_eq!(
            clone_failure_after_vmm_exit(&killed(), false, true, None),
            None
        );
    }

    /// #1007: a memory server that killed the VMM for faults it could not serve recorded why
    /// before it signalled. That kill is a failure even when the watchdog's kill also landed,
    /// which, being idempotent on an already signalled child, reported success.
    #[test]
    fn a_vmm_its_memory_server_killed_is_a_failure_even_after_a_watchdog_kill() {
        let reason = clone_failure_after_vmm_exit(
            &killed(),
            false,
            true,
            Some("UFFDIO_COPY failed".to_string()),
        )
        .expect("the server's kill was taken for the watchdog's");
        assert!(reason.contains("UFFDIO_COPY failed"), "{reason}");
    }

    /// #3224: an `--exec` connection ends a moment before the VMM can be reaped. The exit is
    /// put in the error, where `reason_for_error` finds it, as the two restore handshakes do
    /// with the exit they see. A VMM that runs on leaves the error as it was.
    #[tokio::test(start_paused = true)]
    async fn an_error_that_the_vmms_exit_caused_holds_that_exit() {
        use super::{with_the_vmms_exit, VmmExited};
        let sigbus = ExitStatus::from_raw(149 << 8);
        let closed = || anyhow::anyhow!("exec connection closed");
        let exit = async {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            Ok(sigbus)
        };
        let error = with_the_vmms_exit(closed(), exit).await;
        assert_eq!(error.downcast_ref::<VmmExited>().unwrap().0, sigbus);
        assert!(format!("{error:#}").contains("exec connection closed"));
        let error = with_the_vmms_exit(closed(), std::future::pending()).await;
        assert_eq!(format!("{error:#}"), "exec connection closed");

        let (_sender, mut acknowledged) = tokio::sync::oneshot::channel();
        let mut liveness = tokio::time::interval(std::time::Duration::from_secs(1));
        let error = super::wait_for_restore_completion(
            "vm-test",
            "epoch",
            &mut acknowledged,
            &tokio_util::sync::CancellationToken::new(),
            std::time::Duration::from_secs(60),
            &mut liveness,
            None,
            || Ok(Some(sigbus)),
        )
        .await
        .unwrap_err();
        assert_eq!(error.downcast_ref::<VmmExited>().unwrap().0, sigbus);
    }

    /// #3224: Firecracker catches SIGBUS and exits with 149, so the status shows no signal.
    /// Whatever the container had reported, that clone did not finish, and the watchdog's kill
    /// of a VMM that had already ended this way does not excuse it. An orderly end is 0 or 1.
    #[test]
    fn a_vmm_that_ended_on_a_caught_signal_is_a_failure() {
        let exited = |code: i32| Ok(ExitStatus::from_raw(code << 8));
        for watchdog_killed in [false, true] {
            for code in [148, 149, 150, 151, 154, 156, 157] {
                let reason =
                    clone_failure_after_vmm_exit(&exited(code), false, watchdog_killed, None);
                assert!(
                    reason.is_some(),
                    "exit status {code} reads as a clone that finished"
                );
            }
            for code in [0, 1] {
                let reason =
                    clone_failure_after_vmm_exit(&exited(code), false, watchdog_killed, None);
                assert_eq!(reason, None, "an orderly end with {code}");
            }
        }
        let reason = clone_failure_after_vmm_exit(&exited(149), false, false, None).unwrap();
        assert!(reason.contains("SIGBUS"), "{reason}");
    }

    /// The memory server ends a VMM with SIGKILL, so a load whose VMM exited on a signal it
    /// caught does not suggest the server. An exit that does not say keeps the suggestion.
    #[test]
    fn a_load_a_crashed_vmm_never_answered_does_not_suggest_its_memory_server() {
        let line = |status: ExitStatus| {
            let error = anyhow::anyhow!("connection closed before message completed")
                .context(super::super::common::LOADING_SNAPSHOT)
                .context(super::VmmExited(status));
            let error = super::restore_failure_with_its_memory_server(error, None, Some(4242));
            format!("{error:#}")
        };
        for code in [148, 149, 150, 151, 154, 156, 157] {
            let line = line(ExitStatus::from_raw(code << 8));
            assert!(!line.contains("memory server"), "{line}");
        }
        for status in [ExitStatus::from_raw(9), ExitStatus::from_raw(1 << 8)] {
            let line = line(status);
            assert!(line.contains("If the memory server"), "{line}");
        }
    }

    /// The explanation of SIGBUS is for a VMM that ended on SIGBUS: a SIGSEGV has no missing
    /// page behind it.
    #[test]
    fn only_a_vmm_that_ended_on_sigbus_is_told_what_sigbus_means() {
        let exited = |code: i32| Ok(ExitStatus::from_raw(code << 8));
        let reason = |code| {
            clone_failure_after_vmm_exit(&exited(code), false, false, None).expect("a failure")
        };
        assert!(reason(149).contains("On SIGBUS"), "{}", reason(149));
        for code in [148, 150, 151, 154, 156, 157] {
            assert!(!reason(code).contains("SIGBUS"), "{}", reason(code));
        }
        assert!(reason(150).contains("SIGSEGV"), "{}", reason(150));
    }

    /// The same signal with no watchdog behind it is still reported.
    #[test]
    fn a_vmm_killed_by_someone_else_is_still_a_failure() {
        assert!(clone_failure_after_vmm_exit(&killed(), false, false, None).is_some());
    }

    /// The loop must consult the watchdog, kill through it, classify the exit with the flag it
    /// sets, and rearm where it relaunches a rebooted guest. No fake hypervisor can drive the
    /// restore loop, so the wiring is pinned by its source.
    #[test]
    fn the_restore_loop_uses_the_watchdog_and_rearms_it_on_relaunch() {
        let source = include_str!("snapshot.rs");
        let start = source
            .find("let mut watchdog = super::podman::PoweroffWatchdog::new(")
            .expect("no watchdog");
        let end = source[start..]
            .find("fn clone_failure_after_vmm_exit")
            .expect("classifier not found after the loop");
        let body = &source[start..start + end];
        assert!(body.contains("watchdog.expired()"), "no watchdog arm");
        assert!(
            body.contains(".fire(vm_manager.as_mut())"),
            "the arm does not kill the VMM"
        );
        assert!(
            body.split_whitespace().collect::<String>().contains(
                "crate::uffd::failure::reason_after_exit(&data_dir,&status,serve_pid.is_some()||implicit_uffd_handle.is_some(),).await;clone_failure=clone_failure_after_vmm_exit(&status,guest_rebooted,watchdog_killed,served_failure,"
            ),
            "the exit is not classified with the watchdog flag and the server's recorded failure"
        );
        assert!(
            body.contains("watchdog.rearm();\n                        watchdog_killed = false;"),
            "relaunch does not rearm"
        );
    }

    /// A restore that failed says what its memory server had to do with it: the reason the
    /// server recorded; or, when the load of a clone of a `snapshot serve` got no answer and
    /// nothing was recorded, where to look. Any other failure is left as it is.
    #[test]
    fn a_failed_restore_names_its_memory_server_s_part() {
        let died_under_the_load = || {
            anyhow::anyhow!(
                "client error (SendRequest): connection closed before message completed"
            )
            .context(super::super::common::LOADING_SNAPSHOT)
        };
        let recorded = super::restore_failure_with_its_memory_server(
            died_under_the_load(),
            Some("at its concurrent-clone cap of 1".into()),
            Some(4242),
        );
        assert!(
            format!("{recorded:#}")
                .starts_with("the memory server killed this clone: at its concurrent-clone cap"),
            "{recorded:#}"
        );

        let unrecorded = format!(
            "{:#}",
            super::restore_failure_with_its_memory_server(died_under_the_load(), None, Some(4242))
        );
        // Firecracker's death or the request's timeout looks the same from here, so the
        // server's kill is named as a possibility.
        assert!(
            !unrecorded.contains("for killing it"),
            "the message says the memory server killed the clone, which is not known: \
             {unrecorded}"
        );
        for expected in [
            "the snapshot load got no answer from Firecracker. If the memory server",
            "killed this clone's VMM, it recorded no reason",
            "serve PID 4242",
            "see the serve log",
            "concurrent-clone cap",
            crate::uffd::MAX_CLONES_ENV,
            "connection closed before message completed",
        ] {
            assert!(
                unrecorded.contains(expected),
                "no {expected:?} in: {unrecorded}"
            );
        }

        // Every result that can end the clone's start with an error takes the reason, and the
        // two that come after the load look for the VMM's own exit first.
        let source: String = include_str!("snapshot.rs").split_whitespace().collect();
        for (result, before) in [
            ("setup_result", "Err(error)=>"),
            (
                "exec_result",
                "Err(error)ifserved&&!exec_interrupted=>{leterror=with_the_vmms_exit(error,vm_manager.wait()).await;",
            ),
            (
                "verify_result",
                "Err(error)ifserved=>{leterror=with_the_vmms_exit(error,vm_manager.wait()).await;",
            ),
        ] {
            let taken = format!(
                "let{result}=match{result}{{{before}Err({}(error).await)",
                "with_the_servers_reason"
            );
            assert!(source.contains(&taken), "{result} loses the reason");
        }

        // No memory server of its own to look at: a File restore.
        let direct =
            super::restore_failure_with_its_memory_server(died_under_the_load(), None, None);
        assert!(!format!("{direct:#}").contains("serve log"), "{direct:#}");
        // A load Firecracker answered was not ended by a kill.
        let answered = anyhow::Error::new(crate::firecracker::api::ApiRefusal {
            status: hyper::StatusCode::BAD_REQUEST,
            reply: "Load snapshot error".into(),
        })
        .context(super::super::common::LOADING_SNAPSHOT);
        let answered = super::restore_failure_with_its_memory_server(answered, None, Some(4242));
        assert!(
            !format!("{answered:#}").contains("serve log"),
            "{answered:#}"
        );
        // A failure before or after the load.
        let elsewhere = anyhow::anyhow!("no such device").context("creating the TAP device");
        let elsewhere = super::restore_failure_with_its_memory_server(elsewhere, None, Some(4242));
        assert!(
            !format!("{elsewhere:#}").contains("serve log"),
            "{elsewhere:#}"
        );
    }

    /// #3224: the output handshake's watchdog can kill a VMM that had ended on SIGBUS already.
    /// Its server's reason is waited for as in the supervision loop.
    #[test]
    fn a_handshake_kill_waits_for_the_memory_servers_reason() {
        let source: String = include_str!("snapshot.rs").split_whitespace().collect();
        let kill = format!(
            "clone_failure_after_vmm_exit(&status,false,true,{}(&data_dir,&status,served).await,)",
            "crate::uffd::failure::reason_after_exit"
        );
        assert!(source.contains(&kill), "the reason is read once");
    }

    /// #3224: a signal that arrives during the wait for the reason does not turn an `--exec`
    /// run whose VMM had died into a success.
    #[test]
    fn an_exec_run_is_interrupted_only_by_a_signal_before_its_failure() {
        let source: String = include_str!("snapshot.rs").split_whitespace().collect();
        let read = source
            .find(concat!("letexec_interrupted", "=cancel.is_cancelled();"))
            .unwrap();
        let wait = source
            .find(concat!("letexec_result", "=matchexec_result{"))
            .unwrap();
        assert!(read < wait);
    }

    /// A clone run without `--name` gets a name that is valid for every valid snapshot name
    /// and does not repeat across clones of one snapshot: names are unique among live VMs,
    /// so a repeat refuses the second clone.
    #[test]
    fn generated_clone_names_are_valid_and_do_not_repeat() {
        use crate::commands::snapshot::default_clone_name;
        for len in 1..=128 {
            let tag: String = "a.b-c_d".chars().cycle().take(len).collect();
            crate::storage::snapshot::validate_snapshot_name(&tag).unwrap();
            let name = default_clone_name(&tag, &crate::state::generate_vm_id());
            crate::state::validate_vm_name(&name)
                .unwrap_or_else(|e| panic!("tag of {len} characters gave {name:?}: {e}"));
        }
        for tag in ["-x", ".x", "..x", "_"] {
            let name = default_clone_name(tag, &crate::state::generate_vm_id());
            crate::state::validate_vm_name(&name)
                .unwrap_or_else(|e| panic!("tag {tag:?} gave {name:?}: {e}"));
        }
        let mut seen = std::collections::HashSet::new();
        for _ in 0..2000 {
            let name = default_clone_name("golden", &crate::state::generate_vm_id());
            assert!(
                seen.insert(name.clone()),
                "{name} repeated within 2000 clones"
            );
        }
    }

    /// A clone leases its loopback address before it claims its name, so its first state
    /// carries the address: the restore's published port listens on it before the state
    /// is written again, and `test_lifecycle_interleave_early_connection_cannot_poison_restored_ingress`
    /// reads the address from the state at that point. Nothing after the claim leases one.
    #[test]
    fn a_clone_leases_its_loopback_address_before_its_name_claim() {
        let source = include_str!("snapshot.rs");
        let body = &source[source.find("async fn cmd_snapshot_run_inner(").unwrap()..];
        let lease = body
            .find(".lease_loopback_ip_for_claim(&mut vm_state)")
            .expect("snapshot run leases the clone's loopback address");
        let claim = body
            .find(".claim_name(&mut vm_state)")
            .expect("snapshot run claims the clone's name");
        let kept = body.find("lease.keep();").expect("the lease is kept");
        assert!(lease < claim && claim < kept);
        let end = claim
            + body[claim..]
                .find("\nasync fn ")
                .unwrap_or(body.len() - claim);
        assert!(
            !body[claim..end].contains("allocate_loopback_ip("),
            "an address leased after the name claim is in no state until the next write"
        );
    }

    /// Every error after the clone claims its name must go through `setup_try!`, which
    /// deletes the claimed state; a bare `?` there would leave the name held by a VM that
    /// never started.
    #[test]
    fn clone_setup_errors_after_the_name_claim_go_through_cleanup() {
        let source = include_str!("snapshot.rs");
        let start = source
            .find(".claim_name(&mut vm_state)")
            .expect("snapshot run claims the clone's name");
        let end = start
            + source[start..]
                .find("failpoint::hit_async(\"restore.pre_resume\")")
                .expect("the restore.pre_resume failpoint follows the claim");
        let bare: Vec<&str> = source[start..end]
            .lines()
            .filter(|line| {
                let code = line.split("//").next().unwrap_or("");
                code.trim_end().ends_with("?;") && !code.contains("setup_try!")
            })
            .collect();
        assert!(bare.is_empty(), "bare `?` after the name claim: {bare:#?}");
    }

    /// A failed watchdog kill must reach the common cleanup (task aborts, cleanup_vm), which a `?`
    /// out of the arm would skip; it is recorded as the clone's failure instead (Codex on #1004).
    #[test]
    fn a_failed_watchdog_kill_goes_through_cleanup() {
        let source = include_str!("snapshot.rs");
        // The supervision loop's arm. The output handshake's arm returns its error to the
        // caller, whose match on the handshake's result routes it through the same cleanup.
        let loop_start = source
            .find("let mut watchdog_killed = false;")
            .expect("no supervision loop");
        let arm_start = loop_start
            + source[loop_start..]
                .find("_ = watchdog.expired() => {")
                .expect("no watchdog arm");
        let arm = &source[arm_start
            ..arm_start
                + source[arm_start..]
                    .find("watchdog_killed = true;")
                    .expect("arm never marks the kill")];
        assert!(
            !arm.contains("?;"),
            "the watchdog arm returns past cleanup with `?`: {arm}"
        );
        assert!(
            arm.contains("clone_failure = Some("),
            "a failed kill is not recorded as the clone's failure: {arm}"
        );
    }

    /// A successful kill requests termination; it does not establish how the VMM exited. When
    /// `wait()` itself failed, the clone must still report that (CodeRabbit on #1004).
    #[test]
    fn a_watchdog_kill_does_not_hide_a_failed_wait() {
        let failed_wait: anyhow::Result<ExitStatus> = Err(anyhow::anyhow!("process not running"));
        let reason = clone_failure_after_vmm_exit(&failed_wait, false, true, None);
        assert!(
            reason.is_some_and(|r| r.contains("could not determine how the VMM exited")),
            "a watchdog kill followed by a wait error reported the clone as finished"
        );
    }

    #[test]
    fn a_guest_reboot_is_not_a_failure() {
        assert_eq!(
            clone_failure_after_vmm_exit(&killed(), true, false, None),
            None
        );
    }
}

#[cfg(test)]
mod serve_shutdown_tests {
    use super::stop_clone_if_still_served;
    use crate::state::{StateManager, VmState};

    async fn clone_state(
        dir: &std::path::Path,
        vm_id: &str,
        serve_pid: Option<u32>,
    ) -> StateManager {
        let manager = StateManager::new(dir.to_path_buf());
        manager.init().await.unwrap();
        let mut state = VmState::new(vm_id.to_string(), "alpine".to_string(), 1, 128);
        state.pid = Some(std::process::id());
        state.config.serve_pid = serve_pid;
        manager.save_state(&state).await.unwrap();
        manager
    }

    /// A serve shutdown signals a listed clone only while the clone's state, read under its
    /// lock, still names that server. A clone that cleared `serve_pid` before relaunching
    /// after a guest reboot gets no signal (#1078); one that still names the server does.
    #[tokio::test]
    async fn the_serve_shutdown_signals_only_a_clone_that_still_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let manager = clone_state(dir.path(), "vm-detached", Some(4242)).await;
        // The clone's guest rebooted after the shutdown listed it.
        manager
            .update_state("vm-detached", |state| state.config.serve_pid = None)
            .await
            .unwrap();
        let mut signalled = Vec::new();
        let stopped = stop_clone_if_still_served(
            &manager,
            "vm-detached",
            4242,
            |_| true,
            |pid| {
                signalled.push(pid);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(stopped, None);
        assert!(
            signalled.is_empty(),
            "a detached clone was signalled: {signalled:?}"
        );

        let dir = tempfile::tempdir().unwrap();
        let manager = clone_state(dir.path(), "vm-served", Some(4242)).await;
        let mut signalled = Vec::new();
        let stopped = stop_clone_if_still_served(
            &manager,
            "vm-served",
            4242,
            |_| true,
            |pid| {
                signalled.push(pid);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(stopped, Some(std::process::id()));
        assert_eq!(signalled, vec![std::process::id()]);

        // Another server's clone, and a recorded PID that is no longer an fcvm process, are
        // left alone.
        let mut signalled = Vec::new();
        let other = stop_clone_if_still_served(
            &manager,
            "vm-served",
            1,
            |_| true,
            |pid| {
                signalled.push(pid);
                Ok(())
            },
        )
        .await
        .unwrap();
        let reused = stop_clone_if_still_served(
            &manager,
            "vm-served",
            4242,
            |_| false,
            |pid| {
                signalled.push(pid);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!((other, reused), (None, None));
        assert!(signalled.is_empty(), "{signalled:?}");
    }

    /// The clone records that it no longer depends on its server before it relaunches, under
    /// the state lock, and acts on a failed record: the relaunch's spawn comes after the
    /// update, and the update's result is matched rather than dropped.
    #[test]
    fn a_rebooted_clone_detaches_from_its_server_before_it_relaunches() {
        let source = include_str!("snapshot.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let start = code
            .find("relaunching restored clone in place (cold boot)")
            .expect("no in-place relaunch");
        let body = &code[start..];
        let detach = body
            .find("state.config.serve_pid = None;")
            .expect("the relaunch does not clear serve_pid");
        let spawn = body
            .find(".spawn(&relaunch_spec)")
            .expect("the relaunch does not spawn the VMM");
        assert!(
            detach < spawn,
            "serve_pid is cleared after the relaunch starts"
        );
        assert!(
            body[..spawn].contains("match detached {"),
            "the clear's result is not acted on"
        );
    }
}
