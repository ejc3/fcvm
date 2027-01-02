use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::network::{NetworkConfig, PortMapping};

/// Safely truncate a string to at most `max_len` characters.
/// Returns a string slice without panicking for short inputs.
pub fn truncate_id(s: &str, max_len: usize) -> &str {
    &s[..max_len.min(s.len())]
}

/// Which pooled namespace a VM has, and which use of it this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PooledNamespace {
    /// The pool's number for the namespace.
    pub slot: u32,
    /// The leases the namespace has had, this VM's included: 1 is a namespace no VM used
    /// before, 2 or more a recycled one.
    pub generation: u64,
}

/// VM state information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmState {
    /// Schema version for future migrations (defaults to 1)
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub vm_id: String,
    pub name: Option<String>,
    pub status: VmStatus,
    pub health_status: HealthStatus,
    /// Container exit code (set when health_status is Stopped)
    #[serde(default)]
    pub exit_code: Option<i32>,
    pub pid: Option<u32>,
    /// Start time of the process recorded in `pid`, in clock ticks since boot
    /// (field 22 of /proc/<pid>/stat). Recorded automatically by
    /// `StateManager::save_state` and used to detect PID reuse: if the process
    /// currently at `pid` has a different start time, the state file is stale
    /// even though /proc/<pid> exists.
    #[serde(default)]
    pub pid_start_time: Option<u64>,
    /// True only after the owning fcvm process has installed its signal/cancellation
    /// handling and every long-lived child resource for this lifecycle. Observers that
    /// need an exact process tree must wait for this publication barrier rather than
    /// racing the earlier PID/state write performed during setup.
    #[serde(default)]
    pub lifecycle_ready: bool,
    /// For a VM restored from a memory snapshot: its guest has acknowledged this restore.
    /// The guest acknowledges after it has retired the snapshot's connections, run the
    /// restore hook and opened its network gate. The owning fcvm writes this under the
    /// state lock when it has the acknowledgement, before it prints the restored record,
    /// and `snapshot create` refuses a restored VM without it
    /// (`commands::common::ensure_restore_acknowledged`). Never written for a VM that was
    /// booted, for a raw guest's clone (it has no agent; `lifecycle_ready` admits it), for a
    /// restore that failed, or for `podman prepare`'s disposable VM. Once
    /// true it stays true: `StateManager` keeps it through every later write of this
    /// process's state. Absent from a state file while false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restore_acknowledged: bool,
    /// Namespace holder PID for rootless networking (used for nsenter health checks)
    #[serde(default)]
    pub holder_pid: Option<u32>,
    /// The pooled namespace this VM runs in, when it claimed one (`crate::netpool`).
    /// `holder_pid` is then the pool's process: it holds this VM's namespace only while
    /// this VM's own process (`pid`, `pid_start_time`) is alive, and serves another VM
    /// afterwards. A reader of a state whose owner is dead must not use it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub netpool: Option<PooledNamespace>,
    /// How this VM's VMM is confined (`--confine`), when it is (`crate::confine`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confinement: Option<crate::confine::Confinement>,
    /// Monotonically increasing count of host-side vsock transport resets.
    /// Bumped (locked read-modify-write via `StateManager::bump_vsock_epoch`)
    /// after every snapshot pause/save of this VM and BEFORE the VM resumes:
    /// the pause silently orphans in-flight vsock connections (no error on
    /// either side), so a changed epoch tells a blocked exec client its
    /// session is dead (see `commands::exec::SnapshotOrphanGuard`). Defaults
    /// to 0 so state files written before this field existed still load.
    #[serde(default)]
    pub vsock_epoch: u64,
    /// A snapshot create closed this VM's network gate and could not open it again: the
    /// guest refuses every new TCP connection, in and out, and keeps the ones it has.
    /// Written before a create's first ask of the guest to reopen and cleared by the ask
    /// that opens the gate (`commands::common::reopen_until_open`), so it is also true
    /// while a create is asking, and stays true when the guest refuses a resume as
    /// another boundary's. A later
    /// `snapshot create` asks the guest once more and is refused while the gate stays
    /// closed. Absent from a state file while false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub network_gate_closed: bool,
    /// The token of the snapshot create whose boundary this VM's guest last was, or still
    /// is, owed a resume for (#2159). The create writes it before its prepare, which puts
    /// it into the guest's `owed` mark, and every resume carries it; it is cleared when
    /// the guest reports its gate open. While `network_gate_closed` it is what a later
    /// create's one ask sends. It can differ from the guest's mark (a prepare that failed
    /// before it wrote the mark, over an older boundary's): the guest then refuses the
    /// resume as stale and the create reports it. It orders resumes and is not a secret.
    /// Absent while none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary_token: Option<String>,
    pub created_at: jiff::Timestamp,
    pub last_updated: jiff::Timestamp,
    pub config: VmConfig,
}

fn default_schema_version() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VmStatus {
    Starting,
    Running,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    Unknown,
    Healthy,
    Unhealthy,
    Timeout,
    Unreachable,
    /// Container has stopped (process exited)
    Stopped,
}

