use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::fs;
use tracing::info;

use crate::guest_protocols::GuestProtocols;
use crate::network::NetworkConfig;

/// Validate a snapshot tag before it can participate in any path operation.
pub fn validate_snapshot_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 128 {
        anyhow::bail!("snapshot name must contain 1 to 128 characters");
    }
    if name == "."
        || name == ".."
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
    {
        anyhow::bail!(
            "invalid snapshot name '{}': use only ASCII letters, digits, '-', '_', or '.'",
            name
        );
    }
    Ok(())
}

/// [`validate_snapshot_name`], for a snapshot about to be created. A snapshot's lock, staging,
/// replacement and stage-lock files sit beside its directory as `<name>.<suffix>`
/// (`snapshot_sibling`), so a new name ending in one of those suffixes would be another snapshot's
/// file: `base.stage-lock` is the stage lock of `base`. A snapshot that already has such a name
/// can still be read, served and deleted, so only creation refuses it.
pub fn validate_new_snapshot_name(name: &str) -> Result<()> {
    validate_snapshot_name(name)?;
    if let Some(suffix) = SNAPSHOT_SIBLING_SUFFIXES
        .iter()
        .find(|suffix| name.ends_with(&format!(".{suffix}")))
    {
        anyhow::bail!(
            "invalid snapshot name '{name}': a name ending in '.{suffix}' names another snapshot's \
             auxiliary file"
        );
    }
    Ok(())
}

/// The suffixes of the files fcvm keeps beside a snapshot's directory (`<name>.<suffix>`).
pub const SNAPSHOT_SIBLING_SUFFIXES: &[&str] = &["lock", "creating", "old", "stage-lock"];

fn default_health_check_timeout() -> u64 {
    5
}

/// Host/guest protocol version for the immutable TCP generation boundary that
/// is captured in every current memory snapshot.
pub const SNAPSHOT_NETWORK_BOUNDARY_VERSION: u32 = 1;

/// Version of the container start notification (#1161): fc-agent tells the host when
/// podman reports the container running, after a restore too, and a container it
/// creates reports its start through `--sdnotify=conmon`. The health monitor of a VM
/// without an HTTP health check waits for that notification. A snapshot made before it
/// existed restores an fc-agent that never re-sends it, or a captured container that
/// `podman start` never reports, so its clones would never be healthy. Such a snapshot
/// is refused when it is loaded.
pub const SNAPSHOT_CONTAINER_START_VERSION: u32 = 1;

/// The same notification, in a snapshot whose VM had `--host-loopback-ports`. An fcvm from
/// before that option would restore it without the limit, and refuses every version but
/// [`SNAPSHOT_CONTAINER_START_VERSION`] (one from before #1161 reads no version).
pub const SNAPSHOT_LIMITED_CONTAINER_START_VERSION: u32 = 2;

/// Type of snapshot - distinguishes user-created from system-generated
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SnapshotType {
    /// Created by user via `fcvm snapshot create`
    User,
    /// Auto-created by podman snapshot feature (cache)
    System,
}

impl std::fmt::Display for SnapshotType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SnapshotType::User => write!(f, "user"),
            SnapshotType::System => write!(f, "system"),
        }
    }
}

/// Kind of snapshot — distinguishes a full memory+disk snapshot from a
/// disk-only snapshot (no memory image; clones cold-boot from the captured disk).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SnapshotKind {
    /// Memory + disk snapshot; clones resume mid-execution via UFFD.
    Full,
    /// Disk-only snapshot; clones cold-boot fresh from the captured disk.
    DiskOnly,
}

impl std::fmt::Display for SnapshotKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SnapshotKind::Full => write!(f, "full"),
            SnapshotKind::DiskOnly => write!(f, "disk-only"),
        }
    }
}

/// The directory inside a snapshot's directory that holds its disks (`disk.raw` and
/// the extra disks). It is a btrfs subvolume where the store allows one, so a clone
/// gets its disks as one subvolume snapshot of it (`DiskManager::create_cow_disk`),
/// and it holds nothing else, so that snapshot carries nothing to unlink and the
/// kernel flushes nothing but the disks (reflinks, so already clean) to take it.
pub const SNAPSHOT_DISK_SUBDIR: &str = "disk";

/// Host-local directory beside `disk/` holding read-only reflinked replicas of `disk.raw`
/// (`0.raw`..`7.raw`) so concurrent `FICLONE` clones do not serialize on a single source
/// inode's `i_rwsem` (`lock_two_nondirectories`). Skipped by `snapshot export`.
pub const SNAPSHOT_DISK_SHARDS_SUBDIR: &str = "disk-shards";

/// The memory file's name in a snapshot's directory.
pub const SNAPSHOT_MEMORY_FILE: &str = "memory.bin";

/// The VM state file's name in a snapshot's directory.
pub const SNAPSHOT_VMSTATE_FILE: &str = "vmstate.bin";

/// The root disk's name in a snapshot's disk directory.
pub const SNAPSHOT_DISK_FILE: &str = "disk.raw";

/// Where a snapshot directory keeps its disks.
pub fn snapshot_disk_dir(snapshot_dir: &Path) -> PathBuf {
    snapshot_dir.join(SNAPSHOT_DISK_SUBDIR)
}

/// The snapshot that an overlay is on, and the overlay's own files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayOf {
    pub generation: uuid::Uuid,
    /// The digest of each file but `config.json` (`crate::storage::overlay::digest`), so that a
    /// copy that lacks a part, or has one of another save, is not taken for the snapshot.
    pub files: std::collections::BTreeMap<String, String>,
    /// The overlay is on the disks already, and they are in its own directory: `snapshot import
    /// --throwaway` took them from the snapshot it is on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on_disks: bool,
}

/// An AMD host's CPU, as far as a snapshot depends on it. A guest's kernel chose its
/// speculation mitigations for the CPU it booted on, and on AMD the choice follows the CPU
/// family: a Zen 5 guest (family 0x1a) leaves Safe RET off, which Zen 4 (0x19) needs (#3263).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCpu {
    pub vendor: String,
    pub family: u32,
}

/// Snapshot configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotConfig {
    pub name: String,
    pub vm_id: String,
    /// Unique identity for this atomically-installed snapshot generation.
    ///
    /// Cache invalidation carries this value from the exact generation that a
    /// restore attempted. A later creator can replace the same tag after the
    /// restore releases its shared generation lease; conditional invalidation
    /// must not delete that replacement.
    pub generation_id: uuid::Uuid,
    /// Required restore-safety protocol. A full snapshot without this exact
    /// version may resume with external ingress live before socket cleanup, so
    /// it must be rejected by the host before the VMM is started.
    pub network_boundary_version: u32,
    /// The container start notification version of the VM this snapshot was taken
    /// from ([`SNAPSHOT_CONTAINER_START_VERSION`], or
    /// [`SNAPSHOT_LIMITED_CONTAINER_START_VERSION`] with `metadata.host_loopback_ports`).
    /// Required: a snapshot without it is refused, see the first constant.
    pub container_start_version: u32,
    /// The version of each protocol the captured fc-agent speaks with its host. A memory
    /// snapshot is restored and imported only when they are this fcvm's
    /// (`crate::guest_protocols::check`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_protocols: Option<GuestProtocols>,
    /// Original VM lineage retained for disk redirects and diagnostics.
    /// When a VM is restored from cache/snapshot, its vmstate still references
    /// the original VM's paths. When snapshotting such a VM, we preserve this
    /// original_vm_id. `source_vsock_socket_path` below is authoritative for
    /// vsock redirection; an ID cannot represent a custom `--vsock-dir`.
    #[serde(default)]
    pub original_vsock_vm_id: Option<String>,
    /// Exact host-side vsock base path embedded in the VMM state.
    ///
    /// This is not necessarily `vm_runtime_dir(original_vsock_vm_id)/vsock.sock`:
    /// a cold source may use `--vsock-dir`, a snapshot of a clone restored with a
    /// vsock override embeds the clone's own listener, and one restored without it
    /// (Firecracker before 1.16.0) still embeds its ancestor's path.
    pub source_vsock_socket_path: PathBuf,
    /// Parent snapshot name used as the diff base for this snapshot's memory.
    /// - Full snapshots: None (no diff base needed)
    /// - Diff snapshots: Some("parent-name") — memory.bin was created by merging
    ///   the diff onto parent's memory.bin
    ///
    /// This creates a walkable chain: startup → pre-start → None.
    /// Used for validation: the diff base must come from the same VM or its
    /// restore-source to avoid memory corruption.
    #[serde(default)]
    pub parent_snapshot: Option<String>,
    /// What this snapshot is an overlay on (`crate::commands::snapshot_overlay`). It has no memory
    /// image, and `disk_path` is that snapshot's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_of: Option<OverlayOf>,
    /// Content-addressed cache key whose content this generation holds.
    ///
    /// Set for every snapshot the podman cache installs. A generation installed under
    /// its own key repeats that key here; `podman prepare --tag` installs the same
    /// content under a caller-chosen `name`, and this is the only record of which
    /// content it holds. `None` for `snapshot create`, which captures a live VM rather
    /// than a config, and for generations written before this field existed — those
    /// self-identify through `name`, so read this through
    /// `SnapshotConfig::content_key()` rather than directly.
    #[serde(default)]
    pub content_key: Option<String>,
    pub memory_path: PathBuf,
    pub vmstate_path: PathBuf,
    pub disk_path: PathBuf,
    /// Exact total extents across the snapshot's `disk/` files, counted once when the
    /// snapshot is published or imported. Lets clones decide between small-disk reflink and
    /// subvolume snapshot without a clone-time FIEMAP walk. `None` when the disk exceeds the
    /// extent scan limit, for snapshots written before this field existed, or on filesystems
    /// that do not report extents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_extents: Option<u64>,
    /// The parts of the memory file, as offset and length, that hold only zeros, in whole 2 MiB
    /// blocks (`crate::uffd::free_ranges`). A File restore gets them, so that Firecracker
    /// does not look for them itself: on btrfs and tmpfs, 100 restores of one snapshot at once
    /// waited over 180 ms for each other there. The memory file does not change after this is
    /// recorded. `None` for a snapshot written before this field existed, one without a memory
    /// file, or on a filesystem whose answer cannot be relied on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_ranges: Option<Vec<[u64; 2]>>,
    pub created_at: jiff::Timestamp,
    /// Type of snapshot: User (explicit) or System (auto-generated cache)
    pub snapshot_type: SnapshotType,
    /// Full (memory+disk) vs DiskOnly (no memory image — clones cold-boot).
    pub kind: SnapshotKind,
    pub metadata: SnapshotMetadata,
}

impl SnapshotConfig {
    /// The content-addressed cache key this generation holds.
    ///
    /// Falls back to `name` so a generation installed under its own key — every
    /// podman cache entry before `content_key` existed, and every untagged one since —
    /// answers the same question without a migration.
    pub fn content_key(&self) -> &str {
        self.content_key.as_deref().unwrap_or(self.name.as_str())
    }

