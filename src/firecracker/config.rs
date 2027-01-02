//! Firecracker launch configuration.
//!
//! This module is the SINGLE SOURCE OF TRUTH for Firecracker VM configuration.
//! The same config struct is used for:
//! 1. Computing cache keys (hash the JSON)
//! 2. Actually launching Firecracker (via apply method)
//!
//! This ensures the cache key exactly matches what Firecracker receives.
//! If you need a new parameter that affects VM state, add it HERE.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Complete Firecracker VM launch configuration.
/// Serialize this to JSON for cache key computation.
/// All fields here affect the cached VM state.
#[derive(Debug, Clone, Serialize)]
pub struct FirecrackerConfig {
    /// Boot source configuration
    pub boot_source: BootSource,
    /// Machine configuration (CPU, memory)
    pub machine_config: MachineConfig,
    /// Root drive configuration
    pub drives: Vec<Drive>,
    /// Container image identifier (digest for localhost images, name for remote).
    /// Used in snapshot cache key computation.
    pub container_image: String,
    /// Original image name for the MMDS plan (what the guest uses to find the image).
    /// Excluded from cache key — content hash in container_image handles cache correctness.
    #[serde(skip)]
    pub container_image_name: String,
    /// Container command (affects what runs after container starts)
    pub container_cmd: Option<Vec<String>>,
    /// Network mode (bridged or rootless)
    pub network_mode: NetworkMode,
    /// Data directory for mutable VM data (vm-disks, state).
    /// Included in cache key because Firecracker snapshots store absolute paths.
    /// Different data_dirs (e.g., root vs non-root) must use separate caches.
    pub data_dir: PathBuf,
    /// Extra disk specifications (--disk, --disk-dir, --nfs), in device order, from
    /// `snapshot_key_extra_disks`. A cache hit restores the snapshot's own copy of each
    /// --disk-dir image, so a read-only --disk-dir is named by the SHA-256 of its tree
    /// (a cold boot builds the image from a private copy with that hash), not by its
    /// host path, and a read-only --disk carries the image's file identity and ctime
    /// beside its spec. Other specs are "host:guest[:ro]" as given.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_disks: Vec<String>,
    /// Read-only virtio-pmem specs (--pmem), in device order, each naming the image's
    /// pmem store entry, which is named by the image's bytes, so the key names the
    /// image's content and not its path: Firecracker reopens the recorded entry on
    /// restore and the memory snapshot holds the guest's view of it. Kept apart from extra_disks so a --pmem and a --disk with the same text
    /// get different keys.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pmem: Vec<String>,
    /// The NVIDIA driver image attached read-only after every other drive. Its
    /// content-addressed path names the driver version and the kernel build its
    /// modules were compiled against, and the snapshot holds the guest's mount of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_driver_image: Option<PathBuf>,
    /// Build identity of `gpu_driver_image` (`utils::image_disk_digest`, its SHA-256): a
    /// rebuild at the same path is a different filesystem, so it is a cache miss. Set only
    /// on the key config (launch-only configs carry None), and verified after the drive is
    /// attached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_driver_identity: Option<String>,
    /// Environment variables passed to the container.
    /// Format: "KEY=value" - affects container behavior so must be in cache key.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env_vars: Vec<String>,
    /// Volume mount specifications.
    /// Format: "host_path:guest_path[:ro]" - affects MMDS plan so must be in cache key.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub volume_mounts: Vec<String>,
    /// Whether container runs in privileged mode.
    /// Affects container capabilities and MMDS plan.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub privileged: bool,
    /// Whether fc-agent keeps ready exec sessions (`--ready-exec`). In the key because
    /// fc-agent reads it from the Plan at boot and the waiting process is in the
    /// snapshot, so a restore cannot add or remove it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ready_exec: bool,
    /// Whether to allocate a TTY for the container.
    /// Affects MMDS plan and container PTY allocation.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub tty: bool,
    /// Whether stdin is forwarded to the container.
    /// Affects MMDS plan and container stdin handling.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub interactive: bool,
    /// Non-blocking output: fc-agent drops container output when channel is full.
    /// Part of cache key because fc-agent reads this from the Plan at boot,
    /// and that value is baked into the snapshot memory.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub non_blocking_output: bool,
    /// Minimum free space on root filesystem (e.g., "10G").
    /// Affects disk size after CoW copy, so must be in cache key.
    pub rootfs_size: String,
    /// Health check URL for the VM (e.g., "http://localhost/"). Host-side only: fc-agent
    /// never sees it. It decides when the run is Healthy, which is when its startup
    /// snapshot is taken, so it is in the startup snapshot's key
    /// (`startup_snapshot_base_key`) and not in the pre-start key (`snapshot_key`). A
    /// restore monitors the check of the run that restores.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_check_url: Option<String>,
    /// User specification (uid:gid) for rootless podman inside the VM.
    /// Triggers --userns=keep-id in fc-agent. Must be in cache key because
    /// it changes how podman sets up user namespaces and storage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Published port mappings (host:guest forwarding). Only their guest side (guest port
    /// and protocol) is in the snapshot key (`snapshot_key`); a restore publishes the host
    /// side its own run asks for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub port_mappings: Vec<crate::network::PortMapping>,
    /// Ports to forward from guest localhost to host localhost.
    /// Affects fc-agent's iptables setup, must be in cache key.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub forward_localhost: Vec<u16>,
    /// How localhost images are delivered to the guest.
    /// Affects whether guest mounts overlay store, btrfs store, or runs podman load.
    pub image_mode: ImageMode,
    /// Root filesystem type ("ext4" or "btrfs").
    /// Different rootfs types produce different VM states and must not share snapshots.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rootfs_type: Option<String>,
    /// Portable FUSE volumes (--portable-volumes).
    /// Part of cache key because per-volume inode tables are baked into the
    /// snapshot at create time — a portable run must not reuse a non-portable
    /// snapshot (and vice versa).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub portable_volumes: bool,
    /// Firecracker binary path used to create this snapshot.
    /// Content-addressed (e.g., firecracker-default-76c9e1236dab.bin), so changing
    /// the binary automatically invalidates the cache. Required because snapshots
    /// created by one FC version cannot be restored by another.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub firecracker_bin: Option<PathBuf>,
    /// Guest failpoint spec (FCVM_GUEST_FAILPOINT), forwarded to fc-agent on the
    /// kernel cmdline as `fcvm_failpoint=`. The runtime boot-args string is
    /// excluded from the cache key, so this dedicated field puts the spec in the
    /// key: a snapshot whose guest booted with failpoints armed must never be
    /// restored by a normal run (and vice versa) — fuzz VMs get their own cache
    /// entries. None (the default) is skip-serialized so existing keys are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_failpoint: Option<String>,
    /// DNS override from --dns. fc-agent writes it into the guest's resolv.conf
    /// at boot, so it is baked into any snapshot taken from the VM; without this
    /// field a run with a different --dns cache-hits a snapshot answering with
    /// the old resolver and the flag is silently ignored. None (the default,
    /// mode-derived DNS) is skip-serialized so existing keys are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dns_server: Option<String>,
    /// Balloon device, from --balloon. The device is attached before boot and
    /// the saved VM state carries it. A device cannot be added to a restored
    /// VM, so a snapshot taken without the flag restores a guest with no
    /// balloon, and whether a device exists has to be in the key. So does
    /// whether it reports free pages, which a restore cannot change either
    /// (`BalloonDevice::free_page_reporting`). Its target is
    /// not: `BalloonDevice` keeps it out of the JSON, and a restore sets the
    /// caller's target on the loaded VM before the guest resumes (#1053), so
    /// runs that differ only in the target share the pre-start snapshot. The
    /// startup snapshot's name carries the target (`startup_snapshot_key`).
    /// None (the default, no device) is skip-serialized so keys without
    /// --balloon are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balloon: Option<BalloonDevice>,
    /// Queues of each drive when there are more than one: --drive-queues, or one per vCPU
    /// (`podman::default_drive_queues`). The guest sizes its block layer by them at boot and the
    /// saved device state holds them, so a restore cannot change the number. None (one queue)
    /// is skip-serialized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_queues: Option<u16>,
    /// Whether fc-agent straces the container (fc_agent_strace=1 on the kernel
    /// cmdline, from --strace-agent). Guest-visible boot behavior baked into
    /// snapshots, so part of the cache key. false is skip-serialized so
    /// existing keys are unchanged.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub agent_strace: bool,
    /// Effective extra kernel boot args (RuntimeConfig.boot_args or
    /// FCVM_BOOT_ARGS). Appended to the runtime cmdline at launch and therefore
    /// baked into the guest, so part of the cache key — a profile with
    /// different boot args must never share a snapshot with one without them.
    /// None (the default) is skip-serialized so existing keys are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_boot_args: Option<String>,
    /// The virtio devices are on PCI (Firecracker's `--enable-pci`) and not on MMIO.
    /// Firecracker restores a snapshot on the transport it was made with, whatever its
    /// arguments say, so the two transports must not share one.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pci_transport: bool,
    /// Build identity (`utils::image_disk_digest`, the SHA-256) of the attached
    /// image-delivery disk (overlay storage image or Docker archive). The disk's PATH is
    /// content-addressed by image digest and so survives rebuilds — but
    /// `podman load` randomizes overlay layer link IDs per build, so a
    /// pre-start snapshot that provisioned its container against one build
    /// fails against another ("readlink .../overlay/l/<id>: no such file or
    /// directory", 2026-08-13). Keying on the build identity turns a rebuilt
    /// disk into a snapshot cache miss. None (registry-pulled images, no
    /// attached disk) is skip-serialized so those keys are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_disk_identity: Option<String>,
    /// The image disk is a virtio-pmem device and not a virtio-blk drive
    /// (`commands::podman::image_delivery`). The two are different guest devices, so
    /// their snapshots differ. False (the default) is skip-serialized so existing keys
    /// are unchanged.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub image_disk_pmem: bool,
    /// Host-derived DNS fallback (the host's resolv.conf servers), used when
    /// --dns is absent. fc-agent writes these into the guest's resolv.conf at
    /// boot, so they are baked into any snapshot; without this field a host
    /// resolver change cache-hits a snapshot answering with the old servers
    /// (#821). Empty when --dns overrides it (the fallback is never emitted
    /// then, and hashing it would fragment keys between hosts whose guests
    /// boot identically). Empty (the default) is skip-serialized so existing
    /// keys are unchanged. The pre-start key holds neither these nor
    /// `dns_search` where a restore sets both (`restore_sets_resolvers`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub host_dns: Vec<String>,
    /// Host-derived DNS search domains (resolv.conf `search` line), forwarded
    /// as `fcvm_dns_search=` and written into the guest's resolv.conf at boot.
    /// Baked into snapshots, so part of the cache key (#821). Empty (the
    /// default) is skip-serialized so existing keys are unchanged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dns_search: Vec<String>,
    /// The resolvers and search domains the guest is given when a server of
    /// `host_dns` did not answer this launch or is out of its reach. Not in the key: a restore gives its
    /// guest the servers that answer then (`GuestBootInputs::answering`).
    #[serde(skip)]
    pub given_dns: Option<crate::network::ResolverGroup>,
    /// FUSE reader thread count (RuntimeConfig.fuse_readers or
    /// FCVM_FUSE_READERS), forwarded as `fuse_readers=`. Changes fc-agent's
    /// FUSE thread and memory shape captured in the snapshot, so part of the
    /// cache key (#821). None (the default) is skip-serialized so existing
    /// keys are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fuse_readers: Option<String>,
    /// FUSE per-operation trace rate (FCVM_FUSE_TRACE_RATE), forwarded as
    /// `fuse_trace_rate=`. Guest-visible boot behavior baked into snapshots,
    /// so part of the cache key (#821). None (the default) is skip-serialized
    /// so existing keys are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fuse_trace_rate: Option<String>,
    /// FUSE max_write cap (FCVM_FUSE_MAX_WRITE), forwarded as
    /// `fuse_max_write=`. Guest-visible boot behavior baked into snapshots,
    /// so part of the cache key (#821). None (the default) is skip-serialized
    /// so existing keys are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fuse_max_write: Option<String>,
    /// Whether the guest mounts its read-write volumes without the FUSE
    /// writeback cache (FCVM_NO_WRITEBACK_CACHE), forwarded as
    /// `no_writeback_cache=1`. Read-only volumes never get that cache, so
    /// GuestBootInputs::for_launch leaves this false for a run with no
    /// read-write volume.
    /// Guest-visible boot behavior baked into snapshots, so part of the cache
    /// key (#821). false (the default) is skip-serialized so existing keys
    /// are unchanged.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_writeback_cache: bool,
    /// The VMM that boots and snapshots the VM. A memory snapshot is in its VMM's own
    /// format, so a Cloud Hypervisor run must never restore a Firecracker snapshot or the
    /// reverse (#806). Firecracker, the default, is skip-serialized so existing keys are
    /// unchanged.
    #[serde(skip_serializing_if = "crate::hypervisor::Backend::is_firecracker")]
    pub hypervisor: crate::hypervisor::Backend,
    /// The Cloud Hypervisor binary a Cloud Hypervisor run boots and snapshots with, which
    /// is part of the key as `firecracker_bin` is for Firecracker: a snapshot is restored by
    /// the binary that wrote it. Content-addressed installs change path with every build.
    /// None (every Firecracker run) is skip-serialized so existing keys are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_hypervisor_bin: Option<PathBuf>,
    /// The host kernel release, for a kernel profile that runs KVM in its guest
    /// (`KernelProfile::guest_kvm`) and only then. Such a snapshot's vCPUs hold nested
    /// virtualization state the host kernel's KVM wrote, a difference a restore cannot
    /// reconcile (CLAUDE.md, "MAXIMUM REUSE"), so another host kernel misses the cache rather
    /// than restore it. None, every other profile, is skip-serialized so existing keys are
    /// unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_kernel: Option<String>,
    /// The CPU of an AMD host ([`crate::storage::HostCpu`]). The guest's kernel chose its
    /// mitigations for that family, so a host of another one misses the cache and boots
    /// cold. None, every other host, is skip-serialized so existing keys are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_cpu: Option<crate::storage::HostCpu>,
}