/// Type of fcvm process
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessType {
    /// Standard VM from `fcvm podman run`
    Vm,
    /// Memory server from `fcvm snapshot serve`
    Serve,
    /// Clone from `fcvm snapshot run`
    Clone,
}

/// Extra disk configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtraDisk {
    pub path: String,
    pub mount_path: String,
    pub read_only: bool,
}

/// A read-only host image attached through virtio-pmem (`--pmem`). Device N in
/// `pmem_devices` is `/dev/pmemN` in the guest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PmemDevice {
    /// The pmem store entry Firecracker maps (`<data_dir>/pmem/<hex>.img`, canonical), a
    /// read-only copy of `source`. Firecracker records it in the snapshot and reopens it
    /// at this path on restore.
    pub path: String,
    /// Canonical host path of the image the entry was copied from, which is what
    /// `--pmem` named. Used in messages and listings; nothing maps it.
    pub source: String,
    /// Mount path inside the guest and the container
    pub mount_path: String,
    /// The entry's inode, length and modification time when the device was attached
    /// (`storage::pmem::entry_identity`). An entry is never rewritten, so a restore that
    /// finds another identity refuses an entry that is missing or was replaced.
    pub identity: String,
}

impl PmemDevice {
    /// The `--pmem` spec that attaches this device again.
    pub fn spec(&self) -> String {
        format!("{}:{}:ro", self.path, self.mount_path)
    }
}

/// NFS share configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NfsShare {
    /// Host directory being exported
    pub host_path: String,
    /// Mount path inside guest/container
    pub mount_path: String,
    /// Read-only mount
    pub read_only: bool,
}

fn default_health_check_timeout() -> u64 {
    5
}

