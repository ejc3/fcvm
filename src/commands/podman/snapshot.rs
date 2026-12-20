use std::path::Path;

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::cli::RunArgs;
use crate::hypervisor::firecracker::FirecrackerBackend;
use crate::paths;
use crate::state::VmState;
use crate::storage::{validate_snapshot_name, SnapshotConfig, SnapshotManager, SnapshotType};
use crate::volume::VolumeConfig;

use super::types::SnapshotOutcome;

/// Check if a podman snapshot exists.
/// Uses SnapshotManager to check for the snapshot with snapshot_key as name.
pub async fn check_podman_snapshot(snapshot_key: &str) -> Option<SnapshotConfig> {
    let snapshot_manager = SnapshotManager::new(paths::snapshot_dir());
    let (config, _) = snapshot_manager
        .load_snapshot_for_restore(snapshot_key)
        .await
        .ok()?;
    Some(config)
}

/// The startup snapshot's name, from the pre-start key and the run's `--balloon`.
///
/// Startup snapshots capture VM state after the container reports healthy,
/// enabling subsequent runs to skip application initialization time. That
/// initialization ran under the run's balloon target (the memory the guest had,
/// which a workload sizes itself by), and a restore can set a target but cannot
/// replay the initialization. So the name carries the target, and a run looks up
/// and saves only its own target's startup snapshot. The pre-start snapshot is
/// taken before the workload starts and is shared between targets. A run without
/// `--balloon` keeps the name it always had.
///
/// The same holds for the host identity address (`HOST_IPV6`): the pre-start
/// snapshot leaves it out because a restore gives the guest and the container it
/// launches the restoring host's, but a startup snapshot holds a container that
/// already runs with one in its environment, which a restore cannot change. So
/// its name carries the address, and a run without one keeps the name it had.
///
/// The proxy settings follow the same rule (`proxy`, from [`host_proxy_identity`]): a
/// restore gives the guest the restoring run's proxies, or none, but a container that
/// already runs holds the proxy variables it started with. So the name carries a digest
/// of them, never the URLs, and a run without a proxy keeps the name it had.
///
/// So does `--host-loopback-ports` (`limit`): a restore applies the restoring run's, but the
/// container that already runs may hold what it read from a host port its own run allowed.
/// The name carries a digest of the list.
pub fn startup_snapshot_key(
    base_key: &str,
    balloon: Option<u32>,
    host_ipv6: Option<std::net::Ipv6Addr>,
    proxy: Option<&str>,
    limit: Option<&crate::network::HostLoopbackPorts>,
) -> String {
    let mut name = base_key.to_string();
    if let Some(target_mib) = balloon {
        name.push_str(&format!("-balloon{target_mib}"));
    }
    if let Some(address) = host_ipv6 {
        name.push_str(&format!("-host{:032x}", u128::from(address)));
    }
    if let Some(digest) = proxy {
        name.push_str(&format!("-proxy{digest}"));
    }
    if let Some(limit) = limit {
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(limit.to_string()));
        name.push_str(&format!("-hostports{}", &digest[..12]));
    }
    name.push_str("-startup");
    name
}

/// The proxy variables a guest's proxies are made from (`vm_config::guest_proxies`).
pub const PROXY_VARIABLES: [&str; 6] = [
    "http_proxy",
    "HTTP_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "no_proxy",
    "NO_PROXY",
];

/// A digest of the run's proxy variables for a startup snapshot's name (12 hex digits of
/// SHA-256), or None when none is set. `env` reads one variable.
pub fn proxy_identity(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut any = false;
    for name in PROXY_VARIABLES {
        if let Some(value) = env(name) {
            any = true;
            hasher.update(name.as_bytes());
            hasher.update(b"=");
            hasher.update(value.as_bytes());
            hasher.update(b"\0");
        }
    }
    any.then(|| hex::encode(hasher.finalize())[..12].to_string())
}

/// [`proxy_identity`] of this process's environment.
pub fn host_proxy_identity() -> Option<String> {
    proxy_identity(|name| std::env::var(name).ok())
}