impl Default for FirecrackerConfig {
    fn default() -> Self {
        Self {
            boot_source: BootSource::default(),
            machine_config: MachineConfig::default(),
            drives: Vec::new(),
            container_image: String::new(),
            container_image_name: String::new(),
            container_cmd: None,
            network_mode: NetworkMode::default(),
            data_dir: PathBuf::new(),
            extra_disks: Vec::new(),
            pmem: Vec::new(),
            gpu_driver_image: None,
            gpu_driver_identity: None,
            env_vars: Vec::new(),
            volume_mounts: Vec::new(),
            privileged: false,
            ready_exec: false,
            tty: false,
            interactive: false,
            non_blocking_output: false,
            rootfs_size: "10G".to_string(),
            health_check_url: None,
            user: None,
            port_mappings: Vec::new(),
            forward_localhost: Vec::new(),
            image_mode: ImageMode::Overlay,
            rootfs_type: None,
            portable_volumes: false,
            firecracker_bin: None,
            guest_failpoint: None,
            dns_server: None,
            balloon: None,
            drive_queues: None,
            agent_strace: false,
            extra_boot_args: None,
            pci_transport: false,
            image_disk_identity: None,
            image_disk_pmem: false,
            host_dns: Vec::new(),
            dns_search: Vec::new(),
            given_dns: None,
            fuse_readers: None,
            fuse_trace_rate: None,
            fuse_max_write: None,
            no_writeback_cache: false,
            hypervisor: crate::hypervisor::Backend::Firecracker,
            cloud_hypervisor_bin: None,
            host_kernel: None,
            host_cpu: None,
        }
    }
}

/// A balloon device in the launch config. It serializes as `{}`, or as
/// `{"free_page_reporting":true}` for a device that reports free pages: the
/// snapshot key says that a device exists and whether it reports free pages, and
/// nothing about its target. It is written and never read back, so it has no
/// `Deserialize`: a reader would get target 0 for every device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BalloonDevice {
    /// Target in MiB a cold boot attaches the device at. Kept out of the JSON, and
    /// so out of the snapshot key.
    #[serde(skip)]
    pub target_mib: u32,
    /// Whether the device offers free page reporting (--free-page-reporting). In
    /// the JSON, and so in the snapshot key, because a restore cannot reconcile
    /// it: Firecracker takes the setting only when the device is attached before
    /// boot, and a restored device comes back with the feature bits it was saved
    /// with. A snapshot booted without it never answers a run that asks for it,
    /// nor the reverse.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub free_page_reporting: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootSource {
    /// Path to kernel image (content-addressed, SHA in filename)
    pub kernel_image_path: PathBuf,
    /// Path to initrd (content-addressed, SHA in filename)
    pub initrd_path: PathBuf,
    /// Static kernel boot arguments (without per-instance values like IP)
    pub boot_args: String,
}

impl Default for BootSource {
    fn default() -> Self {
        Self {
            kernel_image_path: PathBuf::new(),
            initrd_path: PathBuf::new(),
            boot_args: static_boot_args().to_string(),
        }
    }
}

/// Firecracker's `huge_pages` value that advises guest memory with `madvise(MADV_HUGEPAGE)`.
pub const TRANSPARENT_HUGE_PAGES: &str = "Transparent";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MachineConfig {
    pub vcpu_count: u8,
    pub mem_size_mib: u32,
    /// Guest memory backing: "2M" (hugetlbfs), [`TRANSPARENT_HUGE_PAGES`], or None (4 KiB)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub huge_pages: Option<String>,
    /// Allocate and map all guest memory before the vCPUs start. Set on a launch config
    /// only, never on the one a snapshot key is taken from.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prefault_memory: bool,
    /// Give an arm64 guest the CPU's SVE ([`guest_gets_sve`]). In the snapshot key: a restored
    /// VM keeps the CPU features it booted with.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sve: bool,
}