    /// The protocols that the fc-agent of a clone speaks. A memory snapshot brings its agent
    /// along; a disk-only one boots this fcvm's own.
    pub fn clone_guest_protocols(&self) -> Option<GuestProtocols> {
        match self.kind {
            SnapshotKind::Full => self.guest_protocols.clone(),
            SnapshotKind::DiskOnly => Some(crate::guest_protocols::ours()),
        }
    }
}

/// Identity of one installed snapshot generation.
///
/// The UUID makes every newly-created generation distinct. The config digest
/// also detects an in-place metadata change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotGeneration {
    generation_id: uuid::Uuid,
    config_digest: [u8; 32],
}

impl SnapshotGeneration {
    fn from_config(config: &SnapshotConfig, config_json: &[u8]) -> Self {
        Self {
            generation_id: config.generation_id,
            config_digest: Sha256::digest(config_json).into(),
        }
    }

    /// UUID written into the exact installed `config.json` generation.
    pub fn generation_id(&self) -> uuid::Uuid {
        self.generation_id
    }

    /// SHA-256 of the exact installed `config.json` bytes.
    pub fn config_digest_hex(&self) -> String {
        hex::encode(self.config_digest)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMetadata {
    pub image: String,
    pub vcpu: u8,
    pub memory_mib: u32,
    pub network_config: NetworkConfig,
    /// Volume mounts from the baseline VM (for clone volume support)
    #[serde(default)]
    pub volumes: Vec<SnapshotVolumeConfig>,
    /// Health check URL from the baseline VM (None = no HTTP health check)
    #[serde(default)]
    pub health_check_url: Option<String>,
    /// Health check timeout in seconds (default 5)
    #[serde(default = "default_health_check_timeout")]
    pub health_check_timeout: u64,
    /// The command the guest runs inside the container after every restore, before
    /// the clone is published; see `--on-restore`.
    #[serde(default)]
    pub restore_hook: Option<String>,
    /// The guest's transparent huge page mode when the snapshot was taken
    /// (`--guest-thp`); none is the kernel's own. Not part of the cache key: a
    /// restore applies its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_thp: Option<String>,
    /// Whether the snapshot's fc-agent applies the huge page mode a restore sends. An
    /// fc-agent from before `--guest-thp` ignores it and reports the restore done, so a
    /// mode cannot be asked of such a snapshot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub guest_thp_restore: bool,
    /// Whether the snapshot's fc-agent can hold the wall clock (`snapshot run
    /// --hold-wall-clock`). One from before the option ignores what the restore sends and
    /// steps the clock.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clock_hold_restore: bool,
    /// The source VM's `--dns`, which names the guest's resolver whatever host runs
    /// it: `Some(None)` when it had none, and a restore gives the guest the restoring
    /// host's resolvers. `None` is a snapshot made before this was recorded; read it
    /// through [`SnapshotMetadata::source_dns_override`].
    #[serde(
        default,
        deserialize_with = "crate::state::present",
        skip_serializing_if = "Option::is_none"
    )]
    pub dns_override: Option<Option<String>>,
    /// Whether VM uses 2MB hugepage-backed memory
    #[serde(default)]
    pub hugepages: bool,
    /// Whether the source VM's memory was advised for the host's transparent huge pages. The
    /// VMM's state records that setting too, and a restore asks for 4 KiB memory instead.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_thp: bool,
    /// Extra disk images from the baseline VM (for clone disk-dir support)
    #[serde(default)]
    pub extra_disks: Vec<SnapshotExtraDisk>,
    /// Read-only virtio-pmem images from the baseline VM, in device order. Each path
    /// is a pmem store entry; Firecracker records it and reopens it on restore, and
    /// restore refuses an entry that is gone or whose inode, length or modification
    /// time changed.
    #[serde(default)]
    pub pmem_devices: Vec<crate::state::types::PmemDevice>,
    /// NFS shares from the baseline VM. The restore path re-exports these for
    /// the new VM (the baseline's /etc/exports.d entry dies with the baseline)
    /// and fc-agent remounts them in the guest after the transport reset.
    #[serde(default)]
    pub nfs_shares: Vec<crate::state::types::NfsShare>,
    /// Username for rootless container health checks (e.g., "ubuntu")
    #[serde(default)]
    pub username: Option<String>,
    /// User spec (UID:GID) for rootless podman in the VM
    #[serde(default)]
    pub user: Option<String>,
    /// Published port mappings inherited by clones
    #[serde(default)]
    pub port_mappings: Vec<crate::network::PortMapping>,
    /// The guest ports the guest was set up to publish when it booted (fc-agent DNATs
    /// each TCP one to its loopback). `port_mappings` are the host listeners, and a
    /// clone restored from memory keeps its snapshot's guest set whatever it publishes
    /// on the host. None when written before this field existed: `guest_ports()` then
    /// reads the set from `port_mappings`.
    #[serde(default)]
    pub published_guest_ports: Option<Vec<crate::network::GuestPort>>,
    /// Guest localhost ports forwarded to the host's loopback (--forward-localhost),
    /// inherited by clones so routed mode re-establishes the host-side relay on restore
    #[serde(default)]
    pub forward_localhost: Vec<u16>,
    /// The source's `--host-loopback-ports`, which `snapshot run` applies unless it is given
    /// its own list. None, and absent from the file: the source reached every port and
    /// address of its host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_loopback_ports: Option<crate::network::HostLoopbackPorts>,
    /// Network mode (bridged, rootless, routed) inherited by clones
    #[serde(default)]
    pub network_mode: crate::firecracker::FcNetworkMode,
    /// Explicit routable IPv6 /64 prefix for routed mode (skips auto-detect and MASQUERADE)
    #[serde(default)]
    pub ipv6_prefix: Option<String>,
    /// Whether PTY is allocated for the container
    #[serde(default)]
    pub tty: bool,
    /// Whether stdin is forwarded to the container
    #[serde(default)]
    pub interactive: bool,
    /// Kernel profile the source VM booted with (None = "default"). Cold-boot
    /// clones and reboot plans resolve the same profile so a btrfs/nested-profile
    /// disk boots with a kernel that can actually mount it.
    #[serde(default)]
    pub kernel_profile: Option<String>,
    /// The host kernel release the snapshot was taken under, recorded only when the source's
    /// kernel profile runs KVM in its guest (`KernelProfile::guest_kvm`). That guest's vCPU
    /// state holds nested virtualization state the host kernel's KVM wrote, which a restore
    /// cannot reconcile under another kernel: a phone snapshot taken on a 7.3.3 host and
    /// restored on a 6.18.60 one lost its emulator (the GPU hook's retake exited 137). A
    /// restore under another release is refused ([`SnapshotMetadata::check_host_kernel`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_kernel: Option<String>,
    /// The CPU of the AMD host the snapshot was taken on ([`HostCpu`]). A restore on an AMD
    /// host of another family is refused ([`SnapshotMetadata::check_host_cpu`]). None, and
    /// absent from the file, on every other host and in older snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_cpu: Option<HostCpu>,
    /// Image delivery mode of the source ("overlay" | "btrfs" | "archive");
    /// None for registry-pulled images.
    #[serde(default)]
    pub image_mode: Option<String>,
    /// Host path of the read-only image device the source had attached (overlay
    /// additionalImageStore or docker archive). Content-addressed cache file —
    /// cold-boot clones re-attach it so the captured container's image layers
    /// stay reachable.
    #[serde(default)]
    pub image_disk_path: Option<PathBuf>,
    /// Build identity (SHA-256, `utils::image_disk_digest`) of that disk when the source VM
    /// booted. `podman load` randomizes overlay layer link IDs per build, so a
    /// restore against a REBUILT disk at the same path pairs the captured
    /// container with links that no longer exist ("readlink .../overlay/l/…").
    /// Restore verifies the current file against this and treats a mismatch as
    /// an unusable snapshot. None for pre-field snapshots and non-overlay
    /// modes (fail-open for legacy artifacts, by design).
    #[serde(default)]
    pub image_disk_identity: Option<String>,
    /// The image disk is attached as virtio-pmem, which a restore cannot change: the
    /// vmstate holds the device.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub image_disk_pmem: bool,
    /// Which VMM backend created this snapshot. Restore must use the same backend
    /// (the memory image format is VMM-specific). Defaults to Firecracker for snapshots
    /// written before this field existed (#632 P2).
    #[serde(default)]
    pub hypervisor: crate::hypervisor::Backend,
    /// Firecracker binary that created this snapshot. Restores run on it, because
    /// a Firecracker that writes a newer snapshot format rejects an older one.
    /// None for Cloud Hypervisor snapshots and for snapshots written before this
    /// field existed; those restore on the binary their kernel profile resolves to.
    #[serde(default)]
    pub firecracker_bin: Option<PathBuf>,
    /// The first line that binary prints for `--version`. Its suffixes name what the build can
    /// do (`crate::guest_protocols::check_firecracker_feature`). None when it was not recorded
    /// or could not be read.
    #[serde(default)]
    pub firecracker_version: Option<String>,
    /// What the Cloud Hypervisor that wrote this snapshot prints for `--version`
    /// (`cloud-hypervisor v55.0-117-g4969a51a3d3f`). A restore runs only on a build that
    /// prints the same, because Cloud Hypervisor's saved state is its own build's. None
    /// for Firecracker snapshots, and for Cloud Hypervisor snapshots written before this
    /// field existed, which no restore accepts.
    #[serde(default)]
    pub cloud_hypervisor_version: Option<String>,
    /// Balloon target in MiB the source VM booted with (--balloon). A memory
    /// restore gets the device from the VMM state. The cold boots, which are a
    /// disk-only clone and a restored clone's relaunch after a guest reboot,
    /// attach the device at this target. None when the source had no balloon
    /// device and for snapshots written before this field existed; those
    /// cold-boot without one.
    #[serde(default)]
    pub balloon_mib: Option<u32>,
    /// Whether the source VM's balloon device offers free page reporting, as its
    /// VMM reported it when the snapshot was taken. A memory restore gets the
    /// setting back with the device, and nothing can change it there. The cold
    /// boots attach the device with it. False when the source had no balloon
    /// device.
    #[serde(default)]
    pub balloon_free_page_reporting: bool,
    /// Queues of each drive when the source was booted with more than one. A
    /// memory restore gets them back with the devices, and nothing can change them there. A
    /// cold boot of the disk attaches its drives with as many. None for one queue, which is
    /// also what a snapshot without the field has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_queues: Option<u16>,
    /// The order the guest reported free pages at (`page_reporting_order`; a reported block
    /// is at least 4 KiB << order), read from the guest's
    /// `/sys/module/page_reporting/parameters/page_reporting_order` just before the pause
    /// when its balloon offers free page reporting. It holds the boot argument
    /// `page_reporting.page_reporting_order=` or a later write inside the guest. None when
    /// reporting is off, when the read failed, and for snapshots written before this field
    /// existed; a restore then assumes [`DEFAULT_PAGE_REPORTING_ORDER`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_reporting_order: Option<u32>,
    /// GPUs the source parked for this snapshot (`snapshot create --gpu-warm`): its
    /// CUDA processes are checkpointed into guest memory and wait to be restored onto
    /// this many GPUs. A restore must attach exactly this many (`--gpu`); 0 for every
    /// other snapshot.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub parked_gpus: usize,
    /// What ran in the source VM's guest (`VmConfig::guest`). `snapshot run` restores a
    /// raw guest's snapshot without fc-agent's restore handshake. Linux for snapshots
    /// written before this field existed, and not written for a Linux guest.
    #[serde(default, skip_serializing_if = "crate::state::types::Guest::is_linux")]
    pub guest: crate::state::types::Guest,
    /// The guest port a raw guest's health probe asks for an RDP connection confirm
    /// (`VmConfig::health_port`). None for a Linux guest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_port: Option<u16>,
    /// The UEFI firmware a raw guest booted (`VmConfig::firmware`), which a raw clone boots
    /// again when its guest restarts. None for a Linux guest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<PathBuf>,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// The order a guest reports free pages at unless told otherwise. virtio_balloon leaves
/// `page_reporting_order` to `pageblock_order` (it sets its own order only on arm64 with
/// 64 KiB pages), which is 9 on fcvm's 4 KiB-page guest kernels: 2 MiB blocks.
pub const DEFAULT_PAGE_REPORTING_ORDER: u32 = 9;

/// The guest page size `page_reporting_order` counts in. fcvm's guest kernels use 4 KiB
/// pages on both architectures (the arm64 configs leave `CONFIG_ARM64_4K_PAGES` at its
/// default).
pub const GUEST_PAGE_BYTES: u64 = 4096;

/// Parse what the guest's `page_reporting_order` parameter reads. The kernel holds -1
/// (read back as 4294967295) until a reporting device registers, and a value above
/// `MAX_PAGE_ORDER` is never stored, so anything that is not an order a block can have is
/// no order at all.
pub fn parse_page_reporting_order(text: &str) -> Option<u32> {
    text.trim().parse::<u32>().ok().filter(|order| *order <= 10)
}

impl SnapshotMetadata {
    /// Refuse a restore under a host kernel other than the one a nested-KVM snapshot was
    /// taken under (`host_kernel`), before anything starts. A snapshot that records none
    /// restores anywhere.
    pub fn check_host_kernel(&self, snapshot: &str, running: &str) -> anyhow::Result<()> {
        match self.host_kernel.as_deref() {
            Some(taken) if taken != running => anyhow::bail!(
                "snapshot {snapshot} was taken under host kernel {taken}, and this host runs \
                 {running}: its guest runs KVM, and the nested virtualization state in its vCPUs \
                 restores only under the host kernel that wrote it. Take the snapshot again on \
                 this host kernel, or boot {taken}"
            ),
            _ => Ok(()),
        }
    }