/// Deserialize a field that is present in the file, null included, as `Some`, so a
/// field missing from a file written before it existed stays `None` (the serde
/// `default`).
pub fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmConfig {
    pub image: String,
    pub vcpu: u8,
    pub memory_mib: u32,
    pub network: NetworkConfig,
    pub volumes: Vec<String>,
    // Note: env vars intentionally NOT stored here - they may contain secrets
    // and state files are world-readable. Env is passed directly to MMDS.
    /// Extra block devices (paths to raw disk images)
    #[serde(default)]
    pub extra_disks: Vec<ExtraDisk>,
    /// Read-only virtio-pmem images, in device order (/dev/pmem0, /dev/pmem1, ...)
    #[serde(default)]
    pub pmem_devices: Vec<PmemDevice>,
    /// NFS shares to mount in guest
    #[serde(default)]
    pub nfs_shares: Vec<NfsShare>,
    /// HTTP health check URL. None means check container running status via fc-agent.
    pub health_check_url: Option<String>,
    /// Timeout in seconds for HTTP health check requests.
    #[serde(default = "default_health_check_timeout")]
    pub health_check_timeout: u64,
    /// The command the guest runs inside the container after every restore of this
    /// VM's snapshot, before the clone is published; see `--on-restore`.
    #[serde(default)]
    pub restore_hook: Option<String>,
    /// The guest's transparent huge page mode (`--guest-thp`); none is the kernel's own.
    #[serde(default)]
    pub guest_thp: Option<String>,
    /// Whether this VM's fc-agent applies a restore's huge page mode: set by a cold boot,
    /// inherited by a clone from its snapshot.
    #[serde(default)]
    pub guest_thp_restore: bool,
    /// The same for `snapshot run --hold-wall-clock`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clock_hold_restore: bool,
    /// The `--dns` this VM's guest was booted with (`Some(None)`: none), recorded in
    /// its snapshots so a restore keeps it rather than giving the guest the restoring
    /// host's resolvers. `None` is a state written before this was recorded, and its
    /// snapshots say so too (`SnapshotMetadata::source_dns_override`).
    #[serde(
        default,
        deserialize_with = "crate::state::present",
        skip_serializing_if = "Option::is_none"
    )]
    pub dns_override: Option<Option<String>>,
    /// Which snapshot this process is serving or was cloned from
    pub snapshot_name: Option<String>,
    /// The `generation_id` that snapshot had when this VM was restored from it or saved to it.
    /// Another VM can replace the snapshot of that name, and then its memory is not this VM's
    /// (`commands::common::parent_generation_matches`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_generation: Option<uuid::Uuid>,
    /// For a VM that was restored from an overlay: the snapshot that the overlay is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_base: Option<OverlayBase>,
    /// Process type: vm (podman run), serve (snapshot serve), clone (snapshot run)
    pub process_type: Option<ProcessType>,
    /// For clones: which serve process PID spawned this clone
    pub serve_pid: Option<u32>,
    /// For serve processes: how the UFFD server materialises pages ("copy" | "minor").
    /// Clones read this off the serve state so they ask Firecracker for the matching
    /// memory backend — the two ends of the handshake must agree.
    #[serde(default)]
    pub uffd_mode: Option<String>,
    /// Original VM lineage for restored snapshots and disk redirects.
    /// Set when VM is restored from cache or snapshot. The vmstate.bin stores
    /// paths from the original VM, so when this VM is later snapshotted, we need
    /// to preserve this original_vm_id. Exact vsock redirection uses
    /// `source_vsock_socket_path`, since the source may use `--vsock-dir`.
    #[serde(default)]
    pub original_vsock_vm_id: Option<String>,
    /// This VM's runtime directory (`paths::vm_runtime_dir` when it started, on tmpfs: its
    /// API socket, vsock sockets, markers), recorded so a later fcvm finds it where the build
    /// that started the VM put it, whatever layout that build used
    /// (`VmState::vm_runtime_dir`). None in a state written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_runtime_dir: Option<std::path::PathBuf>,
    /// This VM's disk directory (`paths::vm_disk_dir` when it started, on the store: its
    /// disks, and the logs its runtime directory does not hold). None in a state written before the two were apart, whose runtime
    /// directory held both (`VmState::vm_disk_dir`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_disk_dir: Option<std::path::PathBuf>,
    /// Actual host-side base socket used for this running VM's vsock device.
    ///
    /// This may live outside the per-VM runtime directory when `--vsock-dir`
    /// is used. Snapshot control commands must use this recorded path instead
    /// of reconstructing one from `vm_id`. Serve-only states have no VM vsock
    /// and leave this as `None`.
    #[serde(default)]
    pub vsock_socket_path: Option<std::path::PathBuf>,
    /// Exact vsock base path embedded in this VM's VMM snapshot state.
    ///
    /// For a cold boot this equals `vsock_socket_path`. So does it for a restored
    /// clone whose snapshot load overrode the vsock path (Firecracker 1.16.0 and
    /// later). On an older Firecracker the clone listens on its clone-local
    /// `vsock_socket_path` while its VMM state still names the ancestor path, and
    /// carrying that source path is what grand-clone mount redirection needs.
    #[serde(default)]
    pub source_vsock_socket_path: Option<std::path::PathBuf>,
    /// Published port mappings (host:guest)
    #[serde(default)]
    pub port_mappings: Vec<PortMapping>,
    /// The guest ports the guest was set up to publish when it booted (fc-agent DNATs
    /// each TCP one to its loopback). `port_mappings` are the host listeners, and a
    /// clone restored from memory keeps its snapshot's guest set whatever it publishes
    /// on the host. None when written before this field existed: `guest_ports()` then
    /// reads the set from `port_mappings`.
    #[serde(default)]
    pub published_guest_ports: Option<Vec<crate::network::GuestPort>>,
    /// Guest localhost ports forwarded to the host's loopback (--forward-localhost).
    /// Routed mode needs these to set up the host-side relay; clones inherit them
    /// from snapshots so forwarding is re-established after restore.
    #[serde(default)]
    pub forward_localhost: Vec<u16>,
    /// The host loopback ports this VM is limited to (--host-loopback-ports). None: no limit.
    /// Set with [`VmConfig::limit_host_loopback_ports`]. Absent from a state file while None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_loopback_ports: Option<crate::network::HostLoopbackPorts>,
    /// User-defined labels for tagging/filtering VMs
    #[serde(default)]
    pub labels: HashMap<String, String>,
    /// Kernel profile this VM booted with (None = "default"). Carried into
    /// snapshot metadata so cold-boot clones / reboot plans use the same kernel.
    #[serde(default)]
    pub kernel_profile: Option<String>,
    /// Image delivery mode for localhost images ("overlay" | "btrfs" | "archive");
    /// None for registry-pulled images.
    #[serde(default)]
    pub image_mode: Option<String>,
    /// Host path of the read-only image device attached to this VM (overlay
    /// additionalImageStore or docker archive). Content-addressed cache file.
    #[serde(default)]
    pub image_disk_path: Option<std::path::PathBuf>,
    /// Build identity (SHA-256, `utils::image_disk_digest`) of that disk at BOOT time — the build
    /// the container was provisioned against. Copied into snapshot metadata so
    /// restore can refuse a snapshot whose disk was rebuilt underneath it.
    #[serde(default)]
    pub image_disk_identity: Option<String>,
    /// The image disk is attached as virtio-pmem and not as a drive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub image_disk_pmem: bool,
    /// Whether VM uses 2MB hugepage-backed memory
    #[serde(default)]
    pub hugepages: bool,
    /// Whether this VM's memory is advised for the host's transparent huge pages: a
    /// `podman prepare`, or a clone whose load asked for them. Its snapshots record it, and
    /// their restores ask for the pages they need instead of the setting the snapshot holds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_thp: bool,
    /// Whether FUSE volumes use portable inode numbering (RemapFs)
    #[serde(default)]
    pub portable_volumes: bool,
    /// Container user spec (e.g. "UID:GID"). When set, the container runs
    /// as this user via rootless podman. Health checks use this to set
    /// XDG_RUNTIME_DIR=/run/user/<uid>.
    ///
    /// IMPORTANT: When adding fields here that affect snapshot restore behavior,
    /// also add them to SnapshotMetadata (storage/snapshot.rs) and update
    /// snapshot.rs to restore them from metadata. Otherwise warm starts will
    /// have missing config.
    #[serde(default)]
    pub user: Option<String>,
    /// Network mode used for this VM (bridged, rootless, routed).
    /// Stored so clones inherit the same networking mode from snapshots.
    #[serde(default)]
    pub network_mode: crate::firecracker::FcNetworkMode,
    /// Explicit routable IPv6 /64 prefix for routed mode.
    /// When set, MASQUERADE is skipped and auto-detect is bypassed.
    #[serde(default)]
    pub ipv6_prefix: Option<String>,
    /// Whether a PTY is allocated for the container.
    #[serde(default)]
    pub tty: bool,
    /// Whether stdin is forwarded to the container.
    #[serde(default)]
    pub interactive: bool,
    /// Username created in the VM for rootless podman.
    /// Used by health checks to run `runuser -u <username> -- podman inspect`.
    #[serde(default)]
    pub username: Option<String>,
    /// Which VMM backend runs this VM (Firecracker or Cloud Hypervisor). Recorded so
    /// `snapshot create`/`run` drive the right control plane. Defaults to Firecracker for
    /// state files written before this field existed (#632 P2).
    #[serde(default)]
    pub hypervisor: crate::hypervisor::Backend,
    /// Firecracker binary this VM runs on. Snapshots of the VM record it, so a
    /// restore runs on the binary that made the snapshot. None for Cloud
    /// Hypervisor VMs and for state files written before this field existed.
    #[serde(default)]
    pub firecracker_bin: Option<std::path::PathBuf>,
    /// Balloon target in MiB that a cold boot of this VM attaches the device at
    /// (--balloon). Snapshots of the VM record it, so a disk-only clone and a
    /// restored clone that reboots get the device back. None when the VM has no
    /// balloon device and for state files written before this field existed.
    #[serde(default)]
    pub balloon_mib: Option<u32>,
    /// Whether a cold boot of this VM attaches its balloon device with free page
    /// reporting (--free-page-reporting). A cold boot records what fcvm sent and a
    /// restore what the VMM reports. It says what the device offers, not what the
    /// guest accepted. False for a VM with no balloon device.
    #[serde(default)]
    pub balloon_free_page_reporting: bool,
    /// Queues of each drive when the VM was booted with more than one. A
    /// snapshot of the VM records it for the cold boots made from that snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive_queues: Option<u16>,
    /// Host PCI addresses (SSSS:BB:DD.F) passed through to this VM (--gpu). They
    /// were attached when the VM was restored; a VM with them can not be snapshotted.
    #[serde(default)]
    pub gpus: Vec<String>,
    /// The container start notification version this VM's fc-agent speaks
    /// (`storage::snapshot::SNAPSHOT_CONTAINER_START_VERSION`). Every VM this fcvm starts
    /// has it or, in its place, `host_loopback_ports`
    /// ([`VmConfig::limit_host_loopback_ports`]). A VM with neither was started by an fcvm
    /// from before the notification, or lost its limit to an older fcvm's rewrite of this
    /// file, and `snapshot create` refuses it.
    #[serde(default)]
    pub container_start_version: Option<u32>,
    /// The version of each protocol this VM's fc-agent speaks with its host. A snapshot of the
    /// VM carries them. None is a VM started by an fcvm that did not record them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_protocols: Option<crate::guest_protocols::GuestProtocols>,
    /// What runs in the guest: a Linux guest with fc-agent (every VM `podman run` starts),
    /// or a raw guest such as Windows (`fcvm vm run`), which runs no fc-agent. Linux for
    /// state files written before this field existed. Always written, so `fcvm ls --json`
    /// names it for every VM.
    #[serde(default)]
    pub guest: Guest,
    /// UEFI firmware a raw VM booted (`fcvm vm run --firmware`). None for a kernel boot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<std::path::PathBuf>,
    /// The guest TCP port a raw VM's health probe asks for an RDP connection confirm
    /// (`fcvm vm run --health-port`). None for a Linux guest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_port: Option<u16>,
    /// A raw VM's Unix socket that reaches its Remote Desktop port (`<data dir>/rdp.sock`,
    /// absolute), which is how the bridge connects to it; `fcvm ls --json` shows it as
    /// `.config.rdp_socket`. None for a Linux guest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rdp_socket: Option<std::path::PathBuf>,
}