/// Whether a guest of this host gets SVE. KVM gives it only to a VM that asks, and software that
/// goes by the CPU's model instead of its feature list (LLVM, and so Mesa's shader compiler)
/// ends on an illegal instruction in a guest without it.
pub fn guest_gets_sve() -> bool {
    #[cfg(target_arch = "aarch64")]
    return std::arch::is_aarch64_feature_detected!("sve");
    #[cfg(not(target_arch = "aarch64"))]
    false
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Drive {
    pub drive_id: String,
    /// Path to drive image (content-addressed for rootfs)
    pub path_on_host: PathBuf,
    pub is_root_device: bool,
    pub is_read_only: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    Bridged,
    /// Default for FcNetworkMode is Rootless (safest — no root required).
    /// The CLI also defaults to Rootless (`--network rootless`).
    /// Use `.into()` to convert from `cli::args::NetworkMode`.
    #[default]
    Rootless,
    Routed,
}

impl From<crate::cli::args::NetworkMode> for NetworkMode {
    fn from(mode: crate::cli::args::NetworkMode) -> Self {
        match mode {
            crate::cli::args::NetworkMode::Bridged => NetworkMode::Bridged,
            crate::cli::args::NetworkMode::Rootless => NetworkMode::Rootless,
            crate::cli::args::NetworkMode::Routed => NetworkMode::Routed,
        }
    }
}

/// How localhost container images are delivered to the guest VM.
/// Part of snapshot cache key — different modes produce different VM states.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ImageMode {
    /// Pre-built overlay storage image as additionalImageStore (read-only, instant)
    #[default]
    Overlay,
    /// Pre-built btrfs storage image with real subvolumes as graphroot (read-write, instant)
    Btrfs,
    /// Docker archive loaded via podman at boot (slow, works with any driver)
    Archive,
}

impl std::fmt::Display for ImageMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImageMode::Overlay => write!(f, "overlay"),
            ImageMode::Btrfs => write!(f, "btrfs"),
            ImageMode::Archive => write!(f, "archive"),
        }
    }
}