    /// Refuse a restore on an AMD host of another CPU family than the snapshot's
    /// (`host_cpu`), before anything starts. `running` is None on a host that is not AMD
    /// ([`crate::utils::amd_host_cpu`]), which refuses nothing, as a snapshot that records
    /// no CPU does.
    pub fn check_host_cpu(&self, snapshot: &str, running: Option<&HostCpu>) -> anyhow::Result<()> {
        match (&self.host_cpu, running) {
            (Some(taken), Some(running)) if taken != running => anyhow::bail!(
                "snapshot {snapshot} was taken on an {} CPU of family {:#x}, and this host's \
                 is an {} CPU of family {:#x}: the snapshot's guest kernel chose its \
                 speculation mitigations for the CPU it booted on. Take the snapshot again on \
                 a host of family {:#x}",
                taken.vendor,
                taken.family,
                running.vendor,
                running.family,
                running.family
            ),
            _ => Ok(()),
        }
    }

    /// The source VM's `--dns`, or `None` when this snapshot cannot say.
    ///
    /// A snapshot made before `dns_override` was recorded names its resolver only in
    /// `network_config.dns_server`. In rootless mode that field is set by --dns and
    /// nothing else (pasta reports no resolver of its own), so it is the override. In
    /// bridged and routed mode it may be --dns or the resolver the host chose.
    pub fn known_dns_override(&self) -> Option<Option<&str>> {
        match &self.dns_override {
            Some(recorded) => Some(recorded.as_deref()),
            None if matches!(
                self.network_mode,
                crate::firecracker::FcNetworkMode::Rootless
            ) =>
            {
                Some(self.network_config.dns_server.as_deref())
            }
            None => None,
        }
    }

    /// The resolver a restore of this snapshot is given as its source's --dns. A
    /// bridged or routed snapshot that cannot say keeps the resolver it recorded, as
    /// every restore did when it was made.
    pub fn source_dns_override(&self) -> Option<&str> {
        self.known_dns_override()
            .unwrap_or(self.network_config.dns_server.as_deref())
    }

    /// The guest ports this snapshot's guest was set up to publish: the recorded set, or the guest
    /// side of `port_mappings` when none is recorded.
    pub fn guest_ports(&self) -> Vec<crate::network::GuestPort> {
        self.published_guest_ports
            .clone()
            .unwrap_or_else(|| crate::network::GuestPort::of(&self.port_mappings))
    }

    /// The balloon device a cold boot from this snapshot attaches, or None when the
    /// source had no device: the recorded target and free page reporting switch.
    pub fn balloon_device(&self) -> Option<crate::firecracker::BalloonDevice> {
        self.balloon_mib
            .map(|target_mib| crate::firecracker::BalloonDevice {
                target_mib,
                free_page_reporting: self.balloon_free_page_reporting,
            })
    }

    /// Record the balloon device the VMM reports, or that it has none: the target
    /// and the free page reporting switch, both from one read.
    pub fn record_balloon(&mut self, device: Option<crate::firecracker::BalloonDevice>) {
        self.balloon_mib = device.map(|device| device.target_mib);
        self.balloon_free_page_reporting = device.is_some_and(|device| device.free_page_reporting);
    }
}

/// Extra disk configuration saved in snapshot metadata.
/// Used to copy disk-dir images when restoring clones.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotExtraDisk {
    /// Filename of disk image within snapshot directory (e.g., "disk-dir-0.raw")
    pub filename: String,
    /// Mount path inside guest
    pub mount_path: String,
    /// Read-only flag
    pub read_only: bool,
    /// Firecracker drive ID (e.g., "disk0")
    pub drive_id: String,
}

/// Volume configuration saved in snapshot metadata.
/// Used to start VolumeServers when serving snapshot for clones.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotVolumeConfig {
    /// Path on host filesystem
    pub host_path: PathBuf,
    /// Mount path inside guest
    pub guest_path: String,
    /// Read-only flag
    pub read_only: bool,
    /// Vsock port number
    pub vsock_port: u32,
    /// Use portable inode numbering
    #[serde(default)]
    pub portable: bool,
}

/// Manages VM snapshots
pub struct SnapshotManager {
    snapshots_dir: PathBuf,
}

impl SnapshotManager {
    pub fn new(snapshots_dir: PathBuf) -> Self {
        Self { snapshots_dir }
    }

    /// The directory holding the snapshots.
    pub fn snapshots_dir(&self) -> &Path {
        &self.snapshots_dir
    }

    /// Save a snapshot
    pub async fn save_snapshot(&self, config: SnapshotConfig) -> Result<()> {
        validate_new_snapshot_name(&config.name)?;
        info!(
            snapshot = %config.name,
            vm_id = %config.vm_id,
            "saving snapshot"
        );

        // Create snapshot directory
        let snapshot_dir = self.snapshots_dir.join(&config.name);
        crate::paths::ensure_dir_async(&snapshot_dir)
            .await
            .context("creating snapshot directory")?;

        // Save metadata
        let metadata_path = snapshot_dir.join("config.json");
        let metadata_json = serde_json::to_string_pretty(&config)?;
        fs::write(&metadata_path, metadata_json)
            .await
            .context("writing snapshot metadata")?;

        info!(
            snapshot = %config.name,
            memory = %config.memory_path.display(),
            disk = %config.disk_path.display(),
            "snapshot saved successfully"
        );

        Ok(())
    }

    /// Load a snapshot configuration
    pub async fn load_snapshot(&self, name: &str) -> Result<SnapshotConfig> {
        self.load_snapshot_with_generation(name)
            .await
            .map(|(config, _)| config)
    }

    /// Load a snapshot configuration together with the identity of the exact
    /// generation whose config was read.
    pub async fn load_snapshot_with_generation(
        &self,
        name: &str,
    ) -> Result<(SnapshotConfig, SnapshotGeneration)> {
        validate_snapshot_name(name)?;
        let snapshot_dir = self.snapshots_dir.join(name);
        let metadata_path = snapshot_dir.join("config.json");

        if !metadata_path.exists() {
            anyhow::bail!("snapshot '{}' not found", name);
        }

        let metadata_json = std::fs::read(&metadata_path).context("reading snapshot metadata")?;

        let config = parse_snapshot_config(name, &metadata_json)?;
        let generation = SnapshotGeneration::from_config(&config, &metadata_json);

        Ok((config, generation))
    }

    /// Load a snapshot that is to be restored. It fails for one that holds a running fc-agent
    /// this fcvm cannot serve. The other loads accept such a snapshot, so that it can still be
    /// listed, exported and deleted.
    pub async fn load_snapshot_for_restore(
        &self,
        name: &str,
    ) -> Result<(SnapshotConfig, SnapshotGeneration)> {
        let (config, generation) = self.load_snapshot_with_generation(name).await?;
        crate::storage::consume::ensure_not_consumed(name, &self.snapshots_dir.join(name))?;
        crate::guest_protocols::check(name, &config)?;
        // Before a clone takes a disk that is still arriving, which writes the disk's taken
        // marker: an extra disk at that name would be truncated (#2725).
        check_extra_disk_names(&config, &format!("snapshot '{name}'"))?;
        Ok((config, generation))
    }