/// What runs in a VM's guest. Everything fcvm does inside a Linux guest goes through
/// fc-agent: the boot plan, the container, exec, volumes, health and the snapshot's
/// network boundary. A raw guest has none of it, so fcvm only boots, probes, snapshots
/// and restores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Guest {
    /// A Linux guest running fc-agent.
    #[default]
    Linux,
    /// A Windows guest booted from UEFI firmware, running no fc-agent.
    Windows,
}

impl Guest {
    pub fn is_linux(&self) -> bool {
        *self == Guest::Linux
    }

    /// Whether fc-agent runs in this guest.
    pub fn runs_fc_agent(&self) -> bool {
        self.is_linux()
    }
}

/// The snapshot `name` of this `generation`, which the snapshot of the generation `of_overlay` is an
/// overlay on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayBase {
    pub of_overlay: uuid::Uuid,
    pub name: String,
    pub generation: uuid::Uuid,
}

impl VmConfig {
    /// The snapshot that a new overlay of this VM is on, and that gets the list of the pages that the
    /// VM used, with its generation: the one that the VM was restored from or last saved to, or the one
    /// which that is an overlay on.
    ///
    /// A VM of an overlay runs on the memory and on copies of the disks of the overlay's base, and has
    /// all that the overlay changed as its own. So its difference from that base is the overlay and what
    /// the VM changed since, and the overlay itself is not needed for it.
    pub fn whole_snapshot(&self) -> Option<(&str, Option<uuid::Uuid>)> {
        let name = self.snapshot_name.as_deref()?;
        Some(match self.base_of_its_overlay() {
            Some(base) => (&base.name, Some(base.generation)),
            None => (name, self.snapshot_generation),
        })
    }