/// The kernel command line a launch passes: the static (keyed) arguments, then the
/// per-instance ones. With the PCI transport on, `pci=off` is left out, because it
/// stops an x86 guest from probing the bus the passthrough devices sit on.
/// Firecracker adds `pci=off` itself when its PCI transport is off, so leaving the
/// static arguments as they are keeps every existing snapshot key.
/// With it on the NIC is a PCI device, which udev renames to enp0s<slot>. fc-agent and fcvm
/// configure "eth0", so the guest keeps the kernel's name. That is added here and not in a
/// kernel profile, because a restored clone's relaunch after a guest reboot takes no
/// arguments from its profile.
pub fn launch_boot_args(static_args: &str, runtime_args: &str, pci_transport: bool) -> String {
    static_args
        .split_whitespace()
        .chain(runtime_args.split_whitespace())
        .filter(|arg| !(pci_transport && *arg == "pci=off"))
        .chain(pci_transport.then_some("net.ifnames=0"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Static boot arguments that affect cached VM state.
/// Does NOT include per-instance values like IP addresses.
/// Architecture-specific because reboot method differs (ARM64=k, x86=t).
pub fn static_boot_args() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        // Triple-fault - only reliable method on x86 Firecracker
        "console=ttyS0 reboot=t panic=1 pci=off random.trust_cpu=1 systemd.log_color=no root=/dev/vda rw"
    } else {
        // Keyboard controller - works on ARM64 via PSCI
        "console=ttyS0 reboot=k panic=1 pci=off random.trust_cpu=1 systemd.log_color=no root=/dev/vda rw"
    }
}

/// A read-only `HOST:GUEST:ro` map as the pre-start key holds it, `:GUEST:ro`, or `None` for
/// a read-write map or a spec that is not a map (both stay in the key as given).
fn read_only_map_guest_side(spec: &str) -> Option<String> {
    match spec.split(':').collect::<Vec<_>>().as_slice() {
        [_, guest, "ro"] => Some(format!(":{guest}:ro")),
        _ => None,
    }
}

/// Whether a `KEY=value` env entry is one a restore sets for itself, and so no part
/// of the snapshot key: `HOST_IPV6`, the host identity address fc-agent adds to lo.
fn is_restore_set_env(entry: &str) -> bool {
    entry.split_once('=').map_or(entry, |(key, _)| key) == "HOST_IPV6"
}

impl FirecrackerConfig {
    /// The pre-start snapshot's key: the config without what only matters once the
    /// container has started. That is the health-check URL, which decides when a run is
    /// Healthy and so when its startup snapshot is taken. The pre-start snapshot is taken
    /// before the container starts, and a restore of it monitors the restoring run's own
    /// check, so runs and prepares that differ only in the URL share it (#953).
    ///
    /// Nor does it hold a read-only map's host path, only its guest path and mode: a restore
    /// serves each read-only map from the restoring run's own directory (`snapshot run --map`),
    /// so runs that map one guest path read-only from different host directories share the
    /// pre-start snapshot (#2239). The startup snapshot keeps the host path, because its
    /// container already read the map's files. A read-write map keeps its host path in both:
    /// a restore cannot move it.
    ///
    /// Nor the host's name servers and search domains where a restore gives the guest its
    /// own host's: a snapshot made in one region is found in another. The startup snapshot
    /// keeps them, because its container already ran with them.
    pub fn snapshot_key(&self) -> String {
        let mut pre_start = self.keyed().into_owned();
        pre_start.health_check_url = None;
        if self.restore_sets_resolvers() {
            // Named, not emptied: a host with no name server at all is given none by a
            // restore, and so must not find this snapshot.
            pre_start.host_dns = vec!["set by the restore".to_string()];
            pre_start.dns_search = Vec::new();
        }
        for map in &mut pre_start.volume_mounts {
            if let Some(guest_side) = read_only_map_guest_side(map) {
                *map = guest_side;
            }
        }
        pre_start.key_of()
    }

    /// Whether a restore on this host sets the guest's name servers and search domains, so
    /// that a snapshot's own do not matter (`commands::snapshot::restore_resolvers`). It does
    /// wherever the host names a server the mode can give: for a routed guest an IPv6 one,
    /// or the AWS VPC resolver where the host's search domain names a VPC
    /// (`GuestBootInputs::for_launch` leaves a routed guest without an IPv6 server no other).
    fn restore_sets_resolvers(&self) -> bool {
        let routed_server = || {
            self.host_dns
                .iter()
                .any(|s| s.parse::<std::net::Ipv6Addr>().is_ok())
                || !self.dns_search.is_empty()
        };
        !self.host_dns.is_empty()
            && (!matches!(self.network_mode, NetworkMode::Routed) || routed_server())
    }

    /// The base of the startup snapshot's name (`startup_snapshot_key`): the whole config,
    /// health-check URL and resolvers included. With neither it equals `snapshot_key()`, and
    /// with either it is the key both snapshots had before that left the pre-start key, so every
    /// startup snapshot, and every `podman prepare` content key, keeps its name.
    pub fn startup_snapshot_base_key(&self) -> String {
        self.keyed().key_of()
    }

    /// Hash the JSON of a config already in its keyed form.
    fn key_of(&self) -> String {
        use crate::setup::rootfs::compute_sha256;
        // SnapshotConfig generation IDs are required as of schema 2. Include the
        // schema in the cache key so an old cache directory cannot become a
        // permanent parse miss that also blocks creation at the same tag.
        const SNAPSHOT_SCHEMA_VERSION: u32 = 2;
        // The protocols of the fc-agent that a boot captures, so a snapshot this fcvm would
        // refuse to restore is a cache miss and is made again.
        let protocols = crate::guest_protocols::ours();
        let json = serde_json::to_string(&(SNAPSHOT_SCHEMA_VERSION, protocols, self))
            .expect("FirecrackerConfig serialization failed");
        compute_sha256(json.as_bytes())[..12].to_string()
    }

    /// The config as the snapshot key sees it: each published port's guest side only, once
    /// and in order. The guest sees nothing of a mapping but its guest port and protocol
    /// (fc-agent DNATs each published TCP port to its loopback), and a restore publishes
    /// the host address and port its own run asks for (`clone_port_mappings` in
    /// `commands/snapshot.rs`). With the host side in the key, VMs that differ only in the
    /// host port they publish on, as every slot of a fleet host does, each cold-booted and
    /// kept a snapshot of their own.
    ///
    /// The env holds no `HOST_IPV6`: a restore gives the guest its own run's host
    /// identity address (`commands::common::RestoreIdentity`), so runs on different
    /// hosts share one snapshot.
    fn keyed(&self) -> std::borrow::Cow<'_, Self> {
        if self.port_mappings.is_empty() && !self.env_vars.iter().any(|e| is_restore_set_env(e)) {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut keyed = self.clone();
        keyed.env_vars.retain(|entry| !is_restore_set_env(entry));
        let mut guest: Vec<crate::network::PortMapping> = self
            .port_mappings
            .iter()
            .map(|m| crate::network::PortMapping {
                host_ip: None,
                host_port: 0,
                guest_port: m.guest_port,
                proto: m.proto,
                // The guest sets a loopback-client port up differently.
                loopback_client: m.loopback_client,
            })
            .collect();
        guest.sort_by_key(|m| (m.guest_port, m.proto.to_string(), m.loopback_client));
        guest.dedup();
        keyed.port_mappings = guest;
        std::borrow::Cow::Owned(keyed)
    }

    /// This config with its virtio devices on PCI, or not.
    pub fn on_pci(mut self, pci_transport: bool) -> Self {
        self.pci_transport = pci_transport;
        self
    }

    /// This config with its image disk attached as virtio-pmem, or as a drive.
    pub fn with_pmem_image_disk(mut self, pmem: bool) -> Self {
        self.image_disk_pmem = pmem;
        self
    }

    /// Return a copy of this config with the rootfs path replaced.
    ///
    /// This is used when launching a VM: the snapshot key is computed using the
    /// content-addressed base rootfs path, but the actual launch uses a
    /// per-instance CoW copy path.
    pub fn with_rootfs_path(&self, new_rootfs_path: PathBuf) -> Self {
        let mut config = self.clone();
        for drive in &mut config.drives {
            if drive.is_root_device {
                drive.path_on_host = new_rootfs_path.clone();
            }
        }
        config
    }

    /// Apply this config to a Firecracker client.
    ///
    /// `runtime_boot_args` contains per-instance values (IPs, strace, etc.)
    /// that don't affect cache but are needed for launch.
    ///
    /// `track_dirty_pages`: enable KVM dirty page tracking for diff snapshots.
    /// Should be true when a diff snapshot of this VM may follow, and false when
    /// snapshots are disabled or the VM takes one full snapshot and ends (avoids
    /// splitting 2MB Stage 2 block mappings to 4K).
    ///
    /// `pci_transport`: Firecracker was started with its PCI transport on.
    /// `drive_queue`: where the started binary serves a drive's queue.
    /// `drive_discard`: the started binary takes a drive's `discard`.
    pub async fn apply(
        &self,
        client: &super::api::FirecrackerClient,
        runtime_boot_args: &str,
        track_dirty_pages: bool,
        pci_transport: bool,
        drive_queue: super::api::DriveQueue,
        drive_discard: bool,
    ) -> Result<()> {
        let full_boot_args = launch_boot_args(
            &self.boot_source.boot_args,
            runtime_boot_args,
            pci_transport,
        );

        // Set boot source
        client
            .set_boot_source(super::api::BootSource {
                kernel_image_path: self.boot_source.kernel_image_path.display().to_string(),
                initrd_path: Some(self.boot_source.initrd_path.display().to_string()),
                boot_args: Some(full_boot_args),
            })
            .await?;

        // Set machine config
        // Dirty page tracking enables diff snapshots but has a cost with hugepages:
        // KVM splits 2MB Stage 2 block mappings to 4K for per-page tracking.
        // Only enable when a diff snapshot of this VM may follow.
        client
            .set_machine_config(super::api::MachineConfig {
                vcpu_count: self.machine_config.vcpu_count,
                mem_size_mib: self.machine_config.mem_size_mib,
                smt: Some(false),
                cpu_template: None,
                track_dirty_pages: Some(track_dirty_pages),
                huge_pages: self.machine_config.huge_pages.clone(),
                prefault_memory: self.machine_config.prefault_memory.then_some(true),
            })
            .await?;

        if self.machine_config.sve {
            client.enable_sve().await?;
        }

        // Add drives
        for drive in &self.drives {
            client
                .add_drive(
                    &drive.drive_id,
                    super::api::Drive::new(
                        drive.drive_id.clone(),
                        drive.path_on_host.display().to_string(),
                        drive.is_root_device,
                        drive.is_read_only,
                        drive_queue,
                        drive_discard,
                    ),
                )
                .await?;
        }

        Ok(())
    }

    /// Serialize to JSON string (for debugging/logging).
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("FirecrackerConfig serialization failed")
    }

    /// Build the MMDS container-plan JSON.
    ///
    /// User-input fields come from `self` (part of snapshot key).
    /// Runtime parameters are values that legitimately differ between launches
    /// using the same snapshot (network config, resolved proxies, timestamps).
    pub fn to_mmds_json(&self, runtime: MmdsRuntime) -> serde_json::Value {
        // Parse env vars from "KEY=value" format to HashMap
        let env: std::collections::HashMap<&str, &str> = self
            .env_vars
            .iter()
            .map(|e| {
                let parts: Vec<&str> = e.splitn(2, '=').collect();
                (parts[0], parts.get(1).copied().unwrap_or(""))
            })
            .collect();
        let mut seen_guest_ports = std::collections::HashSet::new();
        let published_guest_ports = self
            .port_mappings
            .iter()
            .filter(|mapping| matches!(mapping.proto, crate::network::Protocol::Tcp))
            .filter(|mapping| seen_guest_ports.insert(mapping.guest_port))
            .map(|mapping| mapping.guest_port.to_string())
            .collect::<Vec<_>>();

        let loopback_client_guest_ports = self
            .port_mappings
            .iter()
            .filter(|mapping| mapping.loopback_client)
            .map(|mapping| mapping.guest_port)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|port| port.to_string())
            .collect::<Vec<_>>();

        let mut document = serde_json::json!({
            "latest": {
                "container-plan": {
                    "image": self.container_image_name,
                    "env": env,
                    "cmd": self.container_cmd,
                    "volumes": runtime.volumes,
                    "extra_disks": runtime.extra_disks,
                    "nfs_mounts": runtime.nfs_mounts,
                    "pmem_mounts": runtime.pmem_mounts,
                    "image_device": runtime.image_device,
                    "image_mode": runtime.image_device.as_ref().map(|_| self.image_mode.to_string()),
                    "gpu_driver": runtime.gpu_driver_device.as_ref().map(|device| serde_json::json!({ "device": device })),
                    "await_gpu_restore": runtime.await_gpu_restore,
                    "privileged": self.privileged,
                    "ready_exec": self.ready_exec,
                    "user": self.user.as_deref(),
                    "subuid_start": runtime.subuid_start,
                    "subuid_count": runtime.subuid_count,
                    "subgid_start": runtime.subgid_start,
                    "subgid_count": runtime.subgid_count,
                    "non_blocking_output": self.non_blocking_output,
                    "forward_localhost": self.forward_localhost.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
                    // Guest ports reachable from the host. fc-agent DNATs each to
                    // 127.0.0.1 so a service that binds guest loopback ONLY is still
                    // reachable through --publish. Chromium's CDP is the motivating
                    // case: it ignores --remote-debugging-address and binds
                    // 127.0.0.1:9222 regardless, so without this the only way in was a
                    // userspace relay inside the guest.
                    "published_guest_ports": published_guest_ports,
                    // Of those, the ports whose clients reach the service as loopback
                    // clients: fc-agent also SNATs them to 127.0.0.1 (#1034).
                    "loopback_client_guest_ports": loopback_client_guest_ports,
                    "egress_proxy": matches!(self.network_mode, NetworkMode::Rootless),
                    "interactive": self.interactive,
                    "tty": self.tty,
                    "http_proxy": runtime.http_proxy,
                    "https_proxy": runtime.https_proxy,
                    "no_proxy": runtime.no_proxy,
                    "ntp_servers": runtime.ntp_servers,
                    "transparent_hugepage": runtime.transparent_hugepage,
                    "guest_mtu": runtime.guest_mtu,
                    "gateway_through_egress_proxy": runtime.gateway_through_egress_proxy,
                    "guest_tcp_direct": runtime.guest_tcp_direct,
                },
            }
        });
        for (key, value) in crate::utils::host_clock_fields(runtime.host_clock) {
            document["latest"][key] = serde_json::Value::String(value);
        }
        document
    }
}