/// What to do when a generation is already installed at the target name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExistingGeneration {
    /// Keep it and report [`SnapshotInstall::Existing`]. The name is the content-addressed
    /// key, so an installed generation holds this same content and another process
    /// installing it first is a race worth losing.
    Reuse,
    /// Replace it. `podman prepare --force` asks for a rebuild, and `podman prepare --tag`
    /// installs under a caller-chosen name that can hold any content at all.
    Replace,
}

/// Which balloon target a snapshot is good for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BalloonRequirement {
    /// Any. A pre-start snapshot is taken before the workload starts and is shared
    /// between targets: every run restored from it has its own target set.
    Any,
    /// Only the target the run started with (None: no balloon device). A startup
    /// snapshot is named for the target its workload initialized under, and
    /// `fcvm balloon` can change the target while the workload initializes. The
    /// snapshot is taken only while the VM's device is still at this target.
    StartedAt(Option<u32>),
}

/// A balloon target as an error or a log line names it.
pub(super) fn balloon_text(target: Option<u32>) -> String {
    match target {
        Some(mib) => format!("{mib} MiB"),
        None => "no balloon device".to_string(),
    }
}

/// The VM a cache snapshot is taken of. A Firecracker VM is driven through its backend's
/// client; a Cloud Hypervisor VM through its own API client at the VM's socket, which
/// the creator opens from the VM's state.
#[derive(Clone, Copy)]
pub enum SnapshotVmm<'a> {
    Firecracker(&'a FirecrackerBackend),
    CloudHypervisor,
}

impl<'a> SnapshotVmm<'a> {
    /// The running VM behind the hypervisor trait.
    pub fn of(vm: &'a dyn crate::hypervisor::Hypervisor) -> Result<Self> {
        match vm.backend() {
            crate::hypervisor::Backend::Firecracker => Ok(Self::Firecracker(
                vm.as_any()
                    .downcast_ref::<FirecrackerBackend>()
                    .context("a Firecracker VM's backend is not FirecrackerBackend")?,
            )),
            crate::hypervisor::Backend::CloudHypervisor => Ok(Self::CloudHypervisor),
        }
    }
}

/// Parameters for cache snapshot creation.
///
/// Uses VmState as the single source of truth for snapshot metadata,
/// ensuring fields like `original_vsock_vm_id` are always preserved correctly.
pub struct CreateSnapshotParams<'a> {
    /// The running VM: Firecracker, or Cloud Hypervisor for a pre-start or startup
    /// snapshot of a `podman run --hypervisor cloud-hypervisor`.
    pub vm_manager: SnapshotVmm<'a>,
    /// Directory name the generation is installed under, and its `config.name`.
    pub snapshot_key: &'a str,
    /// Content-addressed key whose content this generation holds. Equals `snapshot_key`
    /// for the cache entries `podman run` installs; differs under `prepare --tag`.
    pub content_key: &'a str,
    /// `System` for a content-addressed cache entry `snapshots prune` may reclaim,
    /// `User` for a caller-named artifact it must keep.
    pub snapshot_type: SnapshotType,
    pub existing: ExistingGeneration,
    /// The balloon target the snapshot is taken at, if it is good for one only.
    pub balloon: BalloonRequirement,
    pub vm_state: &'a VmState,
    pub disk_path: &'a Path,
    pub volume_configs: &'a [VolumeConfig],
    /// Each volume's server, for its inode table at snapshot time.
    pub volume_tables: &'a [crate::volume::TableSource],
}

impl CreateSnapshotParams<'_> {
    /// The parameters `podman run` uses for its content-addressed cache entries: the name
    /// is the key, the entry is prunable cache, and another process winning the race is
    /// a reusable result.
    pub fn cache_entry<'a>(
        vm_manager: SnapshotVmm<'a>,
        snapshot_key: &'a str,
        balloon: BalloonRequirement,
        vm_state: &'a VmState,
        disk_path: &'a Path,
        volume_configs: &'a [VolumeConfig],
        volume_tables: &'a [crate::volume::TableSource],
    ) -> CreateSnapshotParams<'a> {
        CreateSnapshotParams {
            vm_manager,
            snapshot_key,
            content_key: snapshot_key,
            snapshot_type: SnapshotType::System,
            existing: ExistingGeneration::Reuse,
            balloon,
            vm_state,
            disk_path,
            volume_configs,
            volume_tables,
        }
    }
}