    /// The base of the overlay that the VM was restored from, until the VM reboots. It has other memory
    /// then, and can be saved as a whole snapshot, which is of another generation.
    pub fn base_of_its_overlay(&self) -> Option<&OverlayBase> {
        self.snapshot_name.as_ref()?;
        let base = self.overlay_base.as_ref();
        base.filter(|base| Some(base.of_overlay) == self.snapshot_generation)
    }

    /// Set the VM's `--host-loopback-ports`. A limited VM's state has no
    /// `container_start_version`, so an fcvm from before the option, which drops the limit
    /// when it rewrites the file, refuses to snapshot the VM; and a state with neither,
    /// which such a rewrite leaves, is refused by this one
    /// (`commands::common::build_snapshot_config`).
    pub fn limit_host_loopback_ports(&mut self, limit: Option<crate::network::HostLoopbackPorts>) {
        if limit.is_some() {
            self.container_start_version = None;
        }
        self.host_loopback_ports = limit;
    }

    /// Record that the VM's guest booted the fc-agent that ships with this fcvm: it applies a
    /// restore's huge page mode, can hold the wall clock, and speaks this fcvm's protocols.
    pub fn booted_this_fcvms_agent(&mut self) {
        self.guest_thp_restore = true;
        self.clock_hold_restore = true;
        self.guest_protocols = Some(crate::guest_protocols::ours());
    }

    /// The guest ports this VM's guest was set up to publish: the recorded set, or the guest
    /// side of `port_mappings` when none is recorded.
    pub fn guest_ports(&self) -> Vec<crate::network::GuestPort> {
        self.published_guest_ports
            .clone()
            .unwrap_or_else(|| crate::network::GuestPort::of(&self.port_mappings))
    }

    /// The balloon device a cold boot of this VM attaches, or None for a VM with
    /// no device: the recorded target and free page reporting switch.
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

impl VmState {
    /// This VM's runtime directory: the one its state recorded when it started. Every fcvm
    /// that puts a VM's directory in a bucket of `vm-disks` records it, so a state without
    /// the record was written by a build that put it directly in `vm-disks`.
    pub fn vm_runtime_dir(&self) -> std::path::PathBuf {
        match &self.config.vm_runtime_dir {
            Some(dir) => dir.clone(),
            None => crate::paths::vm_disks_dir().join(&self.vm_id),
        }
    }

    /// This VM's disk directory: the one its state recorded, else its runtime directory,
    /// which held the disks too in a state written before the two were apart.
    pub fn vm_disk_dir(&self) -> std::path::PathBuf {
        match &self.config.vm_disk_dir {
            Some(dir) => dir.clone(),
            None => self.vm_runtime_dir(),
        }
    }