/// Runtime-only MMDS parameters that differ between launches using the same snapshot.
/// These are NOT part of the cache key.
pub struct MmdsRuntime {
    /// Volume mount details with assigned vsock ports
    pub volumes: Vec<serde_json::Value>,
    /// Extra disk device assignments (e.g., /dev/vdb)
    pub extra_disks: Vec<serde_json::Value>,
    /// NFS mount details with host IP
    pub nfs_mounts: Vec<serde_json::Value>,
    /// virtio-pmem mounts ({device: /dev/pmemN, mount_path})
    pub pmem_mounts: Vec<serde_json::Value>,
    /// Device path for localhost image (e.g., "/dev/vdb"), used by all image modes
    pub image_device: Option<String>,
    /// Device path of the NVIDIA driver image (`gpu_driver_image`), if attached
    pub gpu_driver_device: Option<String>,
    /// The run's GPUs are attached by the restore of its pre-start snapshot (--gpu),
    /// so this VM must not launch the container unless it is that restore. Not keyed:
    /// fc-agent reads it only before the cache handshake, which a restore is past.
    pub await_gpu_restore: bool,
    /// Resolved HTTP proxy URL (IP, not hostname)
    pub http_proxy: Option<String>,
    /// Resolved HTTPS proxy URL
    pub https_proxy: Option<String>,
    /// NO_PROXY value from environment
    pub no_proxy: Option<String>,
    /// Host user's subordinate UID range start (from /etc/subuid)
    pub subuid_start: Option<u64>,
    /// Host user's subordinate UID range count
    pub subuid_count: Option<u64>,
    /// Host user's subordinate GID range start (from /etc/subgid)
    pub subgid_start: Option<u64>,
    /// Host user's subordinate GID range count
    pub subgid_count: Option<u64>,
    /// The host clock when the plan was built, as time since the Unix epoch
    /// (`utils::host_clock_fields`). The guest does not step to it at boot: it is
    /// stale by the time the guest reads it, so fc-agent reads the boot-plan vsock
    /// listener's stamp instead (`bootplan::sync_clock_from_host`).
    pub host_clock: std::time::Duration,
    /// The host's NTP servers, already resolved to addresses, for the guest's chronyd.
    ///
    /// Resolved host-side for the same reason proxies are: the guest writes them
    /// into chrony.conf as `server <addr>` directives, and shipping addresses
    /// means the guest needs no DNS of its own to end up with real sources.
    pub ntp_servers: Vec<String>,
    /// The guest's transparent huge page mode (`--guest-thp`), or none for the
    /// kernel's own. Not keyed: every restore sends its own (fc-agent `thp`).
    pub transparent_hugepage: Option<String>,
    /// The MTU fc-agent sets on eth0 before the container starts
    /// (`NetworkConfig::guest_mtu`), or none to keep the guest's own.
    pub guest_mtu: Option<u32>,
    /// Whether fc-agent sends guest TCP to the gateway through the egress proxy
    /// (`NetworkConfig::gateway_through_egress_proxy`).
    pub gateway_through_egress_proxy: bool,
    /// Whether the guest redirects none of its TCP (`NetworkConfig::guest_tcp_direct`).
    pub guest_tcp_direct: bool,
}

#[cfg(test)]
mod tests {
    /// A profile with KVM in its guest keys its snapshots by host kernel, so another kernel
    /// misses the cache instead of restoring state it cannot; every other key is unchanged.
    #[test]
    fn the_snapshot_key_carries_the_host_kernel_only_when_set() {
        let plain = super::FirecrackerConfig::default();
        let mut nested = plain.clone();
        nested.host_kernel = Some("example-kernel-a".to_string());
        let mut other = plain.clone();
        other.host_kernel = Some("example-kernel-b".to_string());
        assert_ne!(plain.snapshot_key(), nested.snapshot_key());
        assert_ne!(nested.snapshot_key(), other.snapshot_key());
        assert_ne!(
            nested.startup_snapshot_base_key(),
            other.startup_snapshot_base_key()
        );
        assert!(!serde_json::to_string(&plain)
            .unwrap()
            .contains("host_kernel"));
    }

    use super::*;

    /// An AMD host of another family misses the snapshot cache; other hosts' keys are
    /// unchanged (#3263).
    #[test]
    fn the_snapshot_key_carries_an_amd_hosts_cpu_family() {
        let plain = FirecrackerConfig::default();
        let of = |family| {
            let mut config = plain.clone();
            config.host_cpu = Some(crate::storage::HostCpu {
                vendor: "AuthenticAMD".to_string(),
                family,
            });
            config
        };
        assert_ne!(plain.snapshot_key(), of(0x19).snapshot_key());
        assert_ne!(of(0x19).snapshot_key(), of(0x1a).snapshot_key());
        assert_ne!(
            of(0x19).startup_snapshot_base_key(),
            of(0x1a).startup_snapshot_base_key()
        );
        assert!(!serde_json::to_string(&plain).unwrap().contains("host_cpu"));
    }

    /// A guest booted with the PCI transport on must not get `pci=off`: on x86 it stops
    /// the kernel probing the bus, so a passed-through GPU is never enumerated. Without
    /// the transport the command line is the static and runtime arguments, unchanged.
    #[test]
    fn a_pci_transport_launch_leaves_out_pci_off() {
        let pci = launch_boot_args(static_boot_args(), "fuse_readers=8", true);
        assert!(
            !pci.split_whitespace().any(|arg| arg == "pci=off"),
            "pci=off reaches a guest whose devices are on PCI: {pci}"
        );
        assert!(pci.contains("fuse_readers=8"), "{pci}");
        assert!(
            pci.split_whitespace().any(|arg| arg == "net.ifnames=0"),
            "udev renames eth0, which fc-agent and fcvm configure: {pci}"
        );

        let mmio = launch_boot_args(static_boot_args(), "fuse_readers=8", false);
        assert_eq!(mmio, format!("{} fuse_readers=8", static_boot_args()));
        assert_eq!(
            launch_boot_args(static_boot_args(), "", false),
            static_boot_args()
        );
    }

    /// Helper to create a default test config with optional overrides
    fn test_mmds_runtime() -> MmdsRuntime {
        MmdsRuntime {
            volumes: vec![],
            extra_disks: vec![],
            nfs_mounts: vec![],
            pmem_mounts: vec![],
            image_device: None,
            gpu_driver_device: None,
            await_gpu_restore: false,
            http_proxy: None,
            https_proxy: None,
            no_proxy: None,
            subuid_start: None,
            subuid_count: None,
            subgid_start: None,
            subgid_count: None,
            host_clock: std::time::Duration::ZERO,
            transparent_hugepage: None,
            guest_mtu: None,
            gateway_through_egress_proxy: false,
            guest_tcp_direct: false,
            ntp_servers: vec![],
        }
    }

    fn test_config() -> FirecrackerConfig {
        FirecrackerConfig {
            boot_source: BootSource {
                kernel_image_path: "/mnt/fcvm-btrfs/kernels/vmlinux-abc123.bin".into(),
                initrd_path: "/mnt/fcvm-btrfs/initrd/fc-agent-def456.initrd".into(),
                // Fixed boot args (not the arch-dependent static default, which uses
                // reboot=t on x86 vs reboot=k on ARM64) so the golden snapshot_key below
                // is identical on x86_64 and aarch64.
                boot_args: "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda rw".to_string(),
            },
            machine_config: MachineConfig {
                vcpu_count: 2,
                mem_size_mib: 2048,
                ..Default::default()
            },
            drives: vec![Drive {
                drive_id: "rootfs".to_string(),
                path_on_host: "/mnt/fcvm-btrfs/rootfs/layer2-789abc.raw".into(),
                is_root_device: true,
                is_read_only: false,
            }],
            container_image: "nginx:alpine".to_string(),
            container_image_name: "nginx:alpine".to_string(),
            network_mode: NetworkMode::Bridged,
            data_dir: "/mnt/fcvm-btrfs".into(),
            ..Default::default()
        }
    }

    /// The devices of a snapshot stay on the transport it was made with, so a VM asked to
    /// run on the other one must not restore it.
    #[test]
    fn the_transport_is_part_of_the_snapshot_key() {
        let mut pci = test_config();
        pci.pci_transport = true;
        assert_ne!(pci.snapshot_key(), test_config().snapshot_key());
    }

    #[test]
    fn test_snapshot_key_deterministic() {
        let config1 = test_config();
        let config2 = test_config();
        assert_eq!(config1.snapshot_key(), config2.snapshot_key());
    }

    /// Byte-identity guard (#632 P0). `snapshot_key()` hashes the serialized JSON of
    /// `FirecrackerConfig`, so ANY change to this struct's serialization — a renamed or
    /// reordered field, or a new field that isn't `skip`/`skip_serializing_if` for its
    /// default — changes the key and silently invalidates every cached snapshot. This
    /// pins the key of a known config so such a change fails loudly. If you intend to
    /// change the schema (e.g. add a backend dimension to the cache key), update this
    /// hash deliberately and document the cache invalidation.
    #[test]
    fn test_snapshot_key_golden() {
        assert_eq!(test_config().snapshot_key(), "188325b2260e");
        // A guest without SVE keeps its snapshots, and one with it does not restore them.
        let mut sve = test_config();
        sve.machine_config.sve = true;
        assert_ne!(sve.snapshot_key(), test_config().snapshot_key());
    }