/// Whether a generation already installed at the target name ends this create.
///
/// Read under the exclusive generation lock, so `installed` is the state no other
/// creator can change until this create finishes.
pub(crate) fn keeps_installed_generation(existing: ExistingGeneration, installed: bool) -> bool {
    installed && existing == ExistingGeneration::Reuse
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotInstall {
    /// The new snapshot's `generation_id`.
    Created(uuid::Uuid),
    Existing,
    /// Not taken, and the VM was not paused: a startup snapshot whose VM is no
    /// longer at the balloon target its run started with.
    BalloonTargetChanged {
        started_at: Option<u32>,
        now: Option<u32>,
    },
}

/// Wait until the image disk whose digest the caller named has been read, with no lock held and
/// before the VM is changed. A store of 33.5 GB takes 40 s, and a signal ends the wait.
async fn image_disk_is_checked(cancel: Option<&CancellationToken>) -> Result<()> {
    let checks = crate::setup::guest_files::finish_checks();
    crate::commands::common::unless_cancelled(cancel, "the check of the image disk", checks).await
}

/// Create a podman snapshot from a running VM.
///
/// This pauses the VM, creates a Firecracker snapshot, copies the disk, saves metadata,
/// and applies the requested source disposition.
///
/// The snapshot is stored in snapshot_dir with snapshot_key as the name,
/// making it accessible via `fcvm snapshot run --snapshot <snapshot_key>`.
///
/// The diff parent is resolved from the VM state file while the per-VM snapshot
/// lock is held, so a concurrent `fcvm snapshot create` (which resets the KVM
/// dirty bitmap and updates `snapshot_name`) can never leave us merging a diff
/// onto a stale base.
///
/// `cancel` ends the waits for the snapshot's locks: a `fcvm snapshot create` of the same VM
/// can hold the per-VM lock for minutes, and a run told to stop meanwhile stops instead of
/// waiting for it (#1075). Once the locks are held the create is not interruptible (see
/// [`create_snapshot_interruptible`]).
pub async fn create_podman_snapshot(
    snap: &CreateSnapshotParams<'_>,
    source_disposition: crate::commands::common::SnapshotSourceDisposition,
    cancel: Option<&CancellationToken>,
) -> Result<SnapshotInstall> {
    let CreateSnapshotParams {
        vm_manager,
        snapshot_key,
        content_key,
        snapshot_type,
        existing,
        balloon,
        vm_state,
        disk_path,
        volume_configs,
        volume_tables,
    } = snap;
    // Snapshots stored in snapshot_dir with snapshot_key as name
    let snapshot_dir = paths::snapshot_dir().join(snapshot_key);

    crate::paths::ensure_dir_async(paths::snapshot_dir())
        .await
        .context("creating snapshot directory")?;
    image_disk_is_checked(cancel).await?;
    let state_manager = crate::state::StateManager::new(paths::state_dir());
    let mut expected_parent_key = vm_state.config.snapshot_name.clone();
    let (_generation_locks, _vm_lock, parent_snapshot_key, vsock_socket_path) = loop {
        if let Some(parent) = expected_parent_key.as_deref() {
            validate_snapshot_name(parent).context("invalid parent snapshot name in VM state")?;
        }
        let expected_parent_dir = expected_parent_key
            .as_ref()
            .map(|key| paths::snapshot_dir().join(key));
        let generation_locks = crate::commands::common::unless_cancelled(
            cancel,
            "the snapshot's generation locks",
            crate::commands::common::acquire_snapshot_create_generation_locks(
                &snapshot_dir,
                expected_parent_dir.as_deref(),
                false,
            ),
        )
        .await?;
        failpoint::hit_async("snapshot.create.locked").await;

        // Another VM process may have finished this content-addressed snapshot while we
        // waited for its generation lock.
        if keeps_installed_generation(*existing, snapshot_dir.join("config.json").exists()) {
            info!(snapshot_key = %snapshot_key, "Snapshot already exists (created by another process)");
            return Ok(SnapshotInstall::Existing);
        }

        // Serialize dirty-bitmap resets, then ensure both the owning process identity and
        // lineage still match the observations used to choose generation locks.
        let vm_lock = crate::commands::common::unless_cancelled(
            cancel,
            "the per-VM snapshot lock",
            crate::commands::common::acquire_vm_snapshot_lock(&vm_state.vm_runtime_dir()),
        )
        .await?;
        let fresh_state = state_manager
            .load_state(&vm_state.vm_id)
            .await
            .context("re-reading VM state under snapshot lock")?;
        crate::commands::common::validate_snapshot_vm_identity(vm_state, &fresh_state)?;
        if let Some(parent) = fresh_state.config.snapshot_name.as_deref() {
            validate_snapshot_name(parent).context("invalid parent snapshot name in VM state")?;
        }
        if fresh_state.config.snapshot_name != expected_parent_key {
            info!(
                vm_id = %vm_state.vm_id,
                expected_parent = ?expected_parent_key,
                current_parent = ?fresh_state.config.snapshot_name,
                "snapshot lineage advanced while acquiring locks; retrying"
            );
            expected_parent_key = fresh_state.config.snapshot_name;
            drop(vm_lock);
            drop(generation_locks);
            continue;
        }

        let vsock_socket_path =
            crate::commands::common::recorded_vsock_socket_path(&fresh_state)?.to_path_buf();
        let generation = fresh_state.config.snapshot_generation;
        break (
            generation_locks,
            vm_lock,
            expected_parent_key.clone().filter(|_| {
                expected_parent_dir.as_deref().is_some_and(|dir| {
                    crate::commands::common::parent_generation_matches(dir, generation)
                })
            }),
            vsock_socket_path,
        );
    };

    info!(snapshot_key = %snapshot_key, "Creating podman snapshot");

    // The Firecracker client, for a Firecracker VM. A Cloud Hypervisor VM is driven by
    // its own API client at the same socket path when it is saved, below.
    let client = match vm_manager {
        SnapshotVmm::Firecracker(backend) => Some(backend.client().context("VM not started")?),
        SnapshotVmm::CloudHypervisor => {
            anyhow::ensure!(
                source_disposition == crate::commands::common::SnapshotSourceDisposition::Resume,
                "a Cloud Hypervisor snapshot always resumes its source VM"
            );
            None
        }
    };

    // A startup snapshot is named for the balloon target its workload initialized
    // under. `fcvm balloon` can change the target while the workload initializes,
    // and then the workload is the startup state of neither target: not of the one
    // in the snapshot's name, and not of the one the device holds now. So the
    // snapshot is not taken, under either name. The comparison runs under the
    // per-VM snapshot lock, which a set takes too, so the target cannot change
    // between here and the save. It runs before the pause, so a VM whose snapshot
    // is not taken is not disturbed.
    // `fcvm balloon` refuses a Cloud Hypervisor VM, so its target is the one it started with.
    if let (BalloonRequirement::StartedAt(started_at), Some(client)) = (*balloon, client) {
        let now = client
            .balloon_target_mib()
            .await
            .context("reading the VM's balloon device before its startup snapshot")?;
        if now != started_at {
            info!(
                snapshot_key = %snapshot_key,
                started_at = %balloon_text(started_at),
                now = %balloon_text(now),
                "Not taking the startup snapshot: the VM's balloon target was changed \
                 while its workload initialized, so the workload did not initialize under \
                 the target the snapshot is named for"
            );
            return Ok(SnapshotInstall::BalloonTargetChanged { started_at, now });
        }
    }

    // Build snapshot config from VmState (single source of truth)
    let snapshot_volumes = crate::commands::common::volume_configs_to_snapshot(volume_configs);
    let extra_disks = crate::commands::common::extra_disks_to_snapshot(vm_state);
    let mut snapshot_config = crate::commands::common::build_snapshot_config(
        vm_state,
        snapshot_key,
        *snapshot_type,
        &snapshot_dir,
        snapshot_volumes,
        extra_disks,
        crate::commands::common::api_socket_peer_pid(
            &vm_state.vm_runtime_dir().join("firecracker.sock"),
        )
        .await,
    )?;
    // The only record of which content a caller-named generation holds.
    snapshot_config.content_key = Some(content_key.to_string());
    let generation = snapshot_config.generation_id;

    // Every volume's inode table is written into the temp (.creating) directory by
    // create_snapshot_core BEFORE the atomic rename, so a finalized snapshot can never exist
    // without them. A clone's volume servers load them with restore_from_table(), so the inodes
    // and handles the guest held at the snapshot keep naming the same files (#1684).
    let tables: Vec<_> = volume_tables
        .iter()
        .enumerate()
        .map(|(idx, source)| {
            (
                volume_configs.get(idx).map(|c| c.port).unwrap_or(0),
                source.clone(),
            )
        })
        .collect();
    let extra_files = || -> anyhow::Result<crate::commands::common::ExtraFilesReader> {
        let captured = crate::volume::capture_inode_tables(&tables);
        Ok(Box::new(move || {
            Ok(crate::volume::inode_table_files(captured))
        }))
    };

    // Use shared core function for snapshot creation
    // If parent key provided, resolve to directory path
    let parent_dir = parent_snapshot_key
        .as_deref()
        .map(|key| paths::snapshot_dir().join(key));
    // Read before the new generation is published, which replaces a parent of the same key.
    let parent_write_set = parent_dir
        .as_deref()
        .and_then(|parent| crate::commands::snapshot::read_parent_write_set(parent, snapshot_key));
    // The save resets the VM's dirty pages, so a create that fails after it must not leave the
    // old parent recorded: the next difference over that parent would miss them.
    crate::commands::snapshot::record_diff_parent(&state_manager, &vm_state.vm_id, None)
        .await
        .context("clearing the VM's diff parent before the snapshot")?;
    let published_memory = match client {
        Some(client) => {
            crate::commands::common::create_snapshot_core(
                client,
                snapshot_config,
                disk_path,
                &vsock_socket_path,
                parent_dir.as_deref().map_or(
                    crate::commands::common::ParentMemory::Unused,
                    crate::commands::common::ParentMemory::DiffBase,
                ),
                vm_state.confinement.is_some(),
                Some(&extra_files),
                source_disposition,
                None,
                &_vm_lock,
                None,
            )
            .await?
        }
        None => {
            // Cloud Hypervisor: always a full snapshot, and the source resumes.
            let ch_client = crate::hypervisor::cloud_hypervisor::api::ChClient::new(
                vm_state.vm_runtime_dir().join("firecracker.sock"),
            );
            crate::commands::common::create_snapshot_ch(
                &ch_client,
                snapshot_config,
                disk_path,
                crate::commands::common::ChSnapshotGuest::FcAgent {
                    vsock_socket_path: &vsock_socket_path,
                },
                Some(&extra_files),
                // As before: a Cloud Hypervisor source resumes even for a prepare.
                crate::commands::common::SnapshotSourceDisposition::Resume,
                &_vm_lock,
            )
            .await?;
            None
        }
    };

    // Before the locks go back, so the new generation's first restore finds the set.
    if published_memory.is_some() {
        crate::commands::snapshot::give_parent_write_set(
            parent_write_set.as_ref(),
            &snapshot_dir,
            &snapshot_dir.join("memory.bin"),
            snapshot_key,
        );
    }

    // Under the VM's lock: a `snapshot create` that waits for it reads this parent. The snapshot
    // is published, so a failed write is not the create's failure: with no parent recorded, the
    // VM's next snapshot is a full one.
    let parent = (snapshot_key.to_string(), generation);
    if let Err(error) =
        crate::commands::snapshot::record_diff_parent(&state_manager, &vm_state.vm_id, Some(parent))
            .await
    {
        warn!(%snapshot_key, error = %format!("{error:#}"),
            "the snapshot is not recorded as the VM's diff parent");
    }

    // The VM is saved and the snapshot published. Give the locks back before the memory
    // file is measured, so no clone, create or balloon change waits on the walk.
    drop(_vm_lock);
    drop(_generation_locks);
    if let Some(published_memory) = published_memory {
        published_memory.log_data_runs().await;
    }

    Ok(SnapshotInstall::Created(generation))
}

/// Create a snapshot with signal interruption support.
///
/// This wraps `create_podman_snapshot` in a cancellation check, allowing
/// graceful shutdown during snapshot creation.
///
/// Returns `SnapshotOutcome::Interrupted` if a signal is received - caller
/// should break their event loop and proceed to cleanup.
pub async fn create_snapshot_interruptible(
    snap: &CreateSnapshotParams<'_>,
    cancel: &CancellationToken,
    source_disposition: crate::commands::common::SnapshotSourceDisposition,
) -> SnapshotOutcome {
    // CRITICAL: Do NOT interrupt the snapshot future after it holds its locks. A normal
    // source must reach its resume step; a disposable source must finish atomic artifact
    // installation. The lock waits before the pause are raced with `cancel` inside the
    // creator, and its error then reads as Interrupted below.
    if cancel.is_cancelled() {
        info!("snapshot creation skipped -- already cancelled");
        return SnapshotOutcome::Interrupted;
    }

    // Run snapshot to completion so its source disposition is always honored.
    match create_podman_snapshot(snap, source_disposition, Some(cancel)).await {
        Ok(install) => {
            if cancel.is_cancelled() {
                // Snapshot succeeded but we're shutting down
                SnapshotOutcome::Interrupted
            } else {
                match install {
                    SnapshotInstall::Created(generation) => SnapshotOutcome::Created(generation),
                    SnapshotInstall::Existing => SnapshotOutcome::Existing,
                    SnapshotInstall::BalloonTargetChanged { .. } => SnapshotOutcome::NotTaken,
                }
            }
        }
        Err(e) => {
            if cancel.is_cancelled() {
                info!("snapshot creation failed during shutdown: {:#}", e);
                SnapshotOutcome::Interrupted
            } else {
                SnapshotOutcome::Failed(e)
            }
        }
    }
}

/// Build FirecrackerConfig from run args.
/// The config is the single source of truth for both cache key and VM launch.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_firecracker_config(
    args: &RunArgs,
    image_identifier: &str,
    kernel_path: &Path,
    rootfs_path: &Path,
    initrd_path: &Path,
    cmd_args: Option<Vec<String>>,
    image_mode: crate::firecracker::ImageMode,
    firecracker_bin: Option<&Path>,
    gpu_driver: Option<&crate::commands::common::GpuDriverImage>,
    image_disk_identity: Option<String>,
    extra_boot_args: Option<String>,
    boot_inputs: super::vm_config::GuestBootInputs,
    volume_mappings: &[super::types::VolumeMapping],
) -> crate::firecracker::FirecrackerConfig {
    // image_identifier is the digest for localhost images (content-addressed cache key).
    // args.image is the original name (what the guest uses to find the image).
    // FirecrackerConfig stores both: container_image for cache key, container_image_name for MMDS.
    use crate::firecracker::{BootSource, Drive, FcNetworkMode, FirecrackerConfig, MachineConfig};

    let network_mode: FcNetworkMode = args.network.into();
    let given_dns = boot_inputs.given_dns(network_mode);
    let boot_inputs = boot_inputs.for_launch(network_mode, volume_mappings);

    let port_mappings = crate::network::PortMapping::parse_all_lenient(&args.publish);

    let extra_disks = super::vm_config::snapshot_key_extra_disks(args);

    FirecrackerConfig {
        boot_source: BootSource {
            kernel_image_path: kernel_path.to_path_buf(),
            initrd_path: initrd_path.to_path_buf(),
            ..Default::default()
        },
        machine_config: MachineConfig {
            vcpu_count: args.cpu,
            mem_size_mib: args.mem_mib(),
            huge_pages: if args.hugepages {
                Some("2M".to_string())
            } else {
                None
            },
            prefault_memory: false,
        },
        drives: vec![Drive {
            drive_id: "rootfs".to_string(),
            path_on_host: rootfs_path.to_path_buf(),
            is_root_device: true,
            is_read_only: false,
        }],
        container_image: image_identifier.to_string(),
        // Set the original image name for MMDS (separate from cache key identifier)
        container_image_name: args.image.clone(),
        container_cmd: cmd_args,
        network_mode,
        data_dir: crate::paths::data_dir(),
        extra_disks,
        pmem: args.pmem.clone(),
        gpu_driver_image: gpu_driver.map(|driver| driver.path.clone()),
        gpu_driver_identity: gpu_driver.map(|driver| driver.identity.clone()),
        env_vars: args.env.to_vec(),
        volume_mounts: args.map.to_vec(),
        privileged: args.privileged,
        tty: args.tty,
        interactive: args.interactive,
        rootfs_size: args.rootfs_size.clone(),
        health_check_url: args.health_check.clone(),
        user: args.user.clone(),
        port_mappings,
        forward_localhost: args.forward_localhost.clone(),
        image_mode,
        non_blocking_output: args.non_blocking_output,
        rootfs_type: super::resolve_rootfs_type(args),
        portable_volumes: args.portable_volumes,
        firecracker_bin: firecracker_bin.map(|p| p.to_path_buf()),
        // Cache-key isolation for guest failpoints (see field docs): the spec is
        // forwarded to the guest by build_runtime_boot_args from the same env var.
        guest_failpoint: std::env::var("FCVM_GUEST_FAILPOINT").ok(),
        dns_server: args.dns.clone(),
        balloon: args
            .balloon
            .map(|target_mib| crate::firecracker::BalloonDevice {
                target_mib,
                free_page_reporting: args.free_page_reporting,
            }),
        drive_queues: args.several_drive_queues(),
        agent_strace: args.strace_agent,
        extra_boot_args,
        image_disk_identity,
        host_dns: boot_inputs.host_dns(),
        dns_search: boot_inputs.dns_search(),
        given_dns,
        fuse_readers: boot_inputs.fuse_readers,
        fuse_trace_rate: boot_inputs.fuse_trace_rate,
        fuse_max_write: boot_inputs.fuse_max_write,
        no_writeback_cache: boot_inputs.no_writeback_cache,
        hypervisor: args.hypervisor.into(),
        cloud_hypervisor_bin: match crate::hypervisor::Backend::from(args.hypervisor) {
            crate::hypervisor::Backend::CloudHypervisor => {
                crate::commands::common::find_cloud_hypervisor().ok()
            }
            _ => None,
        },
        // The run resolved this profile for its kernel already, so a lookup error does not
        // happen here; if it did, the key would match another kernel's snapshot and the
        // restore's check of the snapshot's recorded host kernel would refuse it.
        host_kernel: crate::setup::rootfs::guest_kvm_host_kernel(args.kernel_profile.as_deref())
            .ok()
            .flatten(),
    }
}

