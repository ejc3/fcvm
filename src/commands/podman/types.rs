use anyhow::{bail, Context, Result};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use std::sync::atomic::AtomicBool;

use crate::cli::RunArgs;
use crate::firecracker::FirecrackerConfig;
use crate::hypervisor::Hypervisor;
use crate::network::{NetworkConfig, NetworkManager};
use crate::state::{StateManager, VmState};
use crate::volume::VolumeConfig;

/// Everything needed to re-run the Firecracker API configuration + boot for an
/// in-place relaunch (a guest reboot). Captured once during initial setup; the
/// host-side substrate (disk, network namespace/holder, vsock listeners) is reused
/// untouched, so a relaunch only replays the per-firecracker-child config.
///
/// Consumed by the shared `configure_and_boot_vm` primitive (vm_config.rs),
/// which both the initial boot and the reboot relaunch call.
pub struct RebootSpec {
    pub firecracker_bin: PathBuf,
    pub fc_args: Option<String>,
    /// Fully-resolved launch config (rootfs_path points at the per-VM CoW disk).
    pub launch_config: FirecrackerConfig,
    pub boot_args: String,
    pub track_dirty_pages: bool,
    pub image_disk_path: Option<PathBuf>,
    /// Build identity of that disk at boot time (see
    /// `FirecrackerConfig::image_disk_identity`); verified again on every
    /// re-attach so a reboot cannot pair the captured store with a rebuilt
    /// disk. None when snapshots are disabled or the disk is not an overlay
    /// storage image.
    pub image_disk_identity: Option<String>,
    /// Attach the image disk as virtio-pmem and not as a drive (`image_delivery`).
    pub image_disk_pmem: bool,
    pub vsock_socket_path: PathBuf,
    /// Whether the boot plan is delivered over vsock (VMMs without a metadata service)
    /// rather than MMDS. Baked into `boot_args` too (`fcvm_bootplan=vsock`), so an
    /// in-place reboot relaunch must re-serve over the same transport.
    pub bootplan_over_vsock: bool,
}

/// Where one `podman prepare` installs its startup snapshot, and what an already-installed
/// generation there has to look like to answer for that invocation.
///
/// Resolved once during setup and carried on [`VmContext`] so the pre-boot cache check and
/// the post-health install cannot disagree about the name, the type, or the content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedTarget {
    /// Snapshot name the generation is installed under: the content-addressed key, or the
    /// caller's `--tag`. Every consumer that takes a snapshot name addresses this.
    pub name: String,
    /// Content-addressed key whose content the generation must hold.
    pub content_key: String,
    /// `System` for the content-addressed cache entry, `User` for a `--tag` artifact.
    pub snapshot_type: crate::storage::SnapshotType,
    /// Whether a matching installed generation may be published without booting.
    /// Cleared by `--force`.
    pub publish_installed: bool,
    /// What to do with a generation already installed at `name` once the disposable
    /// source is healthy.
    pub existing: super::ExistingGeneration,
    /// The guest transparent huge page mode this invocation asked for. It is not part of
    /// the content key (a restore sets it), but an installed generation records the mode
    /// `snapshot run` inherits, so a generation recording another mode does not answer.
    pub guest_thp: Option<String>,
    /// Free bytes on the snapshot filesystem when the prepare checked, before its VM
    /// existed (#968). A refusal at snapshot time says how far it fell since.
    pub free_at_start: Option<u64>,
}

/// A `podman prepare` that restores its pre-start snapshot: `snapshot run` waits for the
/// restored VM to turn healthy within `ready_timeout` and installs the startup snapshot at
/// `target`, as a cold prepare does after its boot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedRestore {
    pub target: PreparedTarget,
    pub ready_timeout: std::time::Duration,
}

/// All state accumulated during VM setup, bundled for the event loop and cleanup.
pub struct VmContext {
    pub vm_id: String,
    pub vm_name: String,
    /// The VM's runtime directory (`paths::vm_runtime_dir`): sockets and markers.
    pub data_dir: PathBuf,
    /// The VM's disk directory (`paths::vm_disk_dir`): disks, and the logs the runtime
    /// directory does not hold.
    pub disk_dir: PathBuf,
    pub vm_manager: Box<dyn Hypervisor>,
    pub holder_child: Option<tokio::process::Child>,
    /// Boot-plan vsock listener task. Every backend binds one: it carries the plan for
    /// VMMs without a metadata service, and the host clock the guest steps to at boot
    /// on all of them. Aborted during cleanup.
    pub bootplan_handle: Option<tokio::task::JoinHandle<()>>,
    pub volume_servers: crate::volume::SpawnedVolumes,
    pub network: Box<dyn NetworkManager>,
    pub network_config: NetworkConfig,
    pub state_manager: StateManager,
    pub health_cancel_token: CancellationToken,
    pub health_monitor_handle: tokio::task::JoinHandle<()>,
    pub status_handle: tokio::task::JoinHandle<()>,
    pub tty_handle: Option<std::thread::JoinHandle<Result<i32>>>,
    /// Host-side Unix socket path for the TTY vsock port (set when running with -t).
    /// Used to unblock the TTY accept thread if the guest never connected.
    pub tty_socket_path: Option<String>,
    pub output_handle: Option<tokio::task::JoinHandle<()>>,
    /// `podman prepare` only: the task keeping the container's output (`listeners::CONTAINER_LOG`);
    /// teardown stops and joins it before copying the file out.
    pub container_log: Option<super::listeners::ContainerLogWriter>,
    /// Egress proxy task (rootless mode only); aborted during cleanup.
    pub egress_proxy_handle: Option<tokio::task::JoinHandle<Option<String>>>,
    pub cache_rx: Option<mpsc::Receiver<CacheRequest>>,
    /// What this process knows the guest to be (see [`CacheVerdict`]). Written
    /// by the run loop BEFORE it resolves any cache oneshot; read by the
    /// status listener to answer every "cache-ready" ask.
    pub cache_verdict: SharedCacheVerdict,
    /// Startup-snapshot trigger from the health monitor. Carries the ack the
    /// snapshot path must send (or drop) before the monitor publishes Healthy.
    pub startup_rx: Option<oneshot::Receiver<crate::health::StartupSnapshotAck>>,
    /// True from a cold boot with `--free-page-reporting` until the guest's balloon
    /// device has been seen active (`settle_balloon_check`), which has to happen
    /// before any snapshot of the VM is taken.
    pub balloon_check_due: bool,
    /// The pre-start snapshot's key.
    pub snapshot_key: Option<String>,
    /// The base of the startup snapshot's name (`FirecrackerConfig::startup_snapshot_base_key`),
    /// which also holds the health-check URL.
    pub startup_snapshot_base_key: Option<String>,
    /// Set only for the `podman prepare` lifecycle: where its startup snapshot goes.
    pub prepare_target: Option<PreparedTarget>,
    pub volume_configs: Vec<VolumeConfig>,
    pub args: RunArgs,
    pub disk_path: PathBuf,
    pub log_tx: tokio::sync::broadcast::Sender<LogLine>,
    /// Notify the output listener to drop its current connection and re-accept.
    /// Triggered after each snapshot (vsock connections reset during snapshot).
    pub output_reconnect: Arc<tokio::sync::Notify>,
    /// VM state snapshot for cache snapshot creation. Config fields (image, vcpu,
    /// memory_mib, network, original_vsock_vm_id, etc.) are immutable after setup.
    pub vm_state: crate::state::VmState,
    /// Set by run_vm_loop right after the pre-start cache snapshot is created:
    /// instead of resuming this VM, fcvm tears it down and relaunches by
    /// restoring the snapshot it just produced, so the snapshot-miss path goes
    /// through the exact same restore flow as a snapshot hit. (Resuming the
    /// paused VM is the one lifecycle that intermittently starves Firecracker's
    /// device event loop — see #630.)
    pub restore_from_cache: Option<String>,
    /// Set by the status listener when the guest signals a reboot. run_vm_loop checks
    /// it when Firecracker exits and relaunches in place instead of terminating.
    pub reboot_requested: Arc<AtomicBool>,
    /// Set by the status listener when the container's "exit:" notification arrives.
    /// Distinguishes a real termination from a reboot in wait_for_reboot_decision and
    /// gates the exit-code read (the listener stays alive, so it can't be joined).
    pub container_exit_seen: Arc<AtomicBool>,
    /// Inputs to replay the Firecracker API config + boot on an in-place relaunch.
    pub reboot_spec: RebootSpec,
    /// Records what this VM creates on the host until teardown completes it
    /// (`crate::reclaim`).
    pub reclaim_owner: crate::reclaim::Owner,
}