    /// A memory snapshot is in its VMM's own format, so a Cloud Hypervisor run and a
    /// Firecracker run of the same command get different keys. Firecracker's key is the
    /// one it had before the field (the golden key above).
    #[test]
    fn the_snapshot_key_names_the_hypervisor_when_it_is_not_firecracker() {
        let firecracker = test_config();
        let mut cloud_hypervisor = test_config();
        cloud_hypervisor.hypervisor = crate::hypervisor::Backend::CloudHypervisor;
        assert_ne!(firecracker.snapshot_key(), cloud_hypervisor.snapshot_key());
        assert!(!serde_json::to_string(&firecracker)
            .unwrap()
            .contains("hypervisor"));
        // A different Cloud Hypervisor build writes its own snapshots.
        cloud_hypervisor.cloud_hypervisor_bin = Some(PathBuf::from(
            "/mnt/fcvm-btrfs/cloud-hypervisor/cloud-hypervisor-aaaa.bin",
        ));
        let mut rebuilt = cloud_hypervisor.clone();
        rebuilt.cloud_hypervisor_bin = Some(PathBuf::from(
            "/mnt/fcvm-btrfs/cloud-hypervisor/cloud-hypervisor-bbbb.bin",
        ));
        assert_ne!(cloud_hypervisor.snapshot_key(), rebuilt.snapshot_key());
    }

    /// The key hashes this JSON. A config with no balloon has no `balloon` member,
    /// so its key is the one it had before the field existed. A config with one says
    /// that the device exists and not its target: the target is set on a restored VM,
    /// so runs at different targets share the pre-start snapshot (#1053).
    #[test]
    fn the_key_json_names_a_balloon_device_without_its_target() {
        let json = |balloon: Option<BalloonDevice>| {
            let mut config = test_config();
            config.balloon = balloon;
            serde_json::to_value(&config).unwrap()
        };
        assert_eq!(json(None).get("balloon"), None);
        for target_mib in [0, 512] {
            assert_eq!(
                json(Some(BalloonDevice {
                    target_mib,
                    free_page_reporting: false,
                }))
                .get("balloon"),
                Some(&serde_json::json!({})),
                "a balloon device at {target_mib} MiB"
            );
        }
    }

    /// The launch config is the key config with the VM's own rootfs path, and the
    /// cold boot attaches the device at the target it carries.
    #[test]
    fn the_launch_copy_of_a_key_config_keeps_the_balloon_target() {
        let device = BalloonDevice {
            target_mib: 512,
            free_page_reporting: true,
        };
        let mut config = test_config();
        config.balloon = Some(device);
        let launch = config.with_rootfs_path("/vm/rootfs.raw".into());
        assert_eq!(launch.balloon, Some(device));
    }

    /// Free page reporting is part of the key. A restored VM keeps the setting its
    /// device was booted with and no call changes it, so a snapshot booted without
    /// it must not answer a run that asks for it, nor the reverse. A device with
    /// reporting off serializes as `{}`.
    #[test]
    fn the_key_says_whether_the_balloon_reports_free_pages() {
        let config = |free_page_reporting: bool| {
            let mut config = test_config();
            config.balloon = Some(BalloonDevice {
                target_mib: 0,
                free_page_reporting,
            });
            config
        };
        assert_ne!(
            config(true).snapshot_key(),
            config(false).snapshot_key(),
            "a snapshot booted without free page reporting must not serve a run that asks for it"
        );
        let balloon = |free_page_reporting: bool| {
            serde_json::to_value(config(free_page_reporting))
                .unwrap()
                .get("balloon")
                .cloned()
        };
        assert_eq!(balloon(false), Some(serde_json::json!({})));
        assert_eq!(
            balloon(true),
            Some(serde_json::json!({"free_page_reporting": true}))
        );
    }

    /// A restored drive has the queues it was booted with, so a run that asks for another number
    /// must not be served by that snapshot. One queue is what every key before the option meant,
    /// and leaves it as it was.
    #[test]
    fn the_key_names_the_drive_queues_when_there_are_several() {
        let config = |drive_queues| {
            let mut config = test_config();
            config.drive_queues = drive_queues;
            config
        };
        assert_ne!(config(None).snapshot_key(), config(Some(8)).snapshot_key());
        assert_ne!(
            config(Some(4)).snapshot_key(),
            config(Some(8)).snapshot_key()
        );
        let json = serde_json::to_value(config(None)).unwrap();
        assert_eq!(json.get("drive_queues"), None);
    }