/// Extract Firecracker binary path and args from RuntimeConfig for snapshot restore.
pub(super) fn snapshot_run_firecracker_overrides(
    runtime_config: &crate::commands::common::RuntimeConfig,
) -> (Option<String>, Option<String>) {
    (
        runtime_config
            .firecracker_bin
            .as_ref()
            .map(|path| path.display().to_string()),
        runtime_config.firecracker_args.clone(),
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// `podman run`'s own pre-start and startup snapshots, and `podman prepare`'s,
    /// hold the per-VM snapshot lock from before the shared creator reads the VM's
    /// balloon until it has saved the VM: the lock is taken before
    /// `create_snapshot_core` and given back only after it returns. `fcvm balloon`
    /// takes the same lock to set a target, so a target cannot land between that
    /// read and the save.
    #[test]
    fn podmans_own_snapshots_hold_the_vm_snapshot_lock_through_the_save() {
        let source = include_str!("snapshot.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let start = code
            .find("pub async fn create_podman_snapshot(")
            .expect("no create_podman_snapshot");
        let body = &code[start..];
        let bound = body.find("let (_generation_locks, _vm_lock, ").expect(
            "create_podman_snapshot does not keep the per-VM snapshot lock past its retry loop",
        );
        let taken = body
            .find("acquire_vm_snapshot_lock(&vm_state.vm_runtime_dir())")
            .expect("create_podman_snapshot does not take the per-VM snapshot lock");
        let saved = body
            .find("create_snapshot_core(")
            .expect("create_podman_snapshot does not call create_snapshot_core");
        assert!(
            bound < taken && taken < saved,
            "the lock is not taken before the shared creator runs: bound at {bound}, taken \
             at {taken}, creator at {saved}"
        );
        let checked = body
            .find("image_disk_is_checked(cancel).await?;")
            .expect("create_podman_snapshot does not wait for the check of the image disk");
        let first_lock = body
            .find("acquire_snapshot_create_generation_locks(")
            .expect("create_podman_snapshot takes no generation lock");
        assert!(checked < first_lock, "the wait for the check holds a lock");
        if let Some(released) = body.find("drop(_vm_lock)") {
            assert!(
                saved < released,
                "create_podman_snapshot gives the per-VM snapshot lock back before the shared \
                 creator has saved the VM: released at {released}, creator at {saved}"
            );
        }
    }

    /// A `podman prepare` that is told to stop while the image disk is read stops then, and not when
    /// the last byte is read.
    #[tokio::test]
    async fn a_signal_ends_the_wait_for_the_check_of_the_image_disk() {
        use crate::setup::guest_files::copy_named_that_waits;
        let dir = tempfile::tempdir().unwrap();
        let given = dir.path().join("store.ext4");
        std::fs::write(&given, [7u8; 9000]).unwrap();
        let (read, wait) = std::sync::mpsc::channel();
        let digest = "0".repeat(64);
        copy_named_that_waits(wait, &given, &digest, &dir.path().join("cache")).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let limit = std::time::Duration::from_secs(5);
        let ended = tokio::time::timeout(limit, image_disk_is_checked(Some(&cancel))).await;
        let ended = ended.expect("the wait goes on").unwrap_err().to_string();
        assert!(ended.contains("cancelled while waiting"), "{ended}");
        // Without a signal it waits for the check, and says what the check found.
        read.send(()).unwrap();
        let refused = image_disk_is_checked(None).await.unwrap_err();
        assert!(format!("{refused:#}").contains("the caller named sha256:"));
    }

    /// A startup snapshot is not taken once the VM's balloon target is no longer the
    /// one its run started with. The creator compares the two after it has the
    /// per-VM snapshot lock, which `fcvm balloon` takes to set a target, and before
    /// the shared creator pauses and saves the VM. So a set cannot land between the
    /// comparison and the save.
    #[test]
    fn a_startup_snapshot_compares_the_balloon_target_under_the_vm_snapshot_lock() {
        let source = include_str!("snapshot.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        let start = code
            .find("pub async fn create_podman_snapshot(")
            .expect("no create_podman_snapshot");
        let body = &code[start..];
        let locked = body
            .find("acquire_vm_snapshot_lock(&vm_state.vm_runtime_dir())")
            .expect("create_podman_snapshot does not take the per-VM snapshot lock");
        let compared = body.find(".balloon_target_mib()").expect(
            "create_podman_snapshot does not read the VM's balloon target before a startup \
             snapshot",
        );
        let saved = body
            .find("create_snapshot_core(")
            .expect("create_podman_snapshot does not call create_snapshot_core");
        assert!(
            locked < compared && compared < saved,
            "the balloon target is not compared between taking the lock and the save: lock \
             at {locked}, comparison at {compared}, creator at {saved}"
        );
    }

    #[test]
    fn test_snapshot_run_firecracker_overrides_preserve_runtime_config() {
        let runtime_config = crate::commands::common::RuntimeConfig {
            firecracker_bin: Some(PathBuf::from("/opt/firecracker-nested")),
            firecracker_args: Some("--enable-nv2".to_string()),
            boot_args: None,
            fuse_readers: None,
            gpu_driver_image: None,
        };

        let (bin, args) = snapshot_run_firecracker_overrides(&runtime_config);
        assert_eq!(bin, Some("/opt/firecracker-nested".to_string()));
        assert_eq!(args, Some("--enable-nv2".to_string()));
    }
}