/// A log line from the VM's container output.
#[derive(Clone, Debug)]
pub struct LogLine {
    /// Stream type: "stdout", "stderr", or "system"
    pub stream: String,
    /// Line content
    pub content: String,
}

/// Handle to a running VM. Returned by `start_vm()`.
///
/// The VM runs in a background tokio task. Use `stop()` to gracefully shut it down
/// or `wait()` to wait for it to exit naturally.
///
/// On drop, the VM is cancelled automatically (the background task will clean up
/// resources on its next poll). For explicit shutdown with exit code, use `stop()`.
pub struct VmHandle {
    /// Unique VM identifier (e.g., "vm-abc123")
    pub vm_id: String,
    /// Human-readable VM name
    pub name: String,
    /// Process ID of the fcvm process managing this VM
    pub pid: u32,
    /// Exact host socket bound for this VM, including a custom `--vsock-dir`.
    pub(super) vsock_socket_path: PathBuf,
    pub(super) cancel: CancellationToken,
    pub(super) task: Option<tokio::task::JoinHandle<Result<Option<i32>>>>,
    pub(super) log_tx: tokio::sync::broadcast::Sender<LogLine>,
}

impl VmHandle {
    /// Get a clone of the cancellation token (for external cancellation).
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Get the vsock socket path for this VM (used for exec/terminal connections).
    pub fn vsock_socket_path(&self) -> PathBuf {
        self.vsock_socket_path.clone()
    }

    /// Gracefully stop the VM and wait for cleanup to complete.
    /// Returns the container exit code (None if the container didn't exit naturally).
    pub async fn stop(&mut self) -> Result<Option<i32>> {
        self.cancel.cancel();
        match self.task.take() {
            Some(task) => task.await?,
            None => Ok(None),
        }
    }

    /// Wait for the VM to exit naturally (without cancelling).
    /// Returns the container exit code.
    pub async fn wait(&mut self) -> Result<Option<i32>> {
        match self.task.take() {
            Some(task) => task.await?,
            None => Ok(None),
        }
    }

    /// Query current VM state (health, IP, ports, labels, etc.) from the state manager.
    pub async fn state(&self) -> Result<VmState> {
        let mgr = StateManager::new(crate::paths::state_dir());
        mgr.load_state(&self.vm_id).await
    }

    /// Subscribe to live container output (stdout/stderr) from this VM.
    /// Returns a broadcast receiver that gets each log line as it's produced.
    /// Late subscribers only see lines from the point of subscription.
    pub fn subscribe_logs(&self) -> tokio::sync::broadcast::Receiver<LogLine> {
        self.log_tx.subscribe()
    }
}

impl Drop for VmHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Request to create a podman cache snapshot.
/// Sent from status listener to main task when fc-agent signals cache-ready.
pub struct CacheRequest {
    /// Image digest from fc-agent
    pub digest: String,
    /// Oneshot channel to signal completion back to status listener
    pub ack_tx: oneshot::Sender<()>,
}

/// What the owning fcvm process knows the guest to be, for answering
/// "cache-ready" asks on the status port.
///
/// fc-agent cannot classify itself from transport events: the VMM queues a
/// vsock TRANSPORT_RESET into the guest at snapshot SAVE, so a resumed source
/// and a restored clone observe identical connection death. The guest instead
/// (re-)sends "cache-ready" until it gets a verdict, and the status listener
/// answers from this state — which the process that owns the VM maintains
/// from what it actually did:
///
/// - the podman-run loop starts at `Pending` (or `Continue` when snapshots
///   are disabled and no balloon check is owed), moves to `Continue` once the
///   snapshot decision is "keep running this VM" (created-and-resumed,
///   creation failed, or no snapshot key), and to `Doomed` when the VM is
///   being replaced by a restore of the snapshot it just produced (the NV2
///   miss path) or shut down mid-decision;
/// - the restore path binds its listener with `Restored` BEFORE resuming the
///   clone, so a restored guest's re-ask can never be told to start cold;
/// - an in-place reboot resets to `Continue`: the rebooted guest cold-boots,
///   regardless of how its predecessor was classified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheVerdict {
    /// The snapshot decision has not been made — forward the ask to the run
    /// loop and keepalive until it answers.
    Pending,
    /// Continue cold in this VM: answer "cache-ack".
    Continue,
    /// This VM is a restored clone: answer "cache-restored" (the restore
    /// machinery in this same process drives readiness).
    Restored,
    /// This VM is being replaced or torn down: answer "cache-doomed", never
    /// "cache-ack" — a container launched here races the replacement clone.
    Doomed,
}

/// Shared verdict cell between the run/restore loop (writer) and the status
/// listener (reader). A plain mutex: transitions are rare and never held
/// across awaits.
pub type SharedCacheVerdict = Arc<std::sync::Mutex<CacheVerdict>>;