    /// A pmem device is recorded in the snapshot, so --pmem is part of the key, and
    /// a --pmem spec does not collide with a --disk of the same text.
    #[test]
    fn test_snapshot_key_changes_with_pmem() {
        let none = test_config();
        let mut pmem = test_config();
        pmem.pmem = vec!["/images/cache.ext4:/mnt/cache:ro".to_string()];
        let mut other = test_config();
        other.pmem = vec!["/images/other.ext4:/mnt/cache:ro".to_string()];
        let mut disk = test_config();
        disk.extra_disks = vec!["/images/cache.ext4:/mnt/cache:ro".to_string()];
        assert_ne!(none.snapshot_key(), pmem.snapshot_key());
        assert_ne!(pmem.snapshot_key(), other.snapshot_key());
        assert_ne!(pmem.snapshot_key(), disk.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_config() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.network_mode = NetworkMode::Rootless;
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_cmd() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.container_cmd = Some(vec!["true".to_string()]);
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_extra_disks() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.extra_disks = vec!["/tmp/data:/mydata:ro".to_string()];
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn the_driver_image_keys_only_the_profiles_that_have_one() {
        // A profile without a driver image keeps the key it had before the field
        // existed: the field is omitted, not serialized as null.
        let plain = test_config();
        assert!(!serde_json::to_string(&plain)
            .unwrap()
            .contains("gpu_driver_image"));
        let mut gpu = test_config();
        gpu.gpu_driver_image = Some(PathBuf::from("/assets/nvidia/driver-a.img"));
        assert_ne!(plain.snapshot_key(), gpu.snapshot_key());
        let mut other = test_config();
        other.gpu_driver_image = Some(PathBuf::from("/assets/nvidia/driver-b.img"));
        assert_ne!(gpu.snapshot_key(), other.snapshot_key());
        // A rebuild at the same path is a different filesystem: a different key.
        let mut rebuilt = gpu.clone();
        gpu.gpu_driver_identity = Some("1841:1107296256:1765574672.000000000".to_string());
        rebuilt.gpu_driver_identity = Some("2007:1107296256:1765581300.000000000".to_string());
        assert_ne!(gpu.snapshot_key(), rebuilt.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_env_vars() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.env_vars = vec!["MY_VAR=test_value".to_string()];
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    /// HOST_IPV6 names the host a VM runs on, and a restore gives the guest its own
    /// run's (`RestoreIdentity`), so runs that differ only in it, as runs of one
    /// snapshot on different hosts do, share the snapshot.
    #[test]
    fn test_snapshot_key_ignores_host_ipv6() {
        let with = |env: &[&str]| {
            let mut config = test_config();
            config.env_vars = env.iter().map(|e| e.to_string()).collect();
            config.snapshot_key()
        };
        let prepare = with(&["MY_VAR=x", "HOST_IPV6=2001:db8:a::1"]);
        assert_eq!(prepare, with(&["MY_VAR=x", "HOST_IPV6=2001:db8:b::1"]));
        assert_eq!(prepare, with(&["MY_VAR=x"]));
        assert_ne!(prepare, with(&["MY_VAR=y", "HOST_IPV6=2001:db8:a::1"]));
    }

    #[test]
    fn test_snapshot_key_changes_with_volumes() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.volume_mounts = vec!["/tmp/data:/data:ro".to_string()];
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    /// A read-only map's host path is in no pre-start key: a restore serves each read-only map
    /// from the restoring run's own directory (`snapshot run --map`), so runs that map the same
    /// guest path read-only from different host directories, as every `make` run does with its
    /// own test-config directory, share the pre-start snapshot (#2239). The startup snapshot
    /// keeps the host path: its container already read the map's files. A read-write map stays
    /// keyed by its host path, since a restore cannot move it, and so do its mode and guest path.
    #[test]
    fn a_read_only_maps_host_path_is_in_no_pre_start_key() {
        let with = |maps: &[&str]| {
            let mut config = test_config();
            config.volume_mounts = maps.iter().map(|m| m.to_string()).collect();
            config
        };
        let a = with(&["/run/a/cfg:/root/.config/fcvm:ro", "/data:/data"]);
        let b = with(&["/run/b/cfg:/root/.config/fcvm:ro", "/data:/data"]);
        assert_eq!(a.snapshot_key(), b.snapshot_key());
        assert_ne!(a.startup_snapshot_base_key(), b.startup_snapshot_base_key());
        for other in [
            with(&["/run/a/cfg:/root/.config/fcvm:ro", "/elsewhere:/data"]),
            with(&["/run/a/cfg:/root/.config/fcvm", "/data:/data"]),
            with(&["/run/a/cfg:/root/.config/other:ro", "/data:/data"]),
            with(&["/data:/data", "/run/a/cfg:/root/.config/fcvm:ro"]),
            with(&["/data:/data"]),
        ] {
            assert_ne!(
                a.snapshot_key(),
                other.snapshot_key(),
                "{:?}",
                other.volume_mounts
            );
        }
    }

    #[test]
    fn test_snapshot_key_changes_with_privileged() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.privileged = true;
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    /// `--ready-exec` is part of the key and reaches fc-agent in the Plan.
    #[test]
    fn the_ready_exec_mode_is_keyed_and_told_to_the_guest() {
        let off = test_config();
        let mut on = test_config();
        on.ready_exec = true;
        assert_ne!(off.snapshot_key(), on.snapshot_key());
        for config in [off, on] {
            let plan = config.to_mmds_json(test_mmds_runtime());
            assert_eq!(
                plan.pointer("/latest/container-plan/ready_exec"),
                Some(&serde_json::json!(config.ready_exec))
            );
        }
    }

    /// Guest failpoints ride the kernel cmdline and are baked into the snapshot,
    /// so a run with FCVM_GUEST_FAILPOINT set must compute a different key —
    /// fuzz VMs never pollute (or reuse) normal snapshot caches.
    #[test]
    fn test_snapshot_key_changes_with_guest_failpoint() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.guest_failpoint = Some("exec.post_accept_pre_read:sleep:100".to_string());
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    /// Write `bytes` at `path` with a modification time `secs` and a fractional second,
    /// as a file built on this host has. A rebuild is written later, so it passes a
    /// later `secs`.
    fn image_file(path: &std::path::Path, bytes: &[u8], secs: u64) {
        std::fs::write(path, bytes).unwrap();
        let mtime = std::time::UNIX_EPOCH + std::time::Duration::new(secs, 123_456_789);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    /// Replace `path` the way `tar -x` restores it from the fleet store archive
    /// (fleet/ami/host/store.sh): the same bytes in a new inode, with the modification
    /// time cut to whole seconds (GNU tar's default format keeps no fraction).
    fn restore_like_tar(path: &std::path::Path) {
        use std::os::unix::fs::MetadataExt;
        let before = std::fs::metadata(path).unwrap();
        let copy = path.with_extension("tar-extract");
        std::fs::write(&copy, std::fs::read(path).unwrap()).unwrap();
        let whole = std::time::UNIX_EPOCH + std::time::Duration::from_secs(before.mtime() as u64);
        std::fs::File::options()
            .write(true)
            .open(&copy)
            .unwrap()
            .set_modified(whole)
            .unwrap();
        std::fs::rename(&copy, path).unwrap();
        let after = std::fs::metadata(path).unwrap();
        assert_ne!(
            after.ino(),
            before.ino(),
            "the restore must make a new inode"
        );
        assert_ne!(
            after.mtime_nsec(),
            before.mtime_nsec(),
            "the restore must drop the fraction"
        );
    }

    /// Issue #1219: the fleet host's store is restored from a tar archive of the AMI
    /// build's store, so every file gets a new inode and loses the fraction of its
    /// modification time. The NVIDIA driver image's identity and the overlay storage
    /// image's identity are in the key; if either is the file's inode and mtime, the
    /// host's first GPU VM misses the pre-start snapshot the build warmed and boots
    /// cold. Restoring the same bytes must leave the key as it was, and different
    /// bytes at the same path (a rebuild) must still change it.
    #[test]
    fn a_store_restored_from_tar_keeps_its_snapshot_key() {
        let dir = tempfile::tempdir().unwrap();
        let driver = dir.path().join("nvidia-gpu.img");
        let overlay = dir.path().join("abc123.storage-v2.img");
        image_file(&driver, b"driver build one", 1_765_574_672);
        image_file(&overlay, b"overlay build one", 1_765_574_672);
        let key = || {
            let mut config = test_config();
            let image = crate::commands::common::GpuDriverImage::at(driver.clone()).unwrap();
            config.gpu_driver_image = Some(image.path);
            config.gpu_driver_identity = Some(image.identity);
            config.image_disk_identity = Some(crate::utils::image_disk_digest(&overlay).unwrap());
            config.snapshot_key()
        };
        let warmed = key();

        restore_like_tar(&driver);
        restore_like_tar(&overlay);
        assert_eq!(
            key(),
            warmed,
            "the restored store misses the warmed snapshot"
        );

        image_file(&overlay, b"overlay build two", 1_765_581_300);
        assert_ne!(key(), warmed, "a rebuilt overlay image kept the old key");
        image_file(&overlay, b"overlay build one", 1_765_581_301);
        assert_eq!(
            key(),
            warmed,
            "the same overlay bytes rebuilt changed the key"
        );
        image_file(&driver, b"driver build two", 1_765_581_302);
        assert_ne!(key(), warmed, "a rebuilt driver image kept the old key");
    }

    #[test]
    fn test_snapshot_key_changes_with_a_pmem_image_disk() {
        let drive = FirecrackerConfig {
            image_disk_identity: Some("sha256:one".to_string()),
            ..Default::default()
        };
        let pmem = drive.clone().with_pmem_image_disk(true);
        assert_ne!(drive.snapshot_key(), pmem.snapshot_key());
        assert_ne!(
            drive.startup_snapshot_base_key(),
            pmem.startup_snapshot_base_key()
        );
        assert_eq!(
            drive.snapshot_key(),
            drive.clone().with_pmem_image_disk(false).snapshot_key()
        );
    }

    #[test]
    fn test_snapshot_key_changes_with_image_disk_identity() {
        // The image disk's PATH is content-addressed by image digest and does
        // not change on rebuild — but `podman load` randomizes overlay link
        // IDs per build, so a snapshot provisioned against one build must
        // never restore against another. Two builds at the same path differ
        // only in this identity; the key must differ with it, and a rebuild
        // must also miss a snapshot created before the field existed (None).
        let config1 = test_config();
        let mut config2 = test_config();
        config2.image_disk_identity = Some("1841:73678848:1765574672.000000000".to_string());
        let mut config3 = test_config();
        config3.image_disk_identity = Some("2007:73678848:1765581300.000000000".to_string());
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
        assert_ne!(config2.snapshot_key(), config3.snapshot_key());
    }

    /// The host-derived DNS fallback is written into the guest's resolv.conf
    /// at boot, so hosts whose resolv.conf differs must not share a
    /// startup snapshot (#821). The pre-start one is given its host's at restore.
    #[test]
    fn test_startup_key_changes_with_host_dns() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.host_dns = vec!["1.1.1.1".to_string()];
        let mut config3 = test_config();
        config3.host_dns = vec!["8.8.8.8".to_string()];
        assert_ne!(
            config1.startup_snapshot_base_key(),
            config2.startup_snapshot_base_key()
        );
        assert_ne!(
            config2.startup_snapshot_base_key(),
            config3.startup_snapshot_base_key()
        );
    }

    #[test]
    fn test_startup_key_changes_with_dns_search() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.dns_search = vec!["corp.example".to_string()];
        assert_ne!(
            config1.startup_snapshot_base_key(),
            config2.startup_snapshot_base_key()
        );
    }

    #[test]
    fn test_snapshot_key_changes_with_fuse_readers() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.fuse_readers = Some("64".to_string());
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_fuse_trace_rate() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.fuse_trace_rate = Some("100".to_string());
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_fuse_max_write() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.fuse_max_write = Some("32768".to_string());
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_no_writeback_cache() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.no_writeback_cache = true;
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_tty() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.tty = true;
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_interactive() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.interactive = true;
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_data_dir() {
        // Different data_dirs must produce different snapshot keys
        // This ensures root and non-root snapshots don't collide
        let config1 = test_config();
        let mut config2 = test_config();
        config2.data_dir = "/mnt/fcvm-btrfs/root".into();
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_hugepages() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.machine_config.huge_pages = Some("2M".to_string());
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    /// The health-check URL decides when a run is Healthy, which is when its startup
    /// snapshot is taken. The pre-start snapshot is taken before the container starts,
    /// so runs that differ only in the URL share it, and each keeps a startup snapshot
    /// of its own (#953). The startup snapshot's base key is the whole config, URL
    /// included, which is the key both snapshots had before: a startup snapshot made
    /// before this change keeps its name.
    #[test]
    fn the_health_check_url_is_in_the_startup_key_and_not_the_pre_start_key() {
        let plain = test_config();
        let mut status = test_config();
        status.health_check_url = Some("http://localhost/".to_string());
        let mut ready = test_config();
        ready.health_check_url = Some("http://localhost/ready".to_string());

        assert_eq!(plain.snapshot_key(), status.snapshot_key());
        assert_eq!(status.snapshot_key(), ready.snapshot_key());
        assert_ne!(
            plain.startup_snapshot_base_key(),
            status.startup_snapshot_base_key()
        );
        assert_ne!(
            status.startup_snapshot_base_key(),
            ready.startup_snapshot_base_key()
        );
        // Without a URL the startup snapshot's base is the pre-start key, as it was.
        assert_eq!(plain.startup_snapshot_base_key(), plain.snapshot_key());
        // With one it is the hash of the whole config.
        assert_eq!(status.startup_snapshot_base_key(), "957a828fe336");
    }

    #[test]
    fn test_snapshot_key_changes_with_user() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.user = Some("1000:1000".to_string());
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_forward_localhost() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.forward_localhost = vec![8080];
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_image_mode() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.image_mode = ImageMode::Btrfs;
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());

        let mut config3 = test_config();
        config3.image_mode = ImageMode::Archive;
        assert_ne!(config1.snapshot_key(), config3.snapshot_key());
        assert_ne!(config2.snapshot_key(), config3.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_rootfs_type() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.rootfs_type = Some("btrfs".to_string());
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_portable_volumes() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.portable_volumes = true;
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_firecracker_bin() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.firecracker_bin = Some(PathBuf::from("/path/to/firecracker"));
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
    }

    #[test]
    fn test_snapshot_key_changes_with_port_mappings() {
        let config1 = test_config();
        let mut config2 = test_config();
        config2.port_mappings = vec![crate::network::PortMapping {
            host_ip: None,
            host_port: 8080,
            guest_port: 80,
            proto: crate::network::types::Protocol::Tcp,
            loopback_client: false,
        }];
        assert_ne!(config1.snapshot_key(), config2.snapshot_key());
        let mut config3 = config2.clone();
        config3.port_mappings[0].guest_port = 81;
        assert_ne!(config2.snapshot_key(), config3.snapshot_key());
        let mut config4 = config2.clone();
        config4.port_mappings[0].proto = crate::network::types::Protocol::Udp;
        assert_ne!(config2.snapshot_key(), config4.snapshot_key());
    }

    /// The host side of a published port is not in the key: VMs that publish the same
    /// guest ports on different host addresses and ports, in any order, share a snapshot.
    /// A fleet host publishes each slot's renderer on its own host ports, and every slot
    /// cold-booted and kept its own snapshot (2026-10-27: eight snapshot keys for eight
    /// slots of one image on one host).
    /// A loopback-client port is set up differently in the guest, so it is its own key,
    /// and the boot plan lists it for fc-agent's SNAT (#1034).
    #[test]
    fn a_loopback_client_port_is_keyed_and_in_the_boot_plan() {
        let with = |specs: &[&str]| {
            let mut config = test_config();
            config.port_mappings = specs
                .iter()
                .map(|s| crate::network::PortMapping::parse(s).unwrap())
                .collect();
            config
        };
        let plain = with(&["8097:80"]);
        let loopback = with(&["8097:80/loopback"]);
        assert_ne!(plain.snapshot_key(), loopback.snapshot_key());
        assert_eq!(
            loopback.snapshot_key(),
            with(&["[::1]:9000:80/tcp/loopback"]).snapshot_key(),
            "the host side of a loopback-client mapping is not keyed either"
        );
        let plan = loopback.to_mmds_json(test_mmds_runtime());
        assert_eq!(
            plan.pointer("/latest/container-plan/loopback_client_guest_ports"),
            Some(&serde_json::json!(["80"]))
        );
        assert_eq!(
            plan.pointer("/latest/container-plan/published_guest_ports"),
            Some(&serde_json::json!(["80"]))
        );
        let plan = plain.to_mmds_json(test_mmds_runtime());
        assert_eq!(
            plan.pointer("/latest/container-plan/loopback_client_guest_ports"),
            Some(&serde_json::json!([]))
        );
    }

    #[test]
    fn the_snapshot_key_holds_only_the_guest_side_of_a_published_port() {
        use crate::network::types::Protocol;
        let mapping = |host_ip: Option<&str>, host_port, guest_port| crate::network::PortMapping {
            host_ip: host_ip.map(str::to_string),
            host_port,
            guest_port,
            proto: Protocol::Tcp,
            loopback_client: false,
        };
        let mut slot1 = test_config();
        slot1.port_mappings = vec![
            mapping(Some("0.0.0.0"), 20101, 8080),
            mapping(Some("0.0.0.0"), 20201, 443),
        ];
        let mut slot2 = test_config();
        slot2.port_mappings = vec![
            mapping(None, 20202, 443),
            mapping(Some("127.0.0.1"), 20102, 8080),
            mapping(None, 20302, 443),
        ];
        assert_eq!(slot1.snapshot_key(), slot2.snapshot_key());
    }

    #[test]
    fn mmds_publishes_each_tcp_guest_port_once() {
        let mut config = test_config();
        config.port_mappings = vec![
            crate::network::PortMapping {
                host_ip: None,
                host_port: 8080,
                guest_port: 80,
                proto: crate::network::types::Protocol::Tcp,
                loopback_client: false,
            },
            crate::network::PortMapping {
                host_ip: None,
                host_port: 8081,
                guest_port: 80,
                proto: crate::network::types::Protocol::Tcp,
                loopback_client: false,
            },
            crate::network::PortMapping {
                host_ip: None,
                host_port: 8082,
                guest_port: 80,
                proto: crate::network::types::Protocol::Udp,
                loopback_client: false,
            },
            crate::network::PortMapping {
                host_ip: None,
                host_port: 8083,
                guest_port: 81,
                proto: crate::network::types::Protocol::Tcp,
                loopback_client: false,
            },
        ];
        let plan = config.to_mmds_json(MmdsRuntime {
            volumes: vec![],
            extra_disks: vec![],
            nfs_mounts: vec![],
            pmem_mounts: vec![],
            image_device: None,
            gpu_driver_device: None,
            await_gpu_restore: false,
            http_proxy: None,
            https_proxy: None,
            no_proxy: None,
            subuid_start: None,
            subuid_count: None,
            subgid_start: None,
            subgid_count: None,
            host_clock: std::time::Duration::ZERO,
            ntp_servers: vec![],
            transparent_hugepage: None,
            guest_mtu: None,
            gateway_through_egress_proxy: false,
            guest_tcp_direct: false,
        });

        assert_eq!(
            plan.pointer("/latest/container-plan/transparent_hugepage"),
            Some(&serde_json::Value::Null),
            "the plan names the field even when the run gives no mode"
        );
        assert_eq!(
            plan.pointer("/latest/container-plan/published_guest_ports"),
            Some(&serde_json::json!(["80", "81"]))
        );
    }

    /// fc-agent reads `container-plan.gateway_through_egress_proxy` (fc-agent
    /// `Plan.gateway_through_egress_proxy`) to route guest TCP to the gateway.
    #[test]
    fn mmds_carries_the_gateway_route() {
        for through_proxy in [true, false] {
            let plan = test_config().to_mmds_json(MmdsRuntime {
                gateway_through_egress_proxy: through_proxy,
                guest_tcp_direct: false,
                ..test_mmds_runtime()
            });
            assert_eq!(
                plan.pointer("/latest/container-plan/gateway_through_egress_proxy"),
                Some(&serde_json::json!(through_proxy))
            );
        }
    }

    /// fc-agent reads `container-plan.guest_mtu` (fc-agent `Plan.guest_mtu`) and sets
    /// eth0 to it; none is a null the agent reads as "keep 1500".
    #[test]
    fn mmds_carries_the_guest_mtu() {
        let plan = |guest_mtu| {
            test_config().to_mmds_json(MmdsRuntime {
                guest_mtu,
                ..test_mmds_runtime()
            })
        };
        assert_eq!(
            plan(Some(65520)).pointer("/latest/container-plan/guest_mtu"),
            Some(&serde_json::json!(65520))
        );
        assert_eq!(
            plan(None).pointer("/latest/container-plan/guest_mtu"),
            Some(&serde_json::Value::Null)
        );
    }

    /// fc-agent reads `container-plan.gpu_driver.device` (fc-agent `Plan.gpu_driver`).
    #[test]
    fn mmds_names_the_driver_image_device() {
        let runtime = |gpu_driver_device: Option<&str>| MmdsRuntime {
            volumes: vec![],
            extra_disks: vec![],
            nfs_mounts: vec![],
            pmem_mounts: vec![],
            image_device: None,
            gpu_driver_device: gpu_driver_device.map(str::to_string),
            await_gpu_restore: gpu_driver_device.is_some(),
            http_proxy: None,
            https_proxy: None,
            no_proxy: None,
            subuid_start: None,
            subuid_count: None,
            subgid_start: None,
            subgid_count: None,
            host_clock: std::time::Duration::ZERO,
            ntp_servers: vec![],
            transparent_hugepage: None,
            guest_mtu: None,
            gateway_through_egress_proxy: false,
            guest_tcp_direct: false,
        };
        let plan = test_config().to_mmds_json(runtime(Some("/dev/vdc")));
        assert_eq!(
            plan.pointer("/latest/container-plan/gpu_driver"),
            Some(&serde_json::json!({ "device": "/dev/vdc" }))
        );
        assert_eq!(
            plan.pointer("/latest/container-plan/await_gpu_restore"),
            Some(&serde_json::json!(true))
        );
        let plan = test_config().to_mmds_json(runtime(None));
        assert_eq!(
            plan.pointer("/latest/container-plan/gpu_driver"),
            Some(&serde_json::Value::Null)
        );
    }
}