    /// List all snapshots
    pub async fn list_snapshots(&self) -> Result<Vec<String>> {
        let mut snapshots = Vec::new();

        if !self.snapshots_dir.exists() {
            return Ok(snapshots);
        }

        let mut entries = fs::read_dir(&self.snapshots_dir)
            .await
            .context("reading snapshots directory")?;

        while let Some(entry) = entries.next_entry().await? {
            if entry.file_type().await?.is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    snapshots.push(name.to_string());
                }
            }
        }

        Ok(snapshots)
    }

    /// Delete a snapshot
    pub async fn delete_snapshot(&self, name: &str) -> Result<()> {
        self.delete_snapshot_compacting(name, None).await
    }

    /// Delete a snapshot, and record in `compaction` what its survivors may keep of its
    /// memory file's extents (`storage::compact`), for a rewrite once the delete is done.
    pub async fn delete_snapshot_compacting(
        &self,
        name: &str,
        compaction: Option<&mut crate::storage::compact::Compaction>,
    ) -> Result<()> {
        validate_snapshot_name(name)?;
        let snapshot_dir = self.snapshots_dir.join(name);
        // Serialize deletion with creators and restores.  Removing the directory
        // without this lock allowed a tag to be recreated while a reader was
        // loading it, producing a disk/memory generation split.  Keep the lock
        // inode after deletion: unlinking it while held would let a new creator
        // lock a different inode and enter the critical section concurrently.
        let _generation_lock =
            crate::commands::common::acquire_snapshot_dir_lock(&snapshot_dir, true)
                .await
                .with_context(|| format!("locking snapshot '{}' for deletion", name))?;

        if snapshot_dir.exists() {
            if let Some(compaction) = compaction {
                compaction.before_removal(&self.snapshots_dir, name).await;
            }
            crate::storage::disk::remove_snapshot_dir(&snapshot_dir)
                .await
                .context("removing snapshot directory")?;

            info!(snapshot = name, "snapshot deleted");
        }

        Ok(())
    }

    /// Delete `name` only if it is still the generation `expected`: the one a
    /// failed restore used, or the one `snapshots prune` selected.
    ///
    /// The comparison happens while holding the generation lock exclusively.
    /// This closes the gap between the caller's read and the delete: if another
    /// creator installs a replacement in that gap, the replacement is retained
    /// rather than being mistaken for the generation the caller read.
    pub async fn delete_snapshot_if_generation(
        &self,
        name: &str,
        expected: &SnapshotGeneration,
    ) -> Result<bool> {
        self.delete_generation(name, expected, None).await
    }

    /// [`Self::delete_snapshot_if_generation`] for `snapshots prune`: a snapshot that another one
    /// is an overlay on is kept too. What its survivors may keep of its memory file's extents goes
    /// into `compaction`, as [`Self::delete_snapshot_compacting`] does.
    pub async fn prune_snapshot(
        &self,
        name: &str,
        expected: &SnapshotGeneration,
        compaction: &mut crate::storage::compact::Compaction,
    ) -> Result<bool> {
        self.delete_generation(name, expected, Some(compaction))
            .await
    }

    /// Whether a snapshot here is an overlay on the generation `base`.
    async fn has_overlay(&self, base: uuid::Uuid) -> Result<bool> {
        for name in self.list_snapshots().await? {
            // One that cannot be read runs with or without a base.
            let of = self.load_snapshot(&name).await.ok();
            if of.and_then(|it| it.overlay_of).map(|it| it.generation) == Some(base) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `pruning` is what a prune deletes with, and nobody else gives.
    async fn delete_generation(
        &self,
        name: &str,
        expected: &SnapshotGeneration,
        pruning: Option<&mut crate::storage::compact::Compaction>,
    ) -> Result<bool> {
        validate_snapshot_name(name)?;
        let snapshot_dir = self.snapshots_dir.join(name);
        let _generation_lock =
            crate::commands::common::acquire_snapshot_dir_lock(&snapshot_dir, true)
                .await
                .with_context(|| format!("locking snapshot '{}' for deletion", name))?;

        if !snapshot_dir.exists() {
            return Ok(false);
        }

        let (config, current) = self
            .load_snapshot_with_generation(name)
            .await
            .with_context(|| format!("revalidating snapshot '{}' before deletion", name))?;
        if &current != expected {
            info!(
                snapshot = name,
                "snapshot generation changed before deletion; retaining replacement"
            );
            return Ok(false);
        }

        if let Some(compaction) = pruning {
            // Whoever makes or imports an overlay holds this lock shared until it is there.
            if self.has_overlay(config.generation_id).await? {
                info!(
                    snapshot = name,
                    "a snapshot is an overlay on this one; retaining it"
                );
                return Ok(false);
            }
            compaction.before_removal(&self.snapshots_dir, name).await;
        }
        crate::storage::disk::remove_snapshot_dir(&snapshot_dir)
            .await
            .context("removing invalid snapshot generation")?;
        info!(snapshot = name, "snapshot generation deleted");
        Ok(true)
    }
}

/// Check that the snapshot directory `dir` holds every file a restore of the snapshot that
/// `config` describes opens from it, each as a non-empty regular file: the disk and every
/// extra disk, and for a full snapshot the memory image, the VM state and the inode table of
/// every volume. `what` names the snapshot in the messages.
///
/// A generation that lacks one of these restores wrong or not at all: a clone fails without
/// an extra disk, and without a volume's table it answers EBADF or EIO for every inode the
/// guest held at the snapshot (#1684). A disk-only snapshot has no memory image, no VM state
/// and no inode tables (a create writes none for it, and its clones boot from the disk and
/// load none). Both `podman prepare` and
/// `snapshot import` check a directory with this before they publish it.
pub(crate) async fn check_generation_files(
    dir: &Path,
    config: &SnapshotConfig,
    what: &str,
) -> Result<()> {
    let full = config.kind == SnapshotKind::Full;
    let mut artifacts = Vec::new();
    if full {
        let memory = dir.join(SNAPSHOT_MEMORY_FILE);
        artifacts.push((
            "memory",
            super::memory_runs::beside(&memory).unwrap_or(memory),
        ));
        artifacts.push(("VM state", dir.join(SNAPSHOT_VMSTATE_FILE)));
    }
    artifacts.push(("disk", snapshot_disk_dir(dir).join(SNAPSHOT_DISK_FILE)));
    for (label, path) in artifacts {
        ensure_non_empty_file(&path, &format!("{what} {label} artifact")).await?;
    }

    check_extra_disk_names(config, what)?;
    for disk in &config.metadata.extra_disks {
        ensure_non_empty_file(
            &snapshot_disk_dir(dir).join(&disk.filename),
            &format!("{what} extra disk {} artifact", disk.drive_id),
        )
        .await?;
    }

    // Every volume restores the guest's inodes from a table written into the generation.
    // A clone that finds no table answers EBADF or EIO for every inode the guest held.
    for volume in config.metadata.volumes.iter().filter(|_| full) {
        ensure_non_empty_file(
            &dir.join(crate::volume::inode_table_file_name(volume.vsock_port)),
            &format!("{what} volume {} inode table", volume.guest_path),
        )
        .await?;
    }
    Ok(())
}

/// Fail unless every extra disk of `config` is named by one path component, so that joined
/// to a snapshot's disk directory it cannot name a file outside it, and by a name that is not
/// a disk's taken marker ([`super::disk::is_taken_marker`]). `what` names the
/// snapshot in the messages.
pub(crate) fn check_extra_disk_names(config: &SnapshotConfig, what: &str) -> Result<()> {
    for disk in &config.metadata.extra_disks {
        // A clone that takes a disk while it is still arriving locks and rewrites its marker.
        anyhow::ensure!(
            !super::disk::is_taken_marker(Path::new(&disk.filename)),
            "{what} extra disk {} is named {}, a name of the marker a clone writes when it \
             takes one of the snapshot's disks while that disk is still arriving",
            disk.drive_id,
            disk.filename
        );
        let mut components = Path::new(&disk.filename).components();
        let contained = matches!(components.next(), Some(std::path::Component::Normal(_)))
            && components.next().is_none();
        anyhow::ensure!(
            contained,
            "{what} extra disk {} names a path outside its generation: {}",
            disk.drive_id,
            disk.filename
        );
    }
    Ok(())
}

/// Fail unless `path` is a regular file with something in it. `what` names it.
async fn ensure_non_empty_file(path: &Path, what: &str) -> Result<()> {
    let metadata = fs::metadata(path)
        .await
        .with_context(|| format!("reading {what} {}", path.display()))?;
    anyhow::ensure!(
        metadata.is_file() && metadata.len() > 0,
        "{what} is not a non-empty regular file: {}",
        path.display()
    );
    Ok(())
}

/// Parse the `config.json` of snapshot `name`, refusing one this fcvm cannot restore: a
/// missing required field, another container start or network boundary version, or a vsock
/// path of the wrong shape. Every load goes through it, and so does `snapshot import`, on
/// the config an archive carries, before it writes anything.
pub(crate) fn parse_snapshot_config(name: &str, metadata_json: &[u8]) -> Result<SnapshotConfig> {
    let value: serde_json::Value =
        serde_json::from_slice(metadata_json).context("parsing snapshot metadata JSON")?;
    let object = value.as_object().ok_or_else(|| {
        anyhow::anyhow!(
            "snapshot '{name}' has unsupported metadata schema: config.json must contain an object; delete and recreate the snapshot"
        )
    })?;
    let missing_or_null: Vec<&str> = [
        "generation_id",
        "network_boundary_version",
        "source_vsock_socket_path",
        "snapshot_type",
        "kind",
    ]
    .into_iter()
    .filter(|field| object.get(*field).is_none_or(serde_json::Value::is_null))
    .collect();
    if !missing_or_null.is_empty() {
        anyhow::bail!(
            "snapshot '{name}' has unsupported metadata schema (required fields missing or null: {}); delete and recreate the snapshot",
            missing_or_null.join(", ")
        );
    }
    let limited = value
        .pointer("/metadata/host_loopback_ports")
        .is_some_and(|limit| !limit.is_null());
    match object
        .get("container_start_version")
        .filter(|version| !version.is_null())
    {
        Some(version)
            if version.as_u64() == Some(u64::from(SNAPSHOT_LIMITED_CONTAINER_START_VERSION)) =>
        {
            anyhow::ensure!(
                limited,
                "snapshot '{name}' is of a VM limited by --host-loopback-ports and does not \
                 say to which ports; delete and recreate the snapshot"
            );
        }
        Some(version) if version.as_u64() == Some(u64::from(SNAPSHOT_CONTAINER_START_VERSION)) => {}
        Some(version) => anyhow::bail!(
            "snapshot '{name}' uses container start notification version {version} \
             (expected {SNAPSHOT_CONTAINER_START_VERSION}); delete and recreate the snapshot"
        ),
        None => anyhow::bail!(
            "snapshot '{name}' was created before fc-agent reported its container's start \
             (container_start_version missing), so a VM restored from it would never be \
             reported healthy; delete and recreate the snapshot with this fcvm"
        ),
    }
    let config: SnapshotConfig = serde_json::from_value(value).with_context(|| {
        format!(
            "snapshot '{name}' metadata is incompatible with this fcvm build; delete and recreate the snapshot"
        )
    })?;
    let source_parent = config.source_vsock_socket_path.parent();
    if !config.source_vsock_socket_path.is_absolute()
        || config.source_vsock_socket_path.file_name() != Some(std::ffi::OsStr::new("vsock.sock"))
        || source_parent.is_none()
        || source_parent == Some(Path::new("/"))
    {
        anyhow::bail!(
            "snapshot '{name}' has invalid source_vsock_socket_path {}; expected an absolute path named vsock.sock under a dedicated directory; delete and recreate the snapshot",
            config.source_vsock_socket_path.display()
        );
    }
    if config.kind == SnapshotKind::Full
        && config.network_boundary_version != SNAPSHOT_NETWORK_BOUNDARY_VERSION
    {
        anyhow::bail!(
            "snapshot '{name}' uses unsupported network generation boundary version {} \
             (expected {}); delete and recreate the snapshot",
            config.network_boundary_version,
            SNAPSHOT_NETWORK_BOUNDARY_VERSION
        );
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    /// A snapshot recorded under one host kernel and restored under another is refused
    /// before anything starts, naming both; a phone snapshot taken on 7.3.3 and restored on
    /// 6.18.60 otherwise lost its emulator (the GPU hook's retake exited 137).
    #[test]
    fn a_nested_kvm_snapshot_refuses_another_host_kernel() {
        let json = r#"{"image":"i","vcpu":2,"memory_mib":1024,"network_config":{"tap_device":"t","guest_mac":"m"},"host_kernel":"example-kernel-a"}"#;
        let recorded: super::SnapshotMetadata = serde_json::from_str(json).unwrap();
        let error = recorded
            .check_host_kernel("phone-warm", "example-kernel-b")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("example-kernel-a") && error.contains("example-kernel-b"),
            "{error}"
        );
        assert!(error.contains("phone-warm"), "{error}");
        recorded
            .check_host_kernel("phone-warm", "example-kernel-a")
            .unwrap();
        let mut unrecorded = recorded.clone();
        unrecorded.host_kernel = None;
        unrecorded
            .check_host_kernel("phone-warm", "example-kernel-b")
            .unwrap();
        // A snapshot without the field (every one taken before this, and every profile
        // without KVM in its guest) neither carries nor checks it.
        assert!(!serde_json::to_string(&unrecorded)
            .unwrap()
            .contains("host_kernel"));
    }

    /// A guest's kernel chose its mitigations for the AMD family it booted on, so a restore
    /// on another family is refused and names both (#3263).
    #[test]
    fn an_amd_snapshot_refuses_another_cpu_family() {
        let amd = |family| super::HostCpu {
            vendor: "AuthenticAMD".to_string(),
            family,
        };
        let json = r#"{"image":"i","vcpu":2,"memory_mib":1024,"network_config":{"tap_device":"t","guest_mac":"m"},"host_cpu":{"vendor":"AuthenticAMD","family":26}}"#;
        let recorded: super::SnapshotMetadata = serde_json::from_str(json).unwrap();
        let error = recorded
            .check_host_cpu("warm", Some(&amd(0x19)))
            .expect_err("a restore on another AMD family was accepted")
            .to_string();
        for part in ["warm", "0x1a", "0x19", "mitigations", "Take the snapshot"] {
            assert!(error.contains(part), "{part} is not in: {error}");
        }
        recorded.check_host_cpu("warm", Some(&amd(0x1a))).unwrap();
        // A host that is not AMD is left to what it did before.
        recorded.check_host_cpu("warm", None).unwrap();
        // Export and import rewrite the config from these types.
        let written = serde_json::to_string(&recorded).unwrap();
        let read: super::SnapshotMetadata = serde_json::from_str(&written).unwrap();
        assert_eq!(read.host_cpu, Some(amd(0x1a)));
        // A snapshot from before the field, and every one of a host that is not AMD.
        let mut unrecorded = recorded.clone();
        unrecorded.host_cpu = None;
        unrecorded.check_host_cpu("warm", Some(&amd(0x19))).unwrap();
        assert!(!serde_json::to_string(&unrecorded)
            .unwrap()
            .contains("host_cpu"));
    }

    /// A name that would be another snapshot's auxiliary file is refused; dotted names that are
    /// not are kept (#1810 review: `base.stage-lock` made every create from `base` fail).
    #[test]
    fn a_name_ending_in_a_sibling_suffix_is_refused() {
        for name in ["base.stage-lock", "base.lock", "base.creating", "base.old"] {
            assert!(
                super::validate_new_snapshot_name(name).is_err(),
                "{name} was accepted"
            );
            // One made before the refusal can still be loaded and deleted.
            assert!(
                super::validate_snapshot_name(name).is_ok(),
                "{name} was refused"
            );
        }
        for name in ["app.v1", "base.locked", "old", "lock"] {
            assert!(
                super::validate_new_snapshot_name(name).is_ok(),
                "{name} was refused"
            );
        }
        let lock_of = |name: &str| {
            crate::commands::common::snapshot_sibling(std::path::Path::new(name), "stage-lock")
        };
        assert_eq!(lock_of("base"), std::path::PathBuf::from("base.stage-lock"));
    }

    use super::*;

    #[test]
    fn snapshot_names_are_single_safe_path_components() {
        for name in ["snapshot-1", "cache_ab.cd", "A"] {
            validate_snapshot_name(name).unwrap();
        }
        for name in ["", ".", "..", "../outside", "a/b", "a\\b", "bad name"] {
            assert!(
                validate_snapshot_name(name).is_err(),
                "unsafe snapshot name was accepted: {name:?}"
            );
        }
    }

    #[tokio::test]
    async fn traversal_delete_cannot_escape_the_snapshot_root() {
        let temp_dir = tempfile::tempdir().unwrap();
        let snapshots = temp_dir.path().join("snapshots");
        let outside = temp_dir.path().join("outside");
        tokio::fs::create_dir_all(&outside).await.unwrap();
        tokio::fs::write(outside.join("marker"), b"keep")
            .await
            .unwrap();
        let manager = SnapshotManager::new(snapshots);
        assert!(manager.delete_snapshot("../outside").await.is_err());
        assert!(outside.join("marker").exists());
        assert!(manager.load_snapshot("../outside").await.is_err());
    }

    #[tokio::test]
    async fn old_snapshot_schema_is_rejected_with_recreation_instructions() {
        let temp_dir = tempfile::tempdir().unwrap();
        let snapshots = temp_dir.path().join("snapshots");
        let manager = SnapshotManager::new(snapshots.clone());
        for (name, config, rejected_fields) in [
            (
                "missing-all",
                serde_json::json!({"name": "missing-all", "vm_id": "vm-old"}),
                "generation_id, network_boundary_version, source_vsock_socket_path, snapshot_type, kind",
            ),
            (
                "missing-generation",
                serde_json::json!({
                    "name": "missing-generation", "vm_id": "vm-old",
                    "network_boundary_version": SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                    "source_vsock_socket_path": "/source/vsock.sock",
                    "snapshot_type": "User", "kind": "Full"
                }),
                "generation_id",
            ),
            (
                "missing-type",
                serde_json::json!({
                    "name": "missing-type", "vm_id": "vm-old",
                    "generation_id": uuid::Uuid::nil(),
                    "network_boundary_version": SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                    "source_vsock_socket_path": "/source/vsock.sock",
                    "kind": "Full"
                }),
                "snapshot_type",
            ),
            (
                "missing-kind",
                serde_json::json!({
                    "name": "missing-kind", "vm_id": "vm-old",
                    "generation_id": uuid::Uuid::nil(),
                    "network_boundary_version": SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                    "source_vsock_socket_path": "/source/vsock.sock",
                    "snapshot_type": "User"
                }),
                "kind",
            ),
            (
                "null-generation",
                serde_json::json!({
                    "name": "null-generation", "vm_id": "vm-old",
                    "generation_id": null,
                    "network_boundary_version": SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                    "source_vsock_socket_path": "/source/vsock.sock",
                    "snapshot_type": "User", "kind": "Full"
                }),
                "generation_id",
            ),
            (
                "missing-network-boundary",
                serde_json::json!({
                    "name": "missing-network-boundary", "vm_id": "vm-old",
                    "generation_id": uuid::Uuid::nil(),
                    "source_vsock_socket_path": "/source/vsock.sock",
                    "snapshot_type": "User", "kind": "Full"
                }),
                "network_boundary_version",
            ),
            (
                "missing-source-vsock",
                serde_json::json!({
                    "name": "missing-source-vsock", "vm_id": "vm-old",
                    "generation_id": uuid::Uuid::nil(),
                    "network_boundary_version": SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                    "snapshot_type": "User", "kind": "Full"
                }),
                "source_vsock_socket_path",
            ),
        ] {
            let snapshot_dir = snapshots.join(name);
            tokio::fs::create_dir_all(&snapshot_dir).await.unwrap();
            tokio::fs::write(
                snapshot_dir.join("config.json"),
                serde_json::to_vec(&config).unwrap(),
            )
            .await
            .unwrap();

            let error = manager
                .load_snapshot(name)
                .await
                .expect_err("old schemas must fail closed instead of inventing defaults");
            let message = format!("{error:#}");
            assert!(message.contains("unsupported metadata schema"), "{message}");
            assert!(message.contains(rejected_fields), "{message}");
            assert!(message.contains("delete and recreate"), "{message}");
        }
    }

    /// A snapshot made before the container start notification (#1161) is refused when
    /// it is loaded, naming the snapshot and saying to recreate it: a VM restored from it
    /// would never report its container's start, so its health would stay Unknown.
    #[tokio::test]
    async fn a_snapshot_from_before_the_container_start_notification_is_refused() {
        let temp_dir = tempfile::tempdir().unwrap();
        let snapshots = temp_dir.path().join("snapshots");
        let manager = SnapshotManager::new(snapshots.clone());
        let config = |name: &str, version: Option<serde_json::Value>| {
            let mut config = serde_json::json!({
                "name": name,
                "vm_id": "vm-1",
                "generation_id": uuid::Uuid::new_v4(),
                "network_boundary_version": SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                "source_vsock_socket_path": "/source/vsock.sock",
                "memory_path": "/memory.bin",
                "vmstate_path": "/vmstate.bin",
                "disk_path": "/disk.raw",
                "created_at": "2026-10-01T00:00:00Z",
                "snapshot_type": "User",
                "kind": "Full",
                "metadata": {
                    "image": "alpine",
                    "vcpu": 1,
                    "memory_mib": 256,
                    "network_config": {"tap_device": "tap", "guest_mac": "02:00:00:00:00:01"}
                }
            });
            if let Some(version) = version {
                config["container_start_version"] = version;
            }
            config
        };
        for (name, version, expected) in [
            ("before-1161", None, "container_start_version missing"),
            (
                "null-version",
                Some(serde_json::Value::Null),
                "container_start_version missing",
            ),
            ("future-version", Some(serde_json::json!(3)), "version 3"),
        ] {
            let snapshot_dir = snapshots.join(name);
            tokio::fs::create_dir_all(&snapshot_dir).await.unwrap();
            tokio::fs::write(
                snapshot_dir.join("config.json"),
                serde_json::to_vec(&config(name, version)).unwrap(),
            )
            .await
            .unwrap();
            let error = manager
                .load_snapshot(name)
                .await
                .expect_err("a snapshot without the container start notification was loaded");
            let message = format!("{error:#}");
            assert!(message.contains(&format!("snapshot '{name}'")), "{message}");
            assert!(message.contains(expected), "{message}");
            assert!(message.contains("delete and recreate"), "{message}");
        }

        let snapshot_dir = snapshots.join("current");
        tokio::fs::create_dir_all(&snapshot_dir).await.unwrap();
        tokio::fs::write(
            snapshot_dir.join("config.json"),
            serde_json::to_vec(&config(
                "current",
                Some(serde_json::json!(SNAPSHOT_CONTAINER_START_VERSION)),
            ))
            .unwrap(),
        )
        .await
        .unwrap();
        manager.load_snapshot("current").await.unwrap();
    }

    #[test]
    fn test_snapshot_config_json_roundtrip() {
        let config = SnapshotConfig {
            name: "test-snapshot".to_string(),
            vm_id: "abc123".to_string(),
            generation_id: uuid::Uuid::new_v4(),
            network_boundary_version: SNAPSHOT_NETWORK_BOUNDARY_VERSION,
            container_start_version: SNAPSHOT_CONTAINER_START_VERSION,
            guest_protocols: None,
            original_vsock_vm_id: None,
            source_vsock_socket_path: PathBuf::from("/source/vsock.sock"),
            parent_snapshot: None,
            overlay_of: None,
            content_key: None,
            memory_path: PathBuf::from("/path/to/memory.bin"),
            vmstate_path: PathBuf::from("/path/to/vmstate.bin"),
            disk_path: PathBuf::from("/path/to/disk.raw"),
            disk_extents: None,
            free_ranges: None,
            created_at: jiff::Timestamp::now(),
            snapshot_type: SnapshotType::User,
            kind: SnapshotKind::Full,
            metadata: SnapshotMetadata {
                image: "nginx:alpine".to_string(),
                vcpu: 2,
                memory_mib: 512,
                network_config: NetworkConfig {
                    tap_device: "tap-abc123".to_string(),
                    tap_fd: None,
                    guest_mac: "AA:BB:CC:DD:EE:FF".to_string(),
                    guest_ip: Some("172.30.0.2".to_string()),
                    host_ip: Some("172.30.0.1".to_string()),
                    guest_gateway_ip: None,
                    host_veth: Some("veth0-abc123".to_string()),
                    loopback_ip: None,
                    dns_server: None,
                    guest_ipv6: None,
                    host_ipv6: None,
                    guest_ipv6_local_only: false,
                    dns_search: None,
                    http_proxy: None,
                    https_proxy: None,
                    namespace_name: None,
                    guest_mtu: None,
                    gateway_through_egress_proxy: None,
                    guest_tcp_direct: Default::default(),
                    proxy: None,
                },
                volumes: vec![],
                health_check_url: None,
                health_check_timeout: 5,
                restore_hook: None,
                guest_thp: None,
                guest_thp_restore: false,
                clock_hold_restore: false,
                dns_override: None,
                hugepages: false,
                host_thp: false,
                extra_disks: vec![],
                pmem_devices: vec![],
                nfs_shares: vec![],
                username: None,
                user: None,
                port_mappings: vec![],
                published_guest_ports: None,
                forward_localhost: vec![],
                host_loopback_ports: None,
                network_mode: Default::default(),
                ipv6_prefix: None,
                tty: false,
                interactive: false,
                kernel_profile: None,
                image_mode: None,
                image_disk_path: None,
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
            },
        };

        // Serialize to JSON
        let json = serde_json::to_string_pretty(&config).unwrap();

        // Deserialize back
        let parsed: SnapshotConfig = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.name, "test-snapshot");
        assert_eq!(parsed.vm_id, "abc123");
        assert_eq!(parsed.snapshot_type, SnapshotType::User);
        assert_eq!(parsed.metadata.image, "nginx:alpine");
        assert_eq!(parsed.metadata.vcpu, 2);
        assert_eq!(parsed.metadata.memory_mib, 512);
        assert_eq!(
            parsed.metadata.network_config.guest_ip,
            Some("172.30.0.2".to_string())
        );

        let mut incompatible = config;
        incompatible.network_boundary_version = SNAPSHOT_NETWORK_BOUNDARY_VERSION + 1;
        let bytes = serde_json::to_vec(&incompatible).unwrap();
        let error = parse_snapshot_config("test-snapshot", &bytes)
            .expect_err("an unknown network boundary must be rejected before restore");
        let message = format!("{error:#}");
        assert!(
            message.contains("unsupported network generation boundary"),
            "{message}"
        );
        assert!(message.contains("delete and recreate"), "{message}");
    }

    #[test]
    fn test_snapshot_config_json_parsing() {
        // Test parsing a JSON config like what would be saved on disk
        let json = r#"{
            "name": "nginx-snap",
            "vm_id": "def456",
            "generation_id": "fc9642dc-babd-4876-8c7f-48bccd9554e8",
            "network_boundary_version": 1,
            "container_start_version": 1,
            "source_vsock_socket_path": "/source/vsock.sock",
            "memory_path": "/mnt/fcvm-btrfs/snapshots/nginx-snap/memory.bin",
            "vmstate_path": "/mnt/fcvm-btrfs/snapshots/nginx-snap/vmstate.bin",
            "disk_path": "/mnt/fcvm-btrfs/snapshots/nginx-snap/disk.raw",
            "created_at": "2024-01-15T10:30:00Z",
            "snapshot_type": "User",
            "kind": "Full",
            "metadata": {
                "image": "nginx:alpine",
                "vcpu": 4,
                "memory_mib": 1024,
                "network_config": {
                    "tap_device": "tap-def456",
                    "guest_mac": "11:22:33:44:55:66",
                    "guest_ip": "172.30.100.2",
                    "host_ip": "172.30.100.1",
                    "host_veth": "veth0-def456"
                }
            }
        }"#;

        let config: SnapshotConfig = serde_json::from_str(json).unwrap();

        assert_eq!(config.name, "nginx-snap");
        assert_eq!(config.metadata.vcpu, 4);
        assert_eq!(config.metadata.memory_mib, 1024);
        assert_eq!(
            config.metadata.network_config.guest_mac,
            "11:22:33:44:55:66"
        );
        // Written before content_key existed, so it answers for its own name.
        assert_eq!(config.content_key, None);
        assert_eq!(config.content_key(), "nginx-snap");
    }

    /// A generation installed under a caller-chosen name records the cache key whose
    /// content it holds, and that survives the on-disk round trip.
    #[test]
    fn a_recorded_content_key_survives_the_json_round_trip() {
        let json = r#"{
            "name": "cb-req-golden",
            "vm_id": "def456",
            "generation_id": "fc9642dc-babd-4876-8c7f-48bccd9554e8",
            "network_boundary_version": 1,
            "container_start_version": 1,
            "source_vsock_socket_path": "/run/test-vsock/vsock.sock",
            "content_key": "0123456789ab-startup",
            "memory_path": "/mnt/fcvm-btrfs/snapshots/cb-req-golden/memory.bin",
            "vmstate_path": "/mnt/fcvm-btrfs/snapshots/cb-req-golden/vmstate.bin",
            "disk_path": "/mnt/fcvm-btrfs/snapshots/cb-req-golden/disk.raw",
            "created_at": "2024-01-15T10:30:00Z",
            "snapshot_type": "User",
            "kind": "Full",
            "metadata": {
                "image": "localhost/chromium-bench",
                "vcpu": 4,
                "memory_mib": 1024,
                "network_config": {
                    "tap_device": "tap-def456",
                    "guest_mac": "11:22:33:44:55:66",
                    "guest_ip": null,
                    "host_ip": null
                }
            }
        }"#;

        let config: SnapshotConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.content_key(), "0123456789ab-startup");
        assert_eq!(config.name, "cb-req-golden");

        let reparsed: SnapshotConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(reparsed.content_key(), "0123456789ab-startup");
    }

    #[test]
    fn test_snapshot_metadata_json_parsing() {
        let json = r#"{
            "image": "redis:alpine",
            "vcpu": 1,
            "memory_mib": 256,
            "network_config": {
                "tap_device": "tap-test",
                "guest_mac": "AA:BB:CC:DD:EE:FF",
                "guest_ip": null,
                "host_ip": null,
                "host_veth": null
            }
        }"#;

        let metadata: SnapshotMetadata = serde_json::from_str(json).unwrap();

        assert_eq!(metadata.image, "redis:alpine");
        assert_eq!(metadata.vcpu, 1);
        assert_eq!(metadata.memory_mib, 256);
        assert!(metadata.network_config.guest_ip.is_none());
    }

    #[tokio::test]
    async fn test_snapshot_manager_save_and_load() {
        // Create temp directory for test
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(temp_dir.path().to_path_buf());

        let config = SnapshotConfig {
            name: "test-snap".to_string(),
            vm_id: "test123".to_string(),
            generation_id: uuid::Uuid::new_v4(),
            network_boundary_version: SNAPSHOT_NETWORK_BOUNDARY_VERSION,
            container_start_version: SNAPSHOT_CONTAINER_START_VERSION,
            guest_protocols: None,
            original_vsock_vm_id: None,
            source_vsock_socket_path: PathBuf::from("/source/vsock.sock"),
            parent_snapshot: None,
            overlay_of: None,
            content_key: None,
            memory_path: PathBuf::from("/memory.bin"),
            vmstate_path: PathBuf::from("/vmstate.bin"),
            disk_path: PathBuf::from("/disk.raw"),
            disk_extents: None,
            free_ranges: None,
            created_at: jiff::Timestamp::now(),
            snapshot_type: SnapshotType::User,
            kind: SnapshotKind::Full,
            metadata: SnapshotMetadata {
                image: "alpine:latest".to_string(),
                vcpu: 2,
                memory_mib: 512,
                network_config: NetworkConfig {
                    tap_device: "tap-test".to_string(),
                    tap_fd: None,
                    guest_mac: "AA:BB:CC:DD:EE:FF".to_string(),
                    guest_ip: Some("172.30.0.2".to_string()),
                    host_ip: Some("172.30.0.1".to_string()),
                    guest_gateway_ip: None,
                    host_veth: None,
                    loopback_ip: None,
                    dns_server: None,
                    guest_ipv6: None,
                    host_ipv6: None,
                    guest_ipv6_local_only: false,
                    dns_search: None,
                    http_proxy: None,
                    https_proxy: None,
                    namespace_name: None,
                    guest_mtu: None,
                    gateway_through_egress_proxy: None,
                    guest_tcp_direct: Default::default(),
                    proxy: None,
                },
                volumes: vec![],
                health_check_url: None,
                health_check_timeout: 5,
                restore_hook: None,
                guest_thp: None,
                guest_thp_restore: false,
                clock_hold_restore: false,
                dns_override: None,
                hugepages: false,
                host_thp: false,
                extra_disks: vec![],
                pmem_devices: vec![],
                nfs_shares: vec![],
                username: None,
                user: None,
                port_mappings: vec![],
                published_guest_ports: None,
                forward_localhost: vec![],
                host_loopback_ports: None,
                network_mode: Default::default(),
                ipv6_prefix: None,
                tty: false,
                interactive: false,
                kernel_profile: None,
                image_mode: None,
                image_disk_path: None,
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
            },
        };

        // Save snapshot
        manager.save_snapshot(config.clone()).await.unwrap();

        // Verify file was created
        let config_file = temp_dir.path().join("test-snap").join("config.json");
        assert!(config_file.exists());

        // Load and verify
        let loaded = manager.load_snapshot("test-snap").await.unwrap();
        assert_eq!(loaded.name, "test-snap");
        assert_eq!(loaded.vm_id, "test123");
        assert_eq!(loaded.snapshot_type, SnapshotType::User);
        assert_eq!(loaded.metadata.image, "alpine:latest");
    }

    #[tokio::test]
    async fn test_snapshot_manager_list() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(temp_dir.path().to_path_buf());

        // Initially empty
        let list = manager.list_snapshots().await.unwrap();
        assert!(list.is_empty());

        // Create two snapshots
        for name in ["snap1", "snap2"] {
            let config = SnapshotConfig {
                name: name.to_string(),
                vm_id: format!("vm-{}", name),
                generation_id: uuid::Uuid::new_v4(),
                network_boundary_version: SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                container_start_version: SNAPSHOT_CONTAINER_START_VERSION,
                guest_protocols: None,
                original_vsock_vm_id: None,
                source_vsock_socket_path: PathBuf::from("/source/vsock.sock"),
                parent_snapshot: None,
                overlay_of: None,
                content_key: None,
                memory_path: PathBuf::from("/memory.bin"),
                vmstate_path: PathBuf::from("/vmstate.bin"),
                disk_path: PathBuf::from("/disk.raw"),
                disk_extents: None,
                free_ranges: None,
                created_at: jiff::Timestamp::now(),
                snapshot_type: SnapshotType::System,
                kind: SnapshotKind::Full,
                metadata: SnapshotMetadata {
                    image: "alpine".to_string(),
                    vcpu: 1,
                    memory_mib: 256,
                    network_config: NetworkConfig {
                        tap_device: "tap".to_string(),
                        tap_fd: None,
                        guest_mac: "00:00:00:00:00:00".to_string(),
                        guest_ip: None,
                        host_ip: None,
                        guest_gateway_ip: None,
                        host_veth: None,
                        loopback_ip: None,
                        dns_server: None,
                        guest_ipv6: None,
                        host_ipv6: None,
                        guest_ipv6_local_only: false,
                        dns_search: None,
                        http_proxy: None,
                        https_proxy: None,
                        namespace_name: None,
                        guest_mtu: None,
                        gateway_through_egress_proxy: None,
                        guest_tcp_direct: Default::default(),
                        proxy: None,
                    },
                    volumes: vec![],
                    health_check_url: None,
                    health_check_timeout: 5,
                    restore_hook: None,
                    guest_thp: None,
                    guest_thp_restore: false,
                    clock_hold_restore: false,
                    dns_override: None,
                    hugepages: false,
                    host_thp: false,
                    extra_disks: vec![],
                    pmem_devices: vec![],
                    nfs_shares: vec![],
                    username: None,
                    user: None,
                    port_mappings: vec![],
                    published_guest_ports: None,
                    forward_localhost: vec![],
                    host_loopback_ports: None,
                    network_mode: Default::default(),
                    ipv6_prefix: None,
                    tty: false,
                    interactive: false,
                    kernel_profile: None,
                    image_mode: None,
                    image_disk_path: None,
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
                },
            };
            manager.save_snapshot(config).await.unwrap();
        }

        let list = manager.list_snapshots().await.unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.contains(&"snap1".to_string()));
        assert!(list.contains(&"snap2".to_string()));
    }

    #[tokio::test]
    async fn test_snapshot_manager_delete() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(temp_dir.path().to_path_buf());

        let config = SnapshotConfig {
            name: "to-delete".to_string(),
            vm_id: "vm123".to_string(),
            generation_id: uuid::Uuid::new_v4(),
            network_boundary_version: SNAPSHOT_NETWORK_BOUNDARY_VERSION,
            container_start_version: SNAPSHOT_CONTAINER_START_VERSION,
            guest_protocols: None,
            original_vsock_vm_id: None,
            source_vsock_socket_path: PathBuf::from("/source/vsock.sock"),
            parent_snapshot: None,
            overlay_of: None,
            content_key: None,
            memory_path: PathBuf::from("/memory.bin"),
            vmstate_path: PathBuf::from("/vmstate.bin"),
            disk_path: PathBuf::from("/disk.raw"),
            disk_extents: None,
            free_ranges: None,
            created_at: jiff::Timestamp::now(),
            snapshot_type: SnapshotType::System,
            kind: SnapshotKind::Full,
            metadata: SnapshotMetadata {
                image: "alpine".to_string(),
                vcpu: 1,
                memory_mib: 256,
                network_config: NetworkConfig {
                    tap_device: "tap".to_string(),
                    tap_fd: None,
                    guest_mac: "00:00:00:00:00:00".to_string(),
                    guest_ip: None,
                    host_ip: None,
                    guest_gateway_ip: None,
                    host_veth: None,
                    loopback_ip: None,
                    dns_server: None,
                    guest_ipv6: None,
                    host_ipv6: None,
                    guest_ipv6_local_only: false,
                    dns_search: None,
                    http_proxy: None,
                    https_proxy: None,
                    namespace_name: None,
                    guest_mtu: None,
                    gateway_through_egress_proxy: None,
                    guest_tcp_direct: Default::default(),
                    proxy: None,
                },
                volumes: vec![],
                health_check_url: None,
                health_check_timeout: 5,
                restore_hook: None,
                guest_thp: None,
                guest_thp_restore: false,
                clock_hold_restore: false,
                dns_override: None,
                hugepages: false,
                host_thp: false,
                extra_disks: vec![],
                pmem_devices: vec![],
                nfs_shares: vec![],
                username: None,
                user: None,
                port_mappings: vec![],
                published_guest_ports: None,
                forward_localhost: vec![],
                host_loopback_ports: None,
                network_mode: Default::default(),
                ipv6_prefix: None,
                tty: false,
                interactive: false,
                kernel_profile: None,
                image_mode: None,
                image_disk_path: None,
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
            },
        };
        manager.save_snapshot(config).await.unwrap();

        // Verify exists
        assert!(manager.load_snapshot("to-delete").await.is_ok());

        // Delete
        manager.delete_snapshot("to-delete").await.unwrap();

        // Verify gone
        assert!(manager.load_snapshot("to-delete").await.is_err());
    }

    #[tokio::test]
    async fn snapshot_delete_waits_for_generation_readers_and_keeps_lock_inode() {
        let temp_dir = tempfile::tempdir().unwrap();
        let snapshot_dir = temp_dir.path().join("leased");
        tokio::fs::create_dir_all(&snapshot_dir).await.unwrap();
        tokio::fs::write(snapshot_dir.join("config.json"), b"generation")
            .await
            .unwrap();
        let shared = crate::commands::common::acquire_snapshot_dir_lock(&snapshot_dir, false)
            .await
            .unwrap();

        let manager = SnapshotManager::new(temp_dir.path().to_path_buf());
        let mut deletion = tokio::spawn(async move { manager.delete_snapshot("leased").await });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut deletion)
                .await
                .is_err(),
            "exclusive delete entered while a shared generation lease was live"
        );

        drop(shared);
        tokio::time::timeout(std::time::Duration::from_secs(2), deletion)
            .await
            .expect("delete did not acquire the released generation lock")
            .expect("delete task panicked")
            .expect("delete failed");
        assert!(!snapshot_dir.exists());
        assert!(
            temp_dir.path().join("leased.lock").exists(),
            "deleting the held lock pathname would let a new generation bypass old readers"
        );
    }

    #[tokio::test]
    async fn conditional_invalidation_preserves_a_replacement_generation() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(temp_dir.path().to_path_buf());
        let config = |vm_id: &str, generation_id: uuid::Uuid| -> SnapshotConfig {
            serde_json::from_value(serde_json::json!({
                "name": "cached",
                "vm_id": vm_id,
                "generation_id": generation_id,
                "network_boundary_version": SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                "container_start_version": SNAPSHOT_CONTAINER_START_VERSION,
                "source_vsock_socket_path": "/source/vsock.sock",
                "memory_path": "/memory.bin",
                "vmstate_path": "/vmstate.bin",
                "disk_path": "/disk.raw",
                "created_at": "2026-08-09T00:00:00Z",
                "snapshot_type": "System",
                "kind": "Full",
                "metadata": {
                    "image": "alpine",
                    "vcpu": 1,
                    "memory_mib": 256,
                    "network_config": {
                        "tap_device": "tap",
                        "guest_mac": "00:00:00:00:00:00"
                    }
                }
            }))
            .unwrap()
        };

        let failed_id = uuid::Uuid::new_v4();
        manager
            .save_snapshot(config("failed-vm", failed_id))
            .await
            .unwrap();
        let (_, failed_generation) = manager
            .load_snapshot_with_generation("cached")
            .await
            .unwrap();

        // Model the exact invalidation gap: the failed restore has released its
        // shared lease, and a creator installs G2 before invalidation obtains the
        // exclusive lease.  The expected G1 identity must protect G2.
        let replacement_id = uuid::Uuid::new_v4();
        manager
            .save_snapshot(config("replacement-vm", replacement_id))
            .await
            .unwrap();
        assert!(
            !manager
                .delete_snapshot_if_generation("cached", &failed_generation)
                .await
                .unwrap(),
            "conditional invalidation deleted a replacement generation"
        );

        let (replacement, replacement_generation) = manager
            .load_snapshot_with_generation("cached")
            .await
            .unwrap();
        assert_eq!(replacement.vm_id, "replacement-vm");
        assert_eq!(replacement.generation_id, replacement_id);

        assert!(
            manager
                .delete_snapshot_if_generation("cached", &replacement_generation)
                .await
                .unwrap(),
            "the current generation did not invalidate"
        );
        assert!(manager.load_snapshot("cached").await.is_err());
    }

    #[tokio::test]
    async fn test_snapshot_manager_load_nonexistent() {
        let temp_dir = tempfile::tempdir().unwrap();
        let manager = SnapshotManager::new(temp_dir.path().to_path_buf());

        let result = manager.load_snapshot("does-not-exist").await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not found"));
    }

    #[test]
    fn test_snapshot_type_display() {
        assert_eq!(format!("{}", SnapshotType::User), "user");
        assert_eq!(format!("{}", SnapshotType::System), "system");
    }

    #[test]
    fn test_snapshot_type_json_roundtrip() {
        // Test User type serializes and deserializes correctly
        let user_config = SnapshotConfig {
            name: "user-snapshot".to_string(),
            vm_id: "user123".to_string(),
            generation_id: uuid::Uuid::new_v4(),
            network_boundary_version: SNAPSHOT_NETWORK_BOUNDARY_VERSION,
            container_start_version: SNAPSHOT_CONTAINER_START_VERSION,
            guest_protocols: None,
            original_vsock_vm_id: None,
            source_vsock_socket_path: PathBuf::from("/source/vsock.sock"),
            parent_snapshot: None,
            overlay_of: None,
            content_key: None,
            memory_path: PathBuf::from("/memory.bin"),
            vmstate_path: PathBuf::from("/vmstate.bin"),
            disk_path: PathBuf::from("/disk.raw"),
            disk_extents: None,
            free_ranges: None,
            created_at: jiff::Timestamp::now(),
            snapshot_type: SnapshotType::User,
            kind: SnapshotKind::Full,
            metadata: SnapshotMetadata {
                image: "alpine".to_string(),
                vcpu: 1,
                memory_mib: 256,
                network_config: NetworkConfig {
                    tap_device: "tap".to_string(),
                    tap_fd: None,
                    guest_mac: "00:00:00:00:00:00".to_string(),
                    guest_ip: None,
                    host_ip: None,
                    guest_gateway_ip: None,
                    host_veth: None,
                    loopback_ip: None,
                    dns_server: None,
                    guest_ipv6: None,
                    host_ipv6: None,
                    guest_ipv6_local_only: false,
                    dns_search: None,
                    http_proxy: None,
                    https_proxy: None,
                    namespace_name: None,
                    guest_mtu: None,
                    gateway_through_egress_proxy: None,
                    guest_tcp_direct: Default::default(),
                    proxy: None,
                },
                volumes: vec![],
                health_check_url: None,
                health_check_timeout: 5,
                restore_hook: None,
                guest_thp: None,
                guest_thp_restore: false,
                clock_hold_restore: false,
                dns_override: None,
                hugepages: false,
                host_thp: false,
                extra_disks: vec![],
                pmem_devices: vec![],
                nfs_shares: vec![],
                username: None,
                user: None,
                port_mappings: vec![],
                published_guest_ports: None,
                forward_localhost: vec![],
                host_loopback_ports: None,
                network_mode: Default::default(),
                ipv6_prefix: None,
                tty: false,
                interactive: false,
                kernel_profile: None,
                image_mode: None,
                image_disk_path: None,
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
            },
        };

        let json = serde_json::to_string(&user_config).unwrap();
        let parsed: SnapshotConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.snapshot_type, SnapshotType::User);

        // Test System type
        let system_config = SnapshotConfig {
            snapshot_type: SnapshotType::System,
            ..user_config
        };

        let json = serde_json::to_string(&system_config).unwrap();
        let parsed: SnapshotConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.snapshot_type, SnapshotType::System);
    }

    #[test]
    fn test_snapshot_kind_display() {
        assert_eq!(format!("{}", SnapshotKind::Full), "full");
        assert_eq!(format!("{}", SnapshotKind::DiskOnly), "disk-only");
    }

    #[test]
    fn test_snapshot_kind_json_roundtrip() {
        // Both kinds round-trip through JSON unchanged.
        for kind in [SnapshotKind::Full, SnapshotKind::DiskOnly] {
            let json = serde_json::to_string(&kind).unwrap();
            let parsed: SnapshotKind = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, kind);
        }
    }

    #[test]
    fn test_snapshot_config_kind_disk_only_roundtrip() {
        // A SnapshotConfig tagged DiskOnly must preserve kind through JSON — the
        // run dispatch in later PRs depends on this field surviving.
        let json = r#"{
            "name": "do",
            "vm_id": "x",
            "generation_id": "5d2cb020-b470-498d-a252-f6b6ca75b712",
            "network_boundary_version": 1,
            "container_start_version": 1,
            "source_vsock_socket_path": "/source/vsock.sock",
            "memory_path": "/m",
            "vmstate_path": "/v",
            "disk_path": "/d",
            "created_at": "2024-01-15T10:30:00Z",
            "snapshot_type": "User",
            "kind": "DiskOnly",
            "metadata": {
                "image": "alpine",
                "vcpu": 1,
                "memory_mib": 256,
                "network_config": { "tap_device": "t", "guest_mac": "AA:BB:CC:DD:EE:FF" }
            }
        }"#;
        let config: SnapshotConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.kind, SnapshotKind::DiskOnly);
        // ...and survives a re-serialize round-trip.
        let reparsed: SnapshotConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(reparsed.kind, SnapshotKind::DiskOnly);
    }

    #[test]
    fn image_disk_identity_survives_roundtrip_and_defaults_to_none() {
        // Pre-field snapshot JSON must parse with None (legacy artifacts stay
        // restorable, fail-open by design)...
        let legacy = r#"{
            "image": "x", "vcpu": 1, "memory_mib": 128,
            "network_config": { "tap_device": "t", "guest_mac": "AA:BB:CC:DD:EE:FF" }
        }"#;
        let parsed: SnapshotMetadata = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.image_disk_identity, None);
        // ...and a recorded identity survives the round trip.
        let mut meta = parsed;
        meta.image_disk_identity = Some("1841:73678848:1765574672.000000000".into());
        let reparsed: SnapshotMetadata =
            serde_json::from_str(&serde_json::to_string(&meta).unwrap()).unwrap();
        assert_eq!(
            reparsed.image_disk_identity.as_deref(),
            Some("1841:73678848:1765574672.000000000")
        );
    }

    #[test]
    fn balloon_target_survives_the_round_trip_and_older_snapshots_have_none() {
        // A snapshot written before the field existed parses, with no balloon:
        // its cold boots attach no device, as they did before.
        let legacy = r#"{
            "image": "x", "vcpu": 1, "memory_mib": 128,
            "network_config": { "tap_device": "t", "guest_mac": "AA:BB:CC:DD:EE:FF" }
        }"#;
        let parsed: SnapshotMetadata = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.balloon_mib, None);
        // `snapshot run` reads the target from config.json, so it has to be
        // written there.
        let mut meta = parsed;
        meta.balloon_mib = Some(512);
        let reparsed: SnapshotMetadata =
            serde_json::from_str(&serde_json::to_string(&meta).unwrap()).unwrap();
        assert_eq!(reparsed.balloon_mib, Some(512));

        // What a snapshot reads from the VMM is recorded whole, written to
        // config.json, and handed whole to the cold boot that attaches the device.
        let device = crate::firecracker::BalloonDevice {
            target_mib: 256,
            free_page_reporting: true,
        };
        meta.record_balloon(Some(device));
        let reparsed: SnapshotMetadata =
            serde_json::from_str(&serde_json::to_string(&meta).unwrap()).unwrap();
        assert!(reparsed.balloon_free_page_reporting);
        assert_eq!(reparsed.balloon_device(), Some(device));

        // A VMM with no device leaves no target and no switch behind.
        meta.record_balloon(None);
        assert_eq!(meta.balloon_mib, None);
        assert!(!meta.balloon_free_page_reporting);
        assert_eq!(meta.balloon_device(), None);
    }

    /// The guest's free page reporting order reaches config.json and comes back from it, a
    /// snapshot written before the field reads as having none, and only an order a block
    /// can have is taken from the guest's parameter.
    #[test]
    fn snapshot_metadata_records_the_page_reporting_order() {
        let legacy = r#"{
            "image": "x", "vcpu": 1, "memory_mib": 128,
            "network_config": { "tap_device": "t", "guest_mac": "AA:BB:CC:DD:EE:FF" },
            "balloon_mib": 64, "balloon_free_page_reporting": true
        }"#;
        let mut meta: SnapshotMetadata = serde_json::from_str(legacy).unwrap();
        assert_eq!(meta.page_reporting_order, None);
        assert!(
            !serde_json::to_string(&meta)
                .unwrap()
                .contains("page_reporting_order"),
            "a snapshot without an order writes none"
        );

        meta.page_reporting_order = Some(2);
        let json = serde_json::to_value(&meta).unwrap();
        assert_eq!(json["page_reporting_order"], 2);
        let reparsed: SnapshotMetadata = serde_json::from_value(json).unwrap();
        assert_eq!(reparsed.page_reporting_order, Some(2));

        assert_eq!(parse_page_reporting_order("9\n"), Some(9));
        assert_eq!(parse_page_reporting_order("0"), Some(0));
        assert_eq!(parse_page_reporting_order("10"), Some(10));
        // -1 until a reporting device registers.
        assert_eq!(parse_page_reporting_order("4294967295\n"), None);
        assert_eq!(parse_page_reporting_order(""), None);
        assert_eq!(parse_page_reporting_order("cat: no such file"), None);
    }

    #[test]
    fn test_snapshot_metadata_ipv6_prefix_roundtrip() {
        let metadata = SnapshotMetadata {
            image: "nginx:alpine".to_string(),
            vcpu: 2,
            memory_mib: 512,
            network_config: NetworkConfig::default(),
            volumes: vec![],
            health_check_url: None,
            health_check_timeout: 5,
            restore_hook: None,
            guest_thp: None,
            guest_thp_restore: false,
            clock_hold_restore: false,
            dns_override: None,
            hugepages: false,
            host_thp: false,
            extra_disks: vec![],
            pmem_devices: vec![],
            nfs_shares: vec![],
            username: None,
            user: None,
            port_mappings: vec![],
            published_guest_ports: None,
            forward_localhost: vec![],
            host_loopback_ports: None,
            network_mode: Default::default(),
            ipv6_prefix: Some("2600:1f1c:494:201".to_string()),
            tty: false,
            interactive: false,
            kernel_profile: None,
            image_mode: None,
            image_disk_path: None,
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
        };

        let json = serde_json::to_string(&metadata).unwrap();
        assert!(json.contains("2600:1f1c:494:201"));

        let parsed: SnapshotMetadata = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed.ipv6_prefix,
            Some("2600:1f1c:494:201".to_string()),
            "ipv6_prefix must survive serialization roundtrip"
        );
    }

    #[test]
    fn test_snapshot_metadata_ipv6_prefix_backward_compat() {
        // Old snapshots won't have ipv6_prefix — must deserialize to None
        let json = r#"{
            "image": "nginx:alpine",
            "vcpu": 2,
            "memory_mib": 512,
            "network_config": {
                "tap_device": "tap-old",
                "guest_mac": "AA:BB:CC:DD:EE:FF"
            }
        }"#;

        let metadata: SnapshotMetadata = serde_json::from_str(json).unwrap();
        assert_eq!(
            metadata.ipv6_prefix, None,
            "missing ipv6_prefix must default to None for backward compat"
        );
        assert_eq!(metadata.image, "nginx:alpine");
        assert_eq!(metadata.vcpu, 2);
    }
}