/// Fresh verdict cell.
pub fn shared_cache_verdict(initial: CacheVerdict) -> SharedCacheVerdict {
    Arc::new(std::sync::Mutex::new(initial))
}

/// Result of a snapshot creation attempt that can be interrupted by signals.
pub enum SnapshotOutcome {
    /// Snapshot created successfully, with this `generation_id`
    Created(uuid::Uuid),
    /// Another process installed this content-addressed snapshot first. This VM was not
    /// paused and its memory is not the snapshot's, so the snapshot must not become its
    /// diff parent: a later diff snapshot of this VM would merge its dirty pages onto
    /// another guest's memory (#1231).
    Existing,
    /// Snapshot creation failed
    Failed(anyhow::Error),
    /// Signal received during creation (caller should break and shutdown)
    Interrupted,
    /// Not taken, and the VM was not paused: a startup snapshot whose VM is no longer
    /// at the balloon target its run started with. The creator has logged why.
    NotTaken,
}

/// Parsed volume mapping from --map HOST:GUEST[:ro] specification.
pub(crate) struct VolumeMapping {
    pub host_path: PathBuf,
    pub guest_path: String,
    pub read_only: bool,
}

impl VolumeMapping {
    /// Parse a volume spec string: HOST:GUEST[:ro]
    pub fn parse(spec: &str) -> Result<Self> {
        let parts: Vec<&str> = spec.split(':').collect();
        let read_only = match parts.as_slice() {
            [_, _] => false,
            [_, _, "ro"] => true,
            _ => bail!("Invalid volume spec '{}': expected HOST:GUEST[:ro]", spec),
        };

        let host_path = PathBuf::from(parts[0]);
        let guest_path = parts[1].to_string();

        // Validate host path exists
        if !host_path.exists() {
            bail!("Volume host path does not exist: {}", host_path.display());
        }

        // Validate guest path is absolute
        if !guest_path.starts_with('/') {
            bail!(
                "Volume guest path must be absolute: {} (from spec '{}')",
                guest_path,
                spec
            );
        }

        Ok(Self {
            host_path,
            guest_path,
            read_only,
        })
    }
}

/// The guest path of a `--pmem` spec. Its image path can hold ':' and its mount path
/// cannot, so the split is at the last one (`storage::pmem::parse_pmem_spec`).
fn pmem_guest_path(spec: &str) -> Option<&str> {
    spec.strip_suffix(":ro")
        .unwrap_or(spec)
        .rsplit_once(':')
        .map(|(_, guest)| guest)
}

/// The guest path of a `HOST:GUEST[:ro]` disk or NFS spec, when it has one.
fn guest_path_of_spec(spec: &str) -> Option<&str> {
    spec.strip_suffix(":ro")
        .unwrap_or(spec)
        .split_once(':')
        .map(|(_, guest)| guest)
}

/// Where fc-agent mounts the image disk of a run in overlay image mode
/// (`mount_overlay_image` in fc-agent/src/container.rs). fc-agent creates this
/// directory after the volumes are mounted, so to a read-only map around it it
/// is a mount point like any other.
/// `the_image_store_is_the_only_other_mount_point_fc_agent_creates` reads the
/// fc-agent source and fails when the two differ.
pub(crate) const IMAGE_STORE_MOUNT_POINT: &str = "/mnt/image-store";

/// Where fc-agent mounts the image disk itself when the container runs as a non-root
/// user, binding it at `IMAGE_STORE_MOUNT_POINT` through an id-mapped mount
/// (`IMAGE_STORE_RAW_PATH` in fc-agent/src/container.rs). It too is created after
/// the volumes are mounted.
pub(crate) const IMAGE_STORE_RAW_MOUNT_POINT: &str = "/run/fcvm-image-store-raw";

/// Whether the container of `args` runs as a non-root user, which fc-agent sets up
/// for a `--user` whose uid is not 0.
fn runs_as_non_root_user(args: &RunArgs) -> bool {
    args.user
        .as_deref()
        .and_then(|spec| spec.split(':').next())
        .and_then(|uid| uid.parse::<u32>().ok())
        .is_some_and(|uid| uid != 0)
}

/// The parsed `--map` arguments of a run, once no mount point of the run lies
/// inside a read-only map that does not have it
/// (`check_mount_points_inside_read_only_maps`).
///
/// Every path that boots a guest calls this first, because every boot runs an
/// fc-agent that mounts the volumes again: `fcvm podman run` before it sets
/// anything up, and each relaunch after a guest reboot.
/// `attaches_image_disk` is whether that boot gives the guest an image disk.
/// In overlay image mode fc-agent mounts it at `IMAGE_STORE_MOUNT_POINT`.
pub(crate) fn checked_volume_mappings(
    args: &RunArgs,
    attaches_image_disk: bool,
) -> Result<Vec<VolumeMapping>> {
    let maps = args
        .map
        .iter()
        .map(|s| VolumeMapping::parse(s))
        .collect::<Result<Vec<_>>>()
        .context("parsing volume mappings")?;
    let mounts_image_store = attaches_image_disk
        && super::resolve_image_mode(args) == crate::firecracker::ImageMode::Overlay;
    let mount_points = guest_mount_points(args, &maps, mounts_image_store);
    check_mount_points_inside_read_only_maps(&maps, &mount_points)?;
    check_pmem_mount_points(&mount_points)?;
    check_mount_order(&mount_points)?;
    Ok(maps)
}

/// Refuse a mount point that a mount fc-agent makes later would cover.
///
/// fc-agent mounts in a fixed order, the order `guest_mount_points` lists: the maps, ordered
/// among themselves so that an outer map comes before a map inside it, then the `--disk` and
/// `--disk-dir` disks as given, the pmem devices, the NFS shares and the image store. A mount
/// at or above a path that was mounted before it covers that mount: the guest and the
/// container see the later filesystem's directory where they asked for the earlier one, and
/// writes meant for one land in the other (#1044). A mount point inside a mount made before it
/// is mounted over that mount's directory, which is what was asked. Two mounts at one path
/// cover one another whatever their order.
///
/// The comparisons are lexical. A symlink in the guest that joins two paths is caught by
/// fc-agent at boot (`MountRecord::check_none_covered`).
fn check_mount_order(mount_points: &[(String, String)]) -> Result<()> {
    let is_map = |argument: &str| argument.starts_with("--map ");
    for (earlier_at, (earlier, earlier_path)) in mount_points.iter().enumerate() {
        for (later, later_path) in &mount_points[earlier_at + 1..] {
            // Where a `..` leads depends on symlinks in the guest, so such a pair is left to
            // fc-agent's check at boot (`MountRecord::check_none_covered`).
            if has_parent_component(earlier_path) || has_parent_component(later_path) {
                continue;
            }
            let (earlier_guest, later_guest) = (Path::new(earlier_path), Path::new(later_path));
            if earlier_guest == later_guest {
                bail!(
                    "{later} and {earlier} both mount at the guest path {later_path}, so one \
                     would cover the other. Mount one of them somewhere else."
                );
            }
            // fc-agent mounts the maps by nesting, so an outer map always comes first.
            if is_map(earlier) && is_map(later) {
                continue;
            }
            if earlier_guest.starts_with(later_guest) {
                bail!(
                    "{earlier}: the guest path {earlier_path} is inside {later_path}, where \
                     {later} is mounted. fc-agent mounts maps, then disks, pmem devices, NFS \
                     shares and the image store, in that order, so {later} would be mounted \
                     after it and cover it. Mount one of them somewhere else, or put the one \
                     inside on a path that is not under the other."
                );
            }
        }
    }
    Ok(())
}