    pub fn new(vm_id: String, image: String, vcpu: u8, memory_mib: u32) -> Self {
        let now = jiff::Timestamp::now();
        Self {
            schema_version: 1,
            vm_id,
            name: None,
            status: VmStatus::Starting,
            health_status: HealthStatus::Unknown,
            exit_code: None,
            pid: None,
            pid_start_time: None,
            lifecycle_ready: false,
            restore_acknowledged: false,
            holder_pid: None,
            netpool: None,
            confinement: None,
            vsock_epoch: 0,
            network_gate_closed: false,
            boundary_token: None,
            created_at: now,
            last_updated: now,
            config: VmConfig {
                vm_runtime_dir: None,
                vm_disk_dir: None,
                image,
                vcpu,
                memory_mib,
                network: NetworkConfig::default(),
                volumes: Vec::new(),
                extra_disks: Vec::new(),
                pmem_devices: Vec::new(),
                nfs_shares: Vec::new(),
                health_check_url: None,
                health_check_timeout: 5,
                restore_hook: None,
                guest_thp: None,
                guest_thp_restore: false,
                clock_hold_restore: false,
                dns_override: None,
                snapshot_name: None,
                snapshot_generation: None,
                overlay_base: None,
                process_type: Some(ProcessType::Vm),
                serve_pid: None,
                uffd_mode: None,
                original_vsock_vm_id: None,
                vsock_socket_path: None,
                source_vsock_socket_path: None,
                port_mappings: Vec::new(),
                published_guest_ports: None,
                forward_localhost: Vec::new(),
                host_loopback_ports: None,
                network_mode: crate::firecracker::FcNetworkMode::default(),
                tty: false,
                interactive: false,
                labels: HashMap::new(),
                hugepages: false,
                host_thp: false,
                portable_volumes: false,
                user: None,
                username: None,
                ipv6_prefix: None,
                kernel_profile: None,
                image_mode: None,
                image_disk_path: None,
                image_disk_identity: None,
                image_disk_pmem: false,
                hypervisor: crate::hypervisor::Backend::default(),
                firecracker_bin: None,
                balloon_mib: None,
                balloon_free_page_reporting: false,
                drive_queues: None,
                gpus: Vec::new(),
                container_start_version: Some(
                    crate::storage::snapshot::SNAPSHOT_CONTAINER_START_VERSION,
                ),
                guest_protocols: Some(crate::guest_protocols::ours()),
                guest: Guest::Linux,
                firmware: None,
                health_port: None,
                rdp_socket: None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A VM of an overlay is a VM of the overlay's base until it reboots, which only takes the
    /// snapshot's name away. The next create records only the new snapshot's name and generation.
    #[test]
    fn the_whole_snapshot_of_a_vm_of_an_overlay_is_the_overlays_base() {
        let [overlay, base, saved] = [1, 2, 3].map(uuid::Uuid::from_u128);
        let mut config = VmState::new("vm".into(), "alpine".into(), 1, 512).config;
        assert_eq!(config.whole_snapshot(), None);
        config.snapshot_name = Some("overlay".into());
        config.snapshot_generation = Some(overlay);
        assert_eq!(config.whole_snapshot(), Some(("overlay", Some(overlay))));
        config.overlay_base = Some(OverlayBase {
            of_overlay: overlay,
            name: "base".into(),
            generation: base,
        });
        assert_eq!(config.whole_snapshot(), Some(("base", Some(base))));
        config.snapshot_name = None;
        assert_eq!(config.whole_snapshot(), None);
        assert_eq!(config.base_of_its_overlay(), None);
        config.snapshot_name = Some("saved".into());
        config.snapshot_generation = Some(saved);
        assert_eq!(config.whole_snapshot(), Some(("saved", Some(saved))));
        assert_eq!(config.base_of_its_overlay(), None);
    }

    /// Every start records its VM's runtime directory and disk directory before it writes
    /// the VM's first state (`claim_name`): a reader of a running VM's directory (exec,
    /// health, the memory server writing why it refused a clone, snapshot create reading the
    /// disks) takes it from the state, and one written without it is read as an older
    /// layout, a directory the VM does not have.
    #[test]
    fn every_start_records_its_runtime_directory_before_the_first_state() {
        let sources = [
            ("podman/mod.rs", include_str!("../commands/podman/mod.rs")),
            ("snapshot.rs", include_str!("../commands/snapshot.rs")),
            ("vm.rs", include_str!("../commands/vm.rs")),
        ];
        let mut claims = 0;
        for (file, source) in sources {
            for (at, _) in source.match_indices(".claim_name(&mut vm_state)") {
                if source[..at].ends_with('"') {
                    continue;
                }
                let function = ["\nfn ", "\npub fn ", "\nasync fn ", "\npub async fn "]
                    .iter()
                    .filter_map(|start| source[..at].rfind(start))
                    .max()
                    .unwrap_or(0);
                assert!(
                    source[function..at].contains("config.vm_runtime_dir = Some("),
                    "{file}: the state is first written at byte {at} before its runtime \
                     directory is recorded"
                );
                assert!(
                    source[function..at].contains("config.vm_disk_dir = Some("),
                    "{file}: the state is first written at byte {at} before its disk \
                     directory is recorded"
                );
                claims += 1;
            }
        }
        assert_eq!(
            claims, 4,
            "podman run, snapshot run, the raw restore and vm run"
        );
    }

    /// A state that records no disk directory was written when the runtime directory held
    /// the disks too, so the disks are looked for there; one that records it is believed.
    #[test]
    fn a_state_without_a_disk_directory_finds_its_disks_in_its_runtime_directory() {
        let mut state = VmState::new("vm-123".to_string(), "image".to_string(), 1, 512);
        let old = std::path::PathBuf::from("/srv/store/vm-disks/ab/vm-123");
        state.config.vm_runtime_dir = Some(old.clone());
        assert_eq!(state.vm_disk_dir(), old);
        let disk = std::path::PathBuf::from("/srv/store/vm-disks/cd/vm-123");
        state.config.vm_runtime_dir = Some("/run/fcvm-0/k/boot-b/vm/123".into());
        state.config.vm_disk_dir = Some(disk.clone());
        assert_eq!(state.vm_disk_dir(), disk);
        let json = serde_json::to_value(&state.config).unwrap();
        assert_eq!(json["vm_disk_dir"], "/srv/store/vm-disks/cd/vm-123");
        state.config.vm_disk_dir = None;
        let json = serde_json::to_value(&state.config).unwrap();
        assert!(json.get("vm_disk_dir").is_none(), "{json}");
    }

    #[test]
    fn test_vm_state_new() {
        let state = VmState::new("vm-123".to_string(), "nginx:latest".to_string(), 2, 512);

        assert_eq!(state.vm_id, "vm-123");
        assert_eq!(state.config.image, "nginx:latest");
        assert_eq!(state.config.vcpu, 2);
        assert_eq!(state.config.memory_mib, 512);
        assert!(matches!(state.status, VmStatus::Starting));
        assert!(state.name.is_none());
        assert!(state.pid.is_none());
    }

    #[test]
    fn test_vm_state_serialization() {
        let mut state = VmState::new("vm-456".to_string(), "redis:alpine".to_string(), 1, 256);
        state.config.vsock_socket_path =
            Some(std::path::PathBuf::from("/custom/vsock-dir/vsock.sock"));
        state.config.source_vsock_socket_path =
            Some(std::path::PathBuf::from("/custom/vsock-dir/vsock.sock"));

        let json = serde_json::to_string(&state).unwrap();
        let deserialized: VmState = serde_json::from_str(&json).unwrap();

        assert_eq!(state.vm_id, deserialized.vm_id);
        assert_eq!(state.config.image, deserialized.config.image);
        assert_eq!(
            deserialized.config.vsock_socket_path.as_deref(),
            Some(std::path::Path::new("/custom/vsock-dir/vsock.sock")),
            "the exact custom vsock path must survive state persistence"
        );
        assert_eq!(
            deserialized.config.source_vsock_socket_path.as_deref(),
            Some(std::path::Path::new("/custom/vsock-dir/vsock.sock")),
            "the VMM-embedded source path must survive state persistence"
        );

        let mut old_json: serde_json::Value = serde_json::from_str(&json).unwrap();
        old_json["config"]
            .as_object_mut()
            .unwrap()
            .remove("vsock_socket_path");
        old_json["config"]
            .as_object_mut()
            .unwrap()
            .remove("source_vsock_socket_path");
        let old_state: VmState = serde_json::from_value(old_json).unwrap();
        assert!(
            old_state.config.vsock_socket_path.is_none(),
            "states without a running-VM vsock path must fail closed at snapshot time"
        );
        assert!(old_state.config.source_vsock_socket_path.is_none());
    }

    #[test]
    fn test_process_type_serialization() {
        // ProcessType serializes to lowercase strings (matching JSON convention)
        let vm = ProcessType::Vm;
        let serve = ProcessType::Serve;
        let clone = ProcessType::Clone;

        assert_eq!(serde_json::to_string(&vm).unwrap(), "\"vm\"");
        assert_eq!(serde_json::to_string(&serve).unwrap(), "\"serve\"");
        assert_eq!(serde_json::to_string(&clone).unwrap(), "\"clone\"");

        // Test round-trip deserialization
        let vm_from_str: ProcessType = serde_json::from_str("\"vm\"").unwrap();
        let serve_from_str: ProcessType = serde_json::from_str("\"serve\"").unwrap();
        let clone_from_str: ProcessType = serde_json::from_str("\"clone\"").unwrap();

        assert_eq!(vm_from_str, ProcessType::Vm);
        assert_eq!(serve_from_str, ProcessType::Serve);
        assert_eq!(clone_from_str, ProcessType::Clone);
    }

    #[test]
    fn test_vsock_epoch_defaults_to_zero_for_old_state_files() {
        // State files written before vsock_epoch existed must load as epoch 0,
        // and a bumped epoch must round-trip.
        let mut state = VmState::new("vm-old".to_string(), "alpine:latest".to_string(), 1, 128);
        assert_eq!(state.vsock_epoch, 0);

        let mut json: serde_json::Value = serde_json::to_value(&state).unwrap();
        json.as_object_mut().unwrap().remove("vsock_epoch");
        let loaded: VmState = serde_json::from_value(json).unwrap();
        assert_eq!(loaded.vsock_epoch, 0, "missing field must default to 0");

        state.vsock_epoch = 7;
        let roundtrip: VmState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(roundtrip.vsock_epoch, 7);
    }

    #[test]
    fn balloon_target_survives_state_persistence_and_older_files_have_none() {
        let mut state = VmState::new("vm-old".to_string(), "alpine:latest".to_string(), 1, 128);
        assert_eq!(state.config.balloon_mib, None);

        // A state file written before the field existed loads, with no balloon.
        let mut json: serde_json::Value = serde_json::to_value(&state).unwrap();
        json["config"]
            .as_object_mut()
            .unwrap()
            .remove("balloon_mib");
        let loaded: VmState = serde_json::from_value(json).unwrap();
        assert_eq!(loaded.config.balloon_mib, None);

        // `snapshot create` runs in another process and reads the target from the
        // state file, so it has to be written there.
        state.config.balloon_mib = Some(512);
        let roundtrip: VmState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(roundtrip.config.balloon_mib, Some(512));

        // What a restore reads from the VMM is recorded whole, written to the state
        // file, and handed whole to the cold boot that attaches the device again.
        let device = crate::firecracker::BalloonDevice {
            target_mib: 256,
            free_page_reporting: true,
        };
        state.config.record_balloon(Some(device));
        let roundtrip: VmState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(roundtrip.config.balloon_free_page_reporting);
        assert_eq!(roundtrip.config.balloon_device(), Some(device));

        // A VMM with no device leaves no target and no switch behind.
        state.config.record_balloon(None);
        assert_eq!(state.config.balloon_mib, None);
        assert!(!state.config.balloon_free_page_reporting);
        assert_eq!(state.config.balloon_device(), None);
    }

    #[test]
    fn test_lifecycle_ready_defaults_false_when_absent() {
        let mut state = VmState::new("vm-old".to_string(), "alpine:latest".to_string(), 1, 128);
        assert!(!state.lifecycle_ready);

        let mut json: serde_json::Value = serde_json::to_value(&state).unwrap();
        json.as_object_mut().unwrap().remove("lifecycle_ready");
        let loaded: VmState = serde_json::from_value(json).unwrap();
        assert!(
            !loaded.lifecycle_ready,
            "a state file without the readiness barrier must fail closed"
        );

        state.lifecycle_ready = true;
        let roundtrip: VmState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(roundtrip.lifecycle_ready);
    }

    /// A state file written before raw guests existed has no `guest`, `firmware`,
    /// `health_port` or `rdp_socket` and loads as a Linux guest with none of them; a
    /// Windows guest's state round-trips. Every state names its guest, so `fcvm ls --json`
    /// shows `.config.guest` for every VM, and a raw VM's `.config.rdp_socket`.
    #[test]
    fn a_state_file_without_a_guest_kind_is_a_linux_guest() {
        let state = VmState::new("vm-old".to_string(), "alpine:latest".to_string(), 1, 128);
        let mut json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["config"]["guest"], "linux");
        for field in ["firmware", "health_port", "rdp_socket"] {
            assert!(
                json["config"].get(field).is_none(),
                "{field} written for Linux"
            );
        }
        json["config"].as_object_mut().unwrap().remove("guest");
        let loaded: VmState = serde_json::from_value(json).unwrap();
        assert_eq!(loaded.config.guest, Guest::Linux);
        assert!(loaded.config.guest.runs_fc_agent());
        assert_eq!(loaded.config.firmware, None);
        assert_eq!(loaded.config.health_port, None);
        assert_eq!(loaded.config.rdp_socket, None);

        let mut raw = state.clone();
        raw.config.guest = Guest::Windows;
        raw.config.firmware = Some(std::path::PathBuf::from("/fw/CLOUDHV.fd"));
        raw.config.health_port = Some(3389);
        raw.config.rdp_socket = Some(std::path::PathBuf::from("/vm-disks/vm-raw/rdp.sock"));
        let json = serde_json::to_value(&raw).unwrap();
        assert_eq!(json["config"]["guest"], "windows");
        assert_eq!(json["config"]["rdp_socket"], "/vm-disks/vm-raw/rdp.sock");
        let loaded: VmState = serde_json::from_value(json).unwrap();
        assert_eq!(loaded.config.guest, Guest::Windows);
        assert!(!loaded.config.guest.runs_fc_agent());
        assert_eq!(
            loaded.config.firmware.as_deref(),
            Some(std::path::Path::new("/fw/CLOUDHV.fd"))
        );
        assert_eq!(loaded.config.health_port, Some(3389));
        assert_eq!(
            loaded.config.rdp_socket.as_deref(),
            Some(std::path::Path::new("/vm-disks/vm-raw/rdp.sock"))
        );
    }

    #[test]
    fn test_vm_config_process_type() {
        // Test that VmConfig correctly serializes process_type as enum
        let state = VmState::new("vm-789".to_string(), "alpine:latest".to_string(), 1, 128);

        let json = serde_json::to_string_pretty(&state).unwrap();
        assert!(json.contains("\"process_type\": \"vm\""));

        // Test that we can deserialize JSON with string process_type
        let json_with_string_type = r#"{
            "schema_version": 1,
            "vm_id": "test-vm",
            "name": null,
            "status": "running",
            "health_status": "unknown",
            "pid": 12345,
            "created_at": "2024-01-01T00:00:00Z",
            "last_updated": "2024-01-01T00:00:00Z",
            "config": {
                "image": "test:latest",
                "vcpu": 1,
                "memory_mib": 256,
                "network": {
                    "tap_device": "tap0",
                    "guest_mac": "00:00:00:00:00:00",
                    "guest_ip": null,
                    "host_ip": null,
                    "host_veth": null
                },
                "volumes": [],
                "health_check_url": null,
                "snapshot_name": null,
                "process_type": "serve",
                "serve_pid": null
            }
        }"#;

        let state: VmState = serde_json::from_str(json_with_string_type).unwrap();
        assert_eq!(state.config.process_type, Some(ProcessType::Serve));
    }
}