/// The guest path of every mount fc-agent makes for `args`, the maps' own included.
/// `attaches_image_disk` is what `checked_volume_mappings` takes.
pub(crate) fn guest_mount_paths(
    args: &RunArgs,
    maps: &[VolumeMapping],
    attaches_image_disk: bool,
) -> Vec<PathBuf> {
    let mounts_image_store = attaches_image_disk
        && super::resolve_image_mode(args) == crate::firecracker::ImageMode::Overlay;
    guest_mount_points(args, maps, mounts_image_store)
        .into_iter()
        .map(|(_, guest_path)| PathBuf::from(guest_path))
        .collect()
}

/// Every guest path fc-agent creates and mounts something at for this run,
/// each with what asked for it: the `--map`, `--disk`, `--disk-dir`, `--pmem`
/// and `--nfs` arguments, and the image store when the run mounts one.
fn guest_mount_points(
    args: &RunArgs,
    maps: &[VolumeMapping],
    mounts_image_store: bool,
) -> Vec<(String, String)> {
    let maps = args
        .map
        .iter()
        .zip(maps)
        .map(|(spec, map)| (format!("--map {spec}"), map.guest_path.clone()));
    let others = [
        ("--disk", &args.disk),
        ("--disk-dir", &args.disk_dir),
        ("--pmem", &args.pmem),
        ("--nfs", &args.nfs),
    ]
    .into_iter()
    .flat_map(|(flag, specs)| {
        specs.iter().filter_map(move |spec| {
            let guest = if flag == "--pmem" {
                pmem_guest_path(spec)
            } else {
                guest_path_of_spec(spec)
            }?;
            Some((format!("{flag} {spec}"), guest.to_string()))
        })
    });
    let image_store = mounts_image_store.then(|| {
        (
            format!("fcvm mounts the image store of {} in the guest", args.image),
            IMAGE_STORE_MOUNT_POINT.to_string(),
        )
    });
    let image_store_raw = (mounts_image_store && runs_as_non_root_user(args)).then(|| {
        (
            format!(
                "fcvm mounts the image store disk of {} for user {} in the guest",
                args.image,
                args.user.as_deref().unwrap_or_default()
            ),
            IMAGE_STORE_RAW_MOUNT_POINT.to_string(),
        )
    });
    maps.chain(others)
        .chain(image_store)
        .chain(image_store_raw)
        .collect()
}

/// Refuse a mount point at or under a `--pmem` mount point, and an NFS share or the image
/// store at or above one. fc-agent mounts the pmem devices after the volumes and extra
/// disks and before the NFS shares and the image store. Each image is a read-only
/// filesystem, so a mount point under one is either hidden by it or cannot be created on
/// it, and a share or image store mounted later at or above it hides it. The comparisons
/// are lexical, so with a pmem device a guest path with a `..` component is refused first:
/// the guest resolves it, and it could land at or above a pmem mount point.
fn check_pmem_mount_points(mount_points: &[(String, String)]) -> Result<()> {
    if mount_points
        .iter()
        .any(|(argument, _)| argument.starts_with("--pmem "))
    {
        if let Some((argument, guest_path)) = mount_points
            .iter()
            .find(|(_, guest_path)| has_parent_component(guest_path))
        {
            bail!(
                "{argument}: the guest path {guest_path} has a '..' component. With --pmem, \
                 guest paths are compared as written, and the guest could resolve this one at \
                 or above a pmem mount point. Write the path without '..'."
            );
        }
    }
    for (i, (pmem_argument, pmem_path)) in mount_points.iter().enumerate() {
        if !pmem_argument.starts_with("--pmem ") {
            continue;
        }
        for (j, (argument, guest_path)) in mount_points.iter().enumerate() {
            if i == j {
                continue;
            }
            if Path::new(guest_path).starts_with(pmem_path) {
                bail!(
                    "{argument}: the guest path {guest_path} is at or under {pmem_path}, where \
                     {pmem_argument} mounts a read-only image. Mount it somewhere else."
                );
            }
            if mounted_after_pmem(argument) && Path::new(pmem_path).starts_with(guest_path) {
                bail!(
                    "{argument}: the guest path {guest_path} is at or above {pmem_path}, and it is \
                     mounted after {pmem_argument}, so it would hide that read-only image. Mount \
                     one of them somewhere else."
                );
            }
        }
    }
    Ok(())
}

/// Whether fc-agent mounts what `argument` names after the pmem devices: the NFS shares
/// and the image store (`guest_mount_points` names both this way).
fn mounted_after_pmem(argument: &str) -> bool {
    argument.starts_with("--nfs ") || argument.starts_with("fcvm mounts the image store ")
}

/// Whether the guest path `path` has a `..` component.
fn has_parent_component(path: &str) -> bool {
    Path::new(path)
        .components()
        .any(|component| component == Component::ParentDir)
}

/// Refuse a mount point that fc-agent would have to create inside a read-only
/// map.
///
/// fc-agent mounts a read-only map read-only, so a mount point that lies
/// inside one cannot be created in the guest: it has to be a directory of the
/// map's host directory already. The innermost map around a mount point is the
/// filesystem the mount point is created in, so that is the one checked.
///
/// A symlink on the way is left to the guest, which resolves it in its own
/// namespace. Where a `..` leads depends on those symlinks, so a run with a
/// read-only map refuses a guest path that has one: it cannot be placed inside
/// or outside the map before boot.
fn check_mount_points_inside_read_only_maps(
    maps: &[VolumeMapping],
    mount_points: &[(String, String)],
) -> Result<()> {
    if maps.iter().any(|map| map.read_only) {
        let of_maps = maps.iter().map(|map| {
            (
                format!("--map {}:{}", map.host_path.display(), map.guest_path),
                map.guest_path.as_str(),
            )
        });
        let of_mount_points = mount_points
            .iter()
            .map(|(argument, guest_path)| (argument.clone(), guest_path.as_str()));
        for (argument, guest_path) in of_mount_points.chain(of_maps) {
            if has_parent_component(guest_path) {
                bail!(
                    "{argument}: the guest path {guest_path} has a `..` in it, and this run \
                     has a read-only map. Where `..` leads depends on the symlinks in the \
                     guest, so fcvm cannot tell before boot whether that path is inside the \
                     read-only map. Write the path without `..`."
                );
            }
        }
    }
    for (argument, guest_path) in mount_points {
        let guest_path = Path::new(guest_path);
        let enclosing = maps
            .iter()
            .map(|map| (map, Path::new(&map.guest_path)))
            .filter(|(_, outer)| guest_path != *outer && guest_path.starts_with(outer))
            .max_by_key(|(_, outer)| outer.components().count());
        let Some((outer, outer_guest_path)) = enclosing.filter(|(map, _)| map.read_only) else {
            continue;
        };
        let inside = guest_path
            .strip_prefix(outer_guest_path)
            .expect("the map's guest path is a prefix of the mount point");
        let mut on_host = outer.host_path.clone();
        for component in inside.components() {
            let Component::Normal(name) = component else {
                break;
            };
            on_host.push(name);
            let found = std::fs::symlink_metadata(&on_host);
            match &found {
                Ok(meta) if meta.is_dir() => continue,
                Ok(meta) if meta.file_type().is_symlink() => break,
                _ => {}
            }
            let detail = found.err().map(|e| format!(" ({e})")).unwrap_or_default();
            bail!(
                "{argument}: {} is inside the read-only map --map {}:{}:ro, which is mounted \
                 read-only in the guest, so the mount point cannot be created there, and {} is \
                 not a directory on the host{detail}. Create that directory on the host, or map \
                 {} without :ro.",
                guest_path.display(),
                outer.host_path.display(),
                outer.guest_path,
                on_host.display(),
                outer.guest_path
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(host: &Path, guest: &str, read_only: bool) -> VolumeMapping {
        VolumeMapping {
            host_path: host.to_path_buf(),
            guest_path: guest.to_string(),
            read_only,
        }
    }

    fn mount_point(argument: &str, guest: &str) -> (String, String) {
        (argument.to_string(), guest.to_string())
    }

    /// A mount point that a later mount would cover is refused before boot, and the error
    /// names both arguments. fc-agent mounts maps, then disks, pmem devices and NFS shares, so a
    /// map inside a disk's or a share's guest path, or a disk inside a share's, is covered.
    ///
    /// RED BEFORE THE FIX (#1044): `--disk-dir D:/data --map C:/data/conf:ro` passed, the VM
    /// booted, and the guest and the container listed the disk's files at /data/conf.
    #[test]
    fn a_mount_point_a_later_mount_would_cover_is_refused_and_names_both() {
        let covered = [
            (
                mount_point("--map /c:/data/conf:ro", "/data/conf"),
                mount_point("--disk-dir /d:/data", "/data"),
            ),
            (
                mount_point("--map /c:/data/conf", "/data/conf"),
                mount_point("--disk /d.raw:/data", "/data"),
            ),
            (
                mount_point("--map /c:/srv/share/conf", "/srv/share/conf"),
                mount_point("--nfs /exports:/srv/share", "/srv/share"),
            ),
            (
                mount_point("--disk /d.raw:/srv/share/db", "/srv/share/db"),
                mount_point("--nfs /exports:/srv/share", "/srv/share"),
            ),
            (
                mount_point("--disk /inner.raw:/data/db", "/data/db"),
                mount_point("--disk-dir /outer:/data", "/data"),
            ),
        ];
        for (earlier, later) in covered {
            let error = check_mount_order(&[earlier.clone(), later.clone()])
                .expect_err(&format!(
                    "{} would cover {}, and it passed",
                    later.0, earlier.0
                ))
                .to_string();
            for named in [&earlier.0, &later.0] {
                assert!(
                    error.contains(named.as_str()),
                    "the error does not name {named}: {error}"
                );
            }
        }

        let same_path = check_mount_order(&[
            mount_point("--map /a:/data", "/data"),
            mount_point("--map /b:/data/", "/data/"),
        ])
        .expect_err("two maps at one guest path passed")
        .to_string();
        assert!(same_path.contains("--map /a:/data") && same_path.contains("--map /b:/data/"));
    }

    /// What fc-agent mounts first may hold what it mounts later, and maps nest in either
    /// order on the command line because fc-agent orders them itself.
    #[test]
    fn a_mount_inside_one_mounted_before_it_is_accepted() {
        let accepted = [
            [
                mount_point("--map /c:/data", "/data"),
                mount_point("--disk-dir /d:/data/db", "/data/db"),
            ],
            [
                mount_point("--map /c:/data/inner", "/data/inner"),
                mount_point("--map /o:/data:ro", "/data"),
            ],
            [
                mount_point("--disk /d.raw:/data", "/data"),
                mount_point("--nfs /exports:/data/share", "/data/share"),
            ],
            [
                mount_point("--disk /outer.raw:/data", "/data"),
                mount_point("--disk-dir /inner:/data/db", "/data/db"),
            ],
            [
                mount_point("--map /c:/data", "/data"),
                mount_point("--disk /d.raw:/database", "/database"),
            ],
            // Where `..` leads is the guest's to resolve; fc-agent checks it at boot.
            [
                mount_point("--map /c:/mnt/outer/../conf", "/mnt/outer/../conf"),
                mount_point("--disk /d.raw:/mnt/outer", "/mnt/outer"),
            ],
        ];
        for mount_points in accepted {
            check_mount_order(&mount_points)
                .unwrap_or_else(|error| panic!("{mount_points:?} was refused: {error:#}"));
        }
    }

    /// A spec is HOST:GUEST or HOST:GUEST:ro. Anything else after GUEST is refused,
    /// where it used to make a read-write map.
    #[test]
    fn a_map_spec_takes_only_ro_after_the_guest_path() {
        let host = tempfile::tempdir().unwrap();
        let h = host.path().display();
        assert!(
            !VolumeMapping::parse(&format!("{h}:/data"))
                .unwrap()
                .read_only
        );
        assert!(
            VolumeMapping::parse(&format!("{h}:/data:ro"))
                .unwrap()
                .read_only
        );
        for bad in [
            format!("{h}:/data:rox"),
            format!("{h}:/data:rw"),
            format!("{h}:/data:ro:x"),
        ] {
            let Err(err) = VolumeMapping::parse(&bad) else {
                panic!("{bad} parsed");
            };
            assert!(
                format!("{err:#}").contains("expected HOST:GUEST[:ro]"),
                "{bad}: {err:#}"
            );
        }
    }

    /// A map inside a read-only map whose mount point the host directory does
    /// not have fails before boot, and the error names both maps and the
    /// directory to create. With that directory on the host the same maps pass.
    ///
    /// RED BEFORE THE FIX: nothing was checked. The VM booted and fc-agent
    /// created the mount point on the host through the outer map, which the
    /// guest had mounted read-write.
    #[test]
    fn a_mount_point_missing_from_a_read_only_map_fails_and_names_both_maps() {
        let outer = tempfile::tempdir().unwrap();
        let inner = tempfile::tempdir().unwrap();
        let maps = [
            map(outer.path(), "/data", true),
            map(inner.path(), "/data/cache", false),
        ];
        let mount_points = [
            mount_point("--map outer:/data:ro", "/data"),
            mount_point("--map inner:/data/cache", "/data/cache"),
        ];

        let error = check_mount_points_inside_read_only_maps(&maps, &mount_points)
            .expect_err("a mount point the read-only outer map does not have was accepted")
            .to_string();
        let missing = outer.path().join("cache");
        for named in [
            "--map inner:/data/cache".to_string(),
            format!("--map {}:/data:ro", outer.path().display()),
            missing.display().to_string(),
        ] {
            assert!(
                error.contains(&named),
                "the error does not name {named}: {error}"
            );
        }

        std::fs::create_dir(&missing).unwrap();
        check_mount_points_inside_read_only_maps(&maps, &mount_points)
            .expect("the mount point is a directory of the outer map's host directory");
    }

    /// What decides: the innermost map around the mount point, whether that
    /// map is read-only, and what its host directory has at the mount point.
    #[test]
    fn only_a_read_only_innermost_map_needs_the_mount_point_on_the_host() {
        let outer = tempfile::tempdir().unwrap();
        let middle = tempfile::tempdir().unwrap();
        std::fs::create_dir(outer.path().join("middle")).unwrap();
        std::fs::write(outer.path().join("file"), "not a directory").unwrap();
        std::os::unix::fs::symlink("/somewhere/in/the/guest", outer.path().join("link")).unwrap();

        let read_only = [map(outer.path(), "/a", true)];
        let read_write = [map(outer.path(), "/a", false)];
        let nested = [
            map(outer.path(), "/a", true),
            map(middle.path(), "/a/middle", false),
        ];

        let (read_only, read_write, nested) = (
            read_only.as_slice(),
            read_write.as_slice(),
            nested.as_slice(),
        );
        // (maps, mount point, whether the run is refused)
        let cases: Vec<(&[VolumeMapping], (String, String), bool)> = vec![
            // A read-write outer map: fc-agent creates the mount point through it.
            (read_write, mount_point("--map x:/a/new", "/a/new"), false),
            // Compared by path component: /ab is not inside /a.
            (read_only, mount_point("--map x:/ab", "/ab"), false),
            // A map is not inside itself.
            (read_only, mount_point("--map x:/a:ro", "/a"), false),
            // Disks and NFS shares are mounted by fc-agent too.
            (
                read_only,
                mount_point("--disk-dir x:/a/disk", "/a/disk"),
                true,
            ),
            (
                read_only,
                mount_point("--nfs x:/a/middle", "/a/middle"),
                false,
            ),
            // The parent is missing as well.
            (
                read_only,
                mount_point("--map x:/a/new/deep", "/a/new/deep"),
                true,
            ),
            // Something other than a directory is in the way.
            (read_only, mount_point("--map x:/a/file", "/a/file"), true),
            // The guest resolves a symlink in its own namespace.
            (
                read_only,
                mount_point("--map x:/a/link/sub", "/a/link/sub"),
                false,
            ),
            // The innermost map is read-write, so its mount point is created in it.
            (
                nested,
                mount_point("--map x:/a/middle/new", "/a/middle/new"),
                false,
            ),
        ];
        for (maps, point, refused) in cases {
            let result =
                check_mount_points_inside_read_only_maps(maps, std::slice::from_ref(&point));
            assert_eq!(
                result.is_err(),
                refused,
                "{} with {} map(s): {result:?}",
                point.0,
                maps.len()
            );
            if let Err(error) = result {
                assert!(
                    error.to_string().starts_with(&point.0),
                    "the error does not start with the argument {}: {error}",
                    point.0
                );
            }
        }
    }

    /// A guest path with `..` in it is refused when the run has a read-only
    /// map, because where `..` leads depends on the symlinks before it in the
    /// guest: with /var/run a link to /run, /var/run/../actual/inner is
    /// /actual/inner.
    ///
    /// RED BEFORE THE FIX: `..` was folded without the guest's filesystem, so
    /// that path read as /var/actual/inner, outside the read-only map at
    /// /actual, and passed with no inner directory in the map.
    #[test]
    fn a_guest_path_with_a_parent_component_is_refused_beside_a_read_only_map() {
        let outer = tempfile::tempdir().unwrap();
        let maps = [map(outer.path(), "/actual", true)];
        for guest in [
            "/var/run/../actual/inner",
            "/actual/../actual/inner",
            "/actual/inner/..",
        ] {
            let point = mount_point("--map inner:GUEST", guest);
            let error =
                check_mount_points_inside_read_only_maps(&maps, std::slice::from_ref(&point))
                    .expect_err(&format!("{guest} was accepted beside a read-only map"))
                    .to_string();
            assert!(
                error.contains(guest) && error.contains("`..`"),
                "{guest}: {error}"
            );
        }
        // The read-only map's own guest path is refused the same way.
        let written_with_parent = [map(outer.path(), "/mnt/../actual", true)];
        let error = check_mount_points_inside_read_only_maps(
            &written_with_parent,
            &[mount_point("--map x:GUEST", "/elsewhere")],
        )
        .expect_err("a read-only map at /mnt/../actual was accepted")
        .to_string();
        assert!(error.contains("/mnt/../actual"), "{error}");
        // `.` needs no filesystem: /actual/./inner is /actual/inner.
        let missing = outer.path().join("inner").display().to_string();
        let error = check_mount_points_inside_read_only_maps(
            &maps,
            &[mount_point("--map inner:GUEST", "/actual/./inner")],
        )
        .expect_err("/actual/./inner was accepted with no inner directory in the map")
        .to_string();
        assert!(error.contains(&missing), "{error}");
        // With no read-only map nothing is compared, and the guest resolves
        // the path.
        let read_write = [map(outer.path(), "/actual", false)];
        check_mount_points_inside_read_only_maps(
            &read_write,
            &[mount_point("--map x:GUEST", "/var/run/../actual/inner")],
        )
        .expect("no map is read-only");
    }

    /// The RunArgs of `fcvm podman run --name test <extra>`, parsed by clap.
    fn parse_run(extra: &[&str]) -> RunArgs {
        use clap::Parser;
        let mut argv = vec!["fcvm", "podman", "run", "--name", "test"];
        argv.extend_from_slice(extra);
        let cli = crate::cli::Cli::try_parse_from(argv).expect("the command line parses");
        match cli.cmd {
            crate::cli::Commands::Podman(podman) => match podman.cmd {
                crate::cli::PodmanCommands::Run(run) => run,
                crate::cli::PodmanCommands::Prepare(_) => panic!("expected podman run"),
            },
            _ => panic!("expected podman run"),
        }
    }

    /// fc-agent mounts the image store after the pmem devices, so a pmem mount point under
    /// it would be hidden. A disk there is mounted before the pmem devices.
    #[test]
    fn a_pmem_mount_point_under_the_image_store_is_refused() {
        let pmem = (
            "--pmem /images/c.ext4:/mnt/image-store/cache:ro".to_string(),
            "/mnt/image-store/cache".to_string(),
        );
        let store = (
            "fcvm mounts the image store of localhost/app:latest in the guest".to_string(),
            IMAGE_STORE_MOUNT_POINT.to_string(),
        );
        let error = check_pmem_mount_points(&[pmem.clone(), store])
            .expect_err("a pmem mount point under the image store was accepted")
            .to_string();
        assert!(error.contains("image store"), "{error}");
        let disk = (
            "--disk /images/d.raw:/mnt/image-store".to_string(),
            IMAGE_STORE_MOUNT_POINT.to_string(),
        );
        check_pmem_mount_points(&[pmem, disk]).expect("a disk is mounted before the pmem devices");
    }

    /// The prefix comparisons are lexical, so a `..` could put a share or a disk at or above
    /// a pmem mount point once the guest resolves it. With a pmem device, a `..` in any guest
    /// path is refused; without one this check refuses nothing.
    #[test]
    fn a_parent_component_in_any_mount_path_is_refused_with_pmem() {
        let pmem = (
            "--pmem /images/c.ext4:/mnt/cache:ro".to_string(),
            "/mnt/cache".to_string(),
        );
        let nfs = (
            "--nfs host:/mnt/other/..".to_string(),
            "/mnt/other/..".to_string(),
        );
        let error = check_pmem_mount_points(&[pmem, nfs.clone()])
            .expect_err("an NFS share at /mnt/other/.. was accepted beside a pmem device")
            .to_string();
        assert!(error.contains("'..'"), "{error}");
        check_pmem_mount_points(&[nfs]).expect("without a pmem device this check refuses nothing");
    }

    /// Every argument that makes fc-agent mount something is listed with its
    /// guest path, with and without `:ro`, in the order maps, disks, disk
    /// directories, NFS shares, and the image store last when the run mounts
    /// one. A `--pmem` image path can hold ':', which its mount path cannot.
    #[test]
    fn every_mounting_argument_is_listed_with_its_guest_path() {
        let host = tempfile::tempdir().unwrap();
        let host = host.path().display().to_string();
        let specs = [
            ("--map", format!("{host}:/data")),
            ("--map", format!("{host}:/data/ro:ro")),
            ("--disk", "/images/a.raw:/disk".to_string()),
            ("--disk", "/images/b.raw:/disk/ro:ro".to_string()),
            ("--disk-dir", "/dirs/a:/disk-dir".to_string()),
            ("--disk-dir", "/dirs/b:/disk-dir/ro:ro".to_string()),
            ("--pmem", "/images/c.ext4:/pmem:ro".to_string()),
            (
                "--pmem",
                "/images/2026-10-07T12:00/d.ext4:/pmem2:ro".to_string(),
            ),
            ("--nfs", "/shares/a:/nfs".to_string()),
            ("--nfs", "/shares/b:/nfs/ro:ro".to_string()),
        ];
        // Flags interleaved, so the order of the list is not the order typed.
        let mut argv: Vec<&str> = Vec::new();
        for (flag, spec) in specs.iter().rev() {
            argv.extend([*flag, spec.as_str()]);
        }
        argv.push("localhost/app:latest");
        let args = parse_run(&argv);
        let maps: Vec<VolumeMapping> = args
            .map
            .iter()
            .map(|spec| VolumeMapping::parse(spec).unwrap())
            .collect();
        assert_eq!(
            maps.iter().map(|map| map.read_only).collect::<Vec<_>>(),
            [true, false],
            "the maps as parsed"
        );

        let listed = |argument: String, guest: &str| (argument, guest.to_string());
        let mut want = vec![
            listed(format!("--map {host}:/data/ro:ro"), "/data/ro"),
            listed(format!("--map {host}:/data"), "/data"),
            listed("--disk /images/b.raw:/disk/ro:ro".into(), "/disk/ro"),
            listed("--disk /images/a.raw:/disk".into(), "/disk"),
            listed("--disk-dir /dirs/b:/disk-dir/ro:ro".into(), "/disk-dir/ro"),
            listed("--disk-dir /dirs/a:/disk-dir".into(), "/disk-dir"),
            listed(
                "--pmem /images/2026-10-07T12:00/d.ext4:/pmem2:ro".into(),
                "/pmem2",
            ),
            listed("--pmem /images/c.ext4:/pmem:ro".into(), "/pmem"),
            listed("--nfs /shares/b:/nfs/ro:ro".into(), "/nfs/ro"),
            listed("--nfs /shares/a:/nfs".into(), "/nfs"),
        ];
        assert_eq!(guest_mount_points(&args, &maps, false), want);

        want.push(listed(
            "fcvm mounts the image store of localhost/app:latest in the guest".into(),
            IMAGE_STORE_MOUNT_POINT,
        ));
        assert_eq!(guest_mount_points(&args, &maps, true), want);

        assert_eq!(guest_path_of_spec("/images/a.raw"), None);
    }

    /// A container that runs as a non-root user gets its image disk mounted at
    /// `IMAGE_STORE_RAW_MOUNT_POINT` and bound at the image store, so the host lists
    /// that mount point too; root, and a run with no user, mount the disk at the store.
    #[test]
    fn a_non_root_user_adds_the_raw_image_store_mount_point() {
        for (user, listed) in [
            (Some("1000:1000"), true),
            (Some("0:0"), false),
            (None, false),
        ] {
            let mut argv = Vec::new();
            if let Some(user) = user {
                argv.extend(["--user", user]);
            }
            argv.push("localhost/app:latest");
            let args = parse_run(&argv);
            let points = guest_mount_points(&args, &[], true);
            assert_eq!(
                points
                    .iter()
                    .any(|(_, guest)| guest == IMAGE_STORE_RAW_MOUNT_POINT),
                listed,
                "--user {user:?}: {points:?}"
            );
            assert!(
                points
                    .iter()
                    .any(|(_, guest)| guest == IMAGE_STORE_MOUNT_POINT),
                "--user {user:?}: {points:?}"
            );
            assert!(
                !guest_mount_points(&args, &[], false)
                    .iter()
                    .any(|(_, guest)| guest == IMAGE_STORE_RAW_MOUNT_POINT),
                "--user {user:?}: no image store, no raw mount point"
            );
        }
    }

    /// fc-agent mounts the raw image store disk after the pmem devices, so a `--pmem`
    /// mount point under it would be hidden; the host refuses it before boot.
    #[test]
    fn a_pmem_mount_point_under_the_raw_image_store_is_refused() {
        let args = parse_run(&[
            "--user",
            "1000:1000",
            "--pmem",
            "/images/a.ext4:/run/fcvm-image-store-raw/cache:ro",
            "localhost/app:latest",
        ]);
        let points = guest_mount_points(&args, &[], true);
        let err = check_pmem_mount_points(&points).expect_err("the pmem mount point is hidden");
        assert!(
            format!("{err:#}").contains("/run/fcvm-image-store-raw"),
            "{err:#}"
        );
    }

    /// The host's list of mount points is fc-agent's. Besides the mount points
    /// of the plan's volumes, disks and NFS shares (fc-agent/src/mounts.rs),
    /// the one directory fc-agent creates with an error that fails the boot is
    /// the image store, at the path this file checks, and it creates it after
    /// the volumes are mounted.
    #[test]
    fn the_image_store_is_the_only_other_mount_point_fc_agent_creates() {
        let read = |file: &str| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fc-agent/src")
                .join(file);
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        };
        // Every create_dir_all whose failure is not thrown away, per file.
        let fatal_creations = |file: &str| -> Vec<String> {
            read(file)
                .lines()
                .map(str::trim)
                .filter(|line| line.contains("create_dir_all(") && !line.starts_with("let _ ="))
                .map(str::to_string)
                .collect()
        };

        let container = read("container.rs");
        for constant in [
            format!("pub const IMAGE_STORE_PATH: &str = \"{IMAGE_STORE_MOUNT_POINT}\";"),
            format!("pub const IMAGE_STORE_RAW_PATH: &str = \"{IMAGE_STORE_RAW_MOUNT_POINT}\";"),
        ] {
            assert!(
                container.contains(&constant),
                "fc-agent's image store paths differ from the host's. Expected in \
                 fc-agent/src/container.rs: {constant}"
            );
        }
        let mount_overlay_image = &container[container
            .find("pub fn mount_overlay_image(")
            .expect("mount_overlay_image is in container.rs")..];
        let mount_overlay_image =
            &mount_overlay_image[..mount_overlay_image.find("\n}\n").unwrap()];
        assert!(
            mount_overlay_image.contains("let mount_path = IMAGE_STORE_PATH;"),
            "fc-agent does not mount the image store at IMAGE_STORE_PATH"
        );
        // The four `create_dir_all(dir)` below make /run/fcvm, each for a file of its
        // own. Each is held inside its function, so moving one elsewhere (to a mount
        // point) fails here even though the count below stays the same.
        const MAKES_RUN_FCVM: &str =
            "std::fs::create_dir_all(dir).with_context(|| format!(\"creating {dir:?}\"))?;";
        for function in [
            "pub fn record_exit_code(",
            "pub fn mark_taken_over(",
            "pub fn mark_restored(",
            "    pub fn store(&self, path: &Path) -> Result<()> {",
        ] {
            let body = &container[container
                .find(function)
                .unwrap_or_else(|| panic!("{function} is not in container.rs"))..];
            let end = if function.starts_with("    ") {
                "\n    }\n"
            } else {
                "\n}\n"
            };
            let body = &body[..body.find(end).unwrap()];
            assert_eq!(
                body.matches(MAKES_RUN_FCVM).count(),
                1,
                "{function} no longer makes the directory of the file it writes"
            );
        }
        assert_eq!(
            fatal_creations("container.rs"),
            [
                "std::fs::create_dir_all(mount_path).context(\"creating image store mount point\")?;",
                "std::fs::create_dir_all(IMAGE_STORE_RAW_PATH)",
                // Not mount points (#2158): the container's cgroup on cgroupfs, made before
                // podman starts (`start_in_cgroup`), and /run/fcvm for the launch record and
                // the take-over mark, whose failures do not fail the boot, for the
                // container's exit code (`record_exit_code`, #2305), whose failure is a
                // warning, and for the restore's mark (`mark_restored`, #2305), written by a
                // restore and not by the boot.
                "std::fs::create_dir_all(cgroup)?;",
                "std::fs::create_dir_all(dir).with_context(|| format!(\"creating {dir:?}\"))?;",
                "std::fs::create_dir_all(dir).with_context(|| format!(\"creating {dir:?}\"))?;",
                "std::fs::create_dir_all(dir).with_context(|| format!(\"creating {dir:?}\"))?;",
                "std::fs::create_dir_all(dir).with_context(|| format!(\"creating {dir:?}\"))?;",
            ],
            "fc-agent/src/container.rs creates another directory whose failure fails the boot. \
             If it does so after the volumes are mounted, add it to guest_mount_points"
        );
        assert_eq!(
            fatal_creations("agent.rs"),
            Vec::<String>::new(),
            "fc-agent/src/agent.rs creates a directory whose failure fails the boot. If it \
             does so after the volumes are mounted, add it to guest_mount_points"
        );
        assert_eq!(
            fatal_creations("mounts.rs"),
            [
                "if let Err(e) = std::fs::create_dir_all(&vol.guest_path) {",
                "std::fs::create_dir_all(&pmem.mount_path)",
                "if let Err(e) = std::fs::create_dir_all(&disk.mount_path) {",
                "if let Err(e) = std::fs::create_dir_all(&share.mount_path) {",
            ],
            "fc-agent/src/mounts.rs creates a mount point guest_mount_points does not know"
        );

        let agent = read("agent.rs");
        let volumes = agent
            .find("mounts::mount_fuse_volumes(")
            .expect("agent.rs mounts the FUSE volumes");
        let image = agent
            .find("container::mount_overlay_image(")
            .expect("agent.rs mounts the overlay image");
        assert!(
            volumes < image,
            "fc-agent mounts the image store before the volumes, so a map can cover it"
        );
    }
}
