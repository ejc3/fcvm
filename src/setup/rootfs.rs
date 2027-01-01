use anyhow::{bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tokio::process::Command;
use tracing::{debug, info, warn};

use crate::paths;

/// Config file name
const CONFIG_FILE: &str = "rootfs-config.toml";

/// A --config path recorded once, so every later load_config(None) resolves to
/// the same file. Without this, --config reaches only the call sites that thread
/// it explicitly, and lookups that go through load_plan() (kernel profiles, for
/// one) silently read the user config instead. The failure is confusing rather
/// than loud: fcvm reports a profile "not found in config" while naming a config
/// that defines it.
static EXPLICIT_CONFIG: OnceLock<PathBuf> = OnceLock::new();

/// Record the config file chosen on the command line. First call wins.
pub fn set_config_path(path: &str) {
    let _ = EXPLICIT_CONFIG.set(PathBuf::from(path));
}

/// Embedded default config (used by --generate-config)
pub(crate) const EMBEDDED_CONFIG: &str = include_str!("../../rootfs-config.toml");

/// Size of the Layer 2 disk image
const LAYER2_SIZE: &str = "10G";

// ============================================================================
// Plan File Data Structures
// ============================================================================

#[derive(Debug, Deserialize, Clone)]
pub struct Plan {
    #[serde(default)]
    pub paths: PathsConfig,
    /// `[confine]`: whether this host requires every VMM to be confined (`crate::confine`).
    #[serde(default)]
    pub confine: crate::confine::ConfineConfig,
    /// `[guest]`: a kernel and root disk made elsewhere, in place of setup's own.
    #[serde(default)]
    pub guest: super::guest_files::GuestFiles,
    pub base: BaseConfig,
    pub packages: PackagesConfig,
    pub services: ServicesConfig,
    pub files: HashMap<String, FileConfig>,
    pub fstab: FstabConfig,
    #[serde(default)]
    pub cleanup: CleanupConfig,
    /// Default Firecracker configuration (repo + branch to build from)
    /// Used when no kernel profile overrides it.
    #[serde(default)]
    pub firecracker: Option<FirecrackerConfig>,
    /// Cloud Hypervisor build configuration (repo + commit to build from), #632.
    /// Optional VMM backend (`--hypervisor cloud-hypervisor`); built on demand via
    /// `fcvm setup --cloud-hypervisor`, content-addressed like firecracker.
    #[serde(default)]
    pub cloud_hypervisor: Option<CloudHypervisorConfig>,
    /// Pinned pasta build (upstream commit).
    /// When set, rootless networking REQUIRES the built binary — see
    /// src/setup/pasta.rs for the why and the robustness rules.
    #[serde(default)]
    pub pasta: Option<PastaConfig>,
    /// Pinned libseccomp release, built as a static archive that every
    /// Firecracker source build links (src/setup/libseccomp.rs).
    #[serde(default)]
    pub libseccomp: Option<super::libseccomp::LibseccompConfig>,
    /// Published builds of the pinned Firecracker and Cloud Hypervisor (`vmm.yml`), each
    /// with the SHA-256 of its bytes. Setup downloads one whose name it would build and
    /// builds locally otherwise (src/setup/vmm_artifacts.rs).
    #[serde(default)]
    pub vmm_artifacts: super::vmm_artifacts::VmmArtifacts,
    /// Kernel profiles: kernel_profiles.{name}.{arch} = KernelProfile
    /// E.g., kernel_profiles.nested.arm64 = { kernel_version = "6.18", ... }
    #[serde(default)]
    pub kernel_profiles: HashMap<String, HashMap<String, KernelProfile>>,
}

/// Pinned pasta build configuration.
#[derive(Debug, Deserialize, Clone)]
pub struct PastaConfig {
    /// Git URL of the passt repository (canonical: https://passt.top/passt)
    pub repo: String,
    /// Pinned upstream commit (full SHA). A commit — not a branch — so the
    /// content-addressed binary path is computable offline.
    pub commit: String,
    /// SHA-256 of the source archive fcvm builds: the pinned commit with fcvm's
    /// carried patches applied, made by `scripts/publish-passt-archive.sh`.
    pub archive_sha256: String,
    /// Where that archive can be downloaded, tried in order. Any copy that
    /// matches `archive_sha256` is the same source.
    pub archives: Vec<String>,
}

/// Default Firecracker build configuration.
///
/// When set, `fcvm setup` builds Firecracker from the specified fork
/// and `find_firecracker()` uses it instead of the system binary.
#[derive(Debug, Deserialize, Clone)]
pub struct FirecrackerConfig {
    /// GitHub repo (e.g., "ejc3/firecracker")
    pub repo: String,
    /// Branch or lightweight tag to build from (default: "main")
    #[serde(default = "default_branch")]
    pub branch: String,
    /// Exact full commit to build, fetched by its hash; it need not be the tip
    /// of `branch`. Required, so the default build is always one known commit
    /// and launch resolves it without the network.
    pub commit: String,
}

/// Cloud Hypervisor build configuration (#632).
///
/// When set, `fcvm setup --cloud-hypervisor` builds Cloud Hypervisor from this
/// commit of this repository and `find_cloud_hypervisor()` runs that build and
/// no other. It is an optional backend, so it is built on demand rather than on
/// every `fcvm setup`.
#[derive(Debug, Deserialize, Clone)]
pub struct CloudHypervisorConfig {
    /// GitHub repo (e.g., "cloud-hypervisor/cloud-hypervisor")
    pub repo: String,
    /// Exact full commit to build, fetched by its hash. Required, so the build
    /// is always one known commit and launch resolves it without the network.
    pub commit: String,
    /// The `[vmm_artifacts]` table, copied here by config loading.
    #[serde(skip)]
    pub artifacts: super::vmm_artifacts::VmmArtifacts,
}

fn default_branch() -> String {
    "main".to_string()
}

/// Kernel profile configuration
///
/// Every kernel is delivered through a profile. Source-built profiles download
/// content-addressed artifacts from GitHub releases or build locally from the
/// same inputs.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct KernelProfile {
    /// Human-readable description
    #[serde(default)]
    pub description: String,

    /// Whether the guest kernel runs KVM itself (`CONFIG_KVM=y`: the phone's Android
    /// Emulator, nested VMs). Such a guest's vCPU state holds nested virtualization state the
    /// host kernel's KVM wrote, which only the same host kernel restores, so its snapshots
    /// record the host kernel release and refuse another (`SnapshotMetadata::host_kernel`).
    #[serde(default)]
    pub guest_kvm: bool,

    /// The guest's memory in MiB when `podman run` is given no `--mem` (None: the 1024 MiB
    /// of `cli::args::DEFAULT_MEM_MIB`). The nested profile sets room for an inner VM of the
    /// default size plus what the guest itself runs: an inner VM is anonymous memory in its
    /// host, so one of 1024 MiB in a guest of 1024 MiB was OOM-killed once it used most of
    /// its memory (#2490).
    #[serde(default)]
    pub default_mem_mib: Option<u32>,

    /// Root filesystem type: "ext4" (default) or "btrfs"
    /// When "btrfs", the rootfs is converted from ext4 to btrfs before setup VM boot.
    #[serde(default)]
    pub rootfs_type: Option<String>,

    // ========== URL-based kernel delivery (synthesized "default" profile) ==========
    /// URL to kernel archive (e.g., Kata release tarball)
    #[serde(default)]
    pub kernel_url: Option<String>,
    /// Path within the archive to extract the kernel binary
    #[serde(default)]
    pub kernel_archive_path: Option<String>,
    /// Local filesystem path to kernel binary (overrides URL)
    #[serde(default)]
    pub kernel_local_path: Option<String>,

    // ========== Custom kernel (build from source) ==========
    /// Kernel version (e.g., "6.18")
    #[serde(default)]
    pub kernel_version: String,

    /// GitHub repo for kernel releases (e.g., "owner/repo")
    #[serde(default)]
    pub kernel_repo: String,

    /// Files to hash for kernel SHA (globs supported)
    /// These files determine when the kernel needs to be rebuilt.
    /// Example: ["kernel/build.sh", "kernel/nested.conf", "kernel/patches/*.patch"]
    #[serde(default)]
    pub build_inputs: Vec<String>,

    /// Published artifact SHA (the first 12 hex digits of build_inputs).
    ///
    /// Source checkouts recompute and verify this value. Installed binaries use
    /// it to resolve the content-addressed release without needing kernel source
    /// files alongside the executable.
    #[serde(default)]
    pub kernel_sha: Option<String>,

    /// SHA-256 of the published release asset, recorded when the release is made.
    /// Setup refuses a downloaded kernel whose bytes have another digest: the
    /// release name says which build inputs made it, not which bytes were uploaded
    /// under it, and a release asset can be replaced. A published table without it
    /// is built locally (with --build-kernels) rather than downloaded unverified.
    #[serde(default)]
    pub kernel_artifact_sha256: Option<String>,

    /// `false` for a table no job publishes a release of (a GPU or experiment
    /// kernel): setup then builds it with --build-kernels and never asks GitHub
    /// for a release that does not exist. Absent means published.
    #[serde(default)]
    pub published: Option<bool>,

    /// Base config URL for VM kernel (Firecracker's microvm config)
    /// {arch} is replaced with aarch64 or x86_64 at build time
    #[serde(default)]
    pub base_config_url: Option<String>,

    /// Kernel config fragment file path (relative to repo root)
    /// Applied on top of base_config_url
    #[serde(default)]
    pub kernel_config: Option<String>,

    /// Patches directory (relative to repo root)
    #[serde(default)]
    pub patches_dir: Option<String>,

    // ========== Runtime overrides ==========
    /// Path to firecracker binary (default: system firecracker)
    #[serde(default)]
    pub firecracker_bin: Option<String>,

    /// GitHub repo for firecracker fork (for building if binary missing)
    #[serde(default)]
    pub firecracker_repo: Option<String>,

    /// Branch or lightweight tag to build firecracker from
    #[serde(default)]
    pub firecracker_branch: Option<String>,

    /// Exact full commit to build, fetched by its hash; it need not be the tip
    /// of `firecracker_branch`
    #[serde(default)]
    pub firecracker_commit: Option<String>,

    /// The `[libseccomp]` pin this profile's Firecracker is built against. Not a
    /// profile key: config loading copies the section here, the way the default
    /// profile gets `[firecracker]`, so setup and launch name one binary from the
    /// profile alone.
    #[serde(skip)]
    pub firecracker_libseccomp: Option<super::libseccomp::LibseccompConfig>,

    /// The `[vmm_artifacts]` table, copied here by config loading as `[libseccomp]` is,
    /// so setup can download this profile's Firecracker instead of building it.
    #[serde(skip)]
    pub vmm_artifacts: super::vmm_artifacts::VmmArtifacts,

    /// Extra CLI args for firecracker
    #[serde(default)]
    pub firecracker_args: Option<String>,

    /// Extra kernel boot parameters
    #[serde(default)]
    pub boot_args: Option<String>,

    /// Override FUSE reader count
    #[serde(default)]
    pub fuse_readers: Option<u32>,

    /// Host kernel configuration (for EC2 instances running fcvm)
    #[serde(default)]
    pub host_kernel: Option<HostKernelConfig>,

    /// Pinned NVIDIA driver and container toolkit. A profile with this table
    /// gets a driver image built against its kernel (src/setup/nvidia.rs).
    #[serde(default)]
    pub nvidia: Option<super::nvidia::NvidiaDriverConfig>,
}

/// Host kernel build configuration.
///
/// Uses the running kernel's config as base (includes all EC2/AWS modules),
/// applies fcvm patches, and builds deb packages for installation.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct HostKernelConfig {
    /// Kernel version (e.g., "6.18.3")
    #[serde(default)]
    pub kernel_version: String,

    /// Patches directory (relative to repo root)
    #[serde(default)]
    pub patches_dir: Option<String>,

    /// Files to hash for kernel SHA (globs supported, *.vm.patch excluded)
    #[serde(default)]
    pub build_inputs: Vec<String>,

    /// Kconfig lines (`CONFIG_X=y|m|n`, relative to repo root) set on top of the running
    /// kernel's config, then checked in the final .config. The host kernel takes everything
    /// else from whichever kernel the builder runs, so anything the host needs at boot is
    /// pinned here. List the file in `build_inputs` too, so a change rebuilds the kernel.
    #[serde(default)]
    pub config_fragment: Option<String>,

    /// Kernel parameters `--install-host-kernel` writes to GRUB for this host kernel. The
    /// profile's own `boot_args` are the guest's, and do not reach the host.
    #[serde(default)]
    pub boot_args: Option<String>,
}

impl KernelProfile {
    /// Check if this profile builds a custom kernel from source
    /// Whether a release of this table is published for setup to download.
    pub fn is_published(&self) -> bool {
        self.published != Some(false)
    }

    pub fn is_custom(&self) -> bool {
        !self.kernel_version.is_empty() && !self.kernel_repo.is_empty()
    }

    /// Check if this profile uses URL-based kernel download
    pub fn is_url_based(&self) -> bool {
        self.kernel_url.is_some()
    }

    /// This profile doesn't define its own kernel — it inherits from "default"
    pub fn inherits_kernel(&self) -> bool {
        !self.is_custom() && !self.is_url_based()
    }

    /// True when this profile runs its guest with ARM64 NV2 nested virtualization:
    /// its Firecracker takes `--enable-nv2`, which gives the vCPUs a virtual EL2.
    pub fn enables_nv2(&self) -> bool {
        self.firecracker_args
            .as_deref()
            .is_some_and(firecracker_args_enable_nv2)
    }
}

/// True when whitespace-separated Firecracker CLI arguments include `--enable-nv2`.
pub fn firecracker_args_enable_nv2(args: &str) -> bool {
    args.split_whitespace().any(|arg| arg == "--enable-nv2")
}

#[derive(Debug, Deserialize, Clone)]
pub struct PathsConfig {
    /// Directory for mutable VM data (vm-disks, state, snapshots)
    #[serde(default = "default_base_dir")]
    pub data_dir: String,
    /// Directory for shared content-addressed assets (kernels, rootfs, initrd, image-cache)
    #[serde(default = "default_base_dir")]
    pub assets_dir: String,
    /// Directory under which each data directory keeps what describes running processes
    /// only (VM states, the namespace pool), in `<runtime_dir>/<key>`. Unset:
    /// `/run/fcvm-<uid>` when it exists or the caller is root, else `<data_dir>/run`
    /// (`crate::runtime_dir`).
    #[serde(default)]
    pub runtime_dir: Option<String>,
    /// Size of the btrfs loopback filesystem (e.g., "60G")
    #[serde(default = "default_btrfs_size")]
    pub btrfs_size: String,
}

fn default_btrfs_size() -> String {
    "60G".to_string()
}

fn default_base_dir() -> String {
    "/mnt/fcvm-btrfs".to_string()
}

impl Default for PathsConfig {
    fn default() -> Self {
        Self {
            data_dir: default_base_dir(),
            assets_dir: default_base_dir(),
            runtime_dir: None,
            btrfs_size: default_btrfs_size(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct BaseConfig {
    pub version: String,
    /// Ubuntu codename (e.g., "noble" for 24.04) - used to download packages
    pub codename: String,
    pub arm64: ArchConfig,
    pub amd64: ArchConfig,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ArchConfig {
    pub url: String,
}

/// Package groups for rootfs. Each field must be added to all_packages().
/// Using deny_unknown_fields to catch config typos that would silently be ignored.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct PackagesConfig {
    pub runtime: Vec<String>,
    pub fuse: Vec<String>,
    #[serde(default)]
    pub nfs: Vec<String>,
    pub system: Vec<String>,
    #[serde(default)]
    pub debug: Vec<String>,
}

impl PackagesConfig {
    pub fn all_packages(&self) -> Vec<&str> {
        self.runtime
            .iter()
            .chain(&self.fuse)
            .chain(&self.nfs)
            .chain(&self.system)
            .chain(&self.debug)
            .map(|s| s.as_str())
            .collect()
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct ServicesConfig {
    pub enable: Vec<String>,
    pub disable: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct FileConfig {
    pub content: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct FstabConfig {
    pub remove_patterns: Vec<String>,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct CleanupConfig {
    #[serde(default)]
    pub remove_dirs: Vec<String>,
}

// ============================================================================
// Script Generation
// ============================================================================

/// Generate a setup script from the plan
///
/// Generate the install script that runs BEFORE the setup script.
/// This script installs packages from /mnt/packages and removes conflicting packages.
pub fn generate_install_script() -> String {
    r#"#!/bin/bash
set -euo pipefail

# Set PATH - required when running in chroot environment
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

echo 'FCVM: Removing conflicting packages before install...'
# Remove time-daemon provider that conflicts with chrony
apt-get remove -y --purge systemd-timesyncd || true
# Remove packages we don't need in microVM (also frees space)
apt-get remove -y --purge cloud-init snapd ubuntu-server || true

echo 'FCVM: Installing packages from initrd...'
PKG_COUNT=$(ls /mnt/packages/*.deb 2>/dev/null | wc -l)
echo "FCVM: Found $PKG_COUNT .deb files"

# Capture dpkg output for error reporting
DPKG_LOG=/tmp/dpkg-install.log
dpkg -i /mnt/packages/*.deb 2>&1 | tee "$DPKG_LOG"
DPKG_STATUS=${PIPESTATUS[0]}

if [ $DPKG_STATUS -ne 0 ]; then
    echo ''
    echo '=========================================='
    echo 'FCVM ERROR: dpkg -i failed!'
    echo '=========================================='
    echo 'Failed packages:'
    grep -E '^dpkg: error|^Errors were encountered' "$DPKG_LOG" || true
    echo ''
    echo 'Dependency problems:'
    grep -E 'dependency problems|depends on' "$DPKG_LOG" || true
    echo '=========================================='
    exit 1
fi

echo 'FCVM: Packages installed successfully'

# The upstream container runtime: podman, crun, conmon and netavark, with policy.json.
# Directories that exist keep their own mode and owner.
echo 'FCVM: Installing the container runtime...'
tar -xJf /mnt/packages/container-runtime.tar.xz -C / --no-overwrite-dir --no-same-permissions
podman --version
"#
    .to_string()
}

/// Where the download container sees the cloud image's `/var/lib/dpkg/status`.
///
/// apt in the container resolves the download against that file, not against
/// the container's own packages, so the set holds everything a `dpkg -i` into
/// the cloud image needs. Resolved against the container, a package both images
/// carry and the archive has updated since the cloud image was built (gpgv) was
/// never downloaded, its dependents were, and dpkg stopped on the dependency
/// (#1759).
const IMAGE_DPKG_STATUS: &str = "/fcvm-image-dpkg-status";

/// Generate the bash script that runs INSIDE the ubuntu container to download packages.
/// This script is included in the hash to ensure cache invalidation when the
/// download method or package list changes. The same script is used for execution
/// in download_packages().
pub fn generate_download_script(plan: &Plan) -> String {
    let packages = plan.packages.all_packages();
    let packages_str = packages.join(" ");
    let codename = &plan.base.codename;
    let runtime_archive = super::container_runtime::archive_name(std::env::consts::ARCH);

    // This is the script that runs inside the ubuntu container
    // Format: codename is used for the container image, packages for apt-get
    format!(
        r#"# Download packages for Ubuntu {codename}
# Container runtime: {runtime_archive}, mounted at {CONTAINER_RUNTIME_MOUNT}
set -euo pipefail
# Disable APT sandbox - required for proxy auth via BPF interception
# The _apt user doesn't have credentials, so apt must run as root
echo 'APT::Sandbox::User "root";' > /etc/apt/apt.conf.d/10sandbox
# Configure apt proxy if http_proxy is set
if [ -n "${{http_proxy:-}}" ]; then
    echo "Acquire::http::Proxy \"$http_proxy\";" > /etc/apt/apt.conf.d/99proxy
    echo "Acquire::https::Proxy \"$http_proxy\";" >> /etc/apt/apt.conf.d/99proxy
fi
# Configure apt to retry on transient failures (e.g. 403 from mirrors)
echo 'Acquire::Retries "3";' > /etc/apt/apt.conf.d/80retries
# Run a command up to 3 times. Between attempts: wait attempt*10 s (the delay is
# FCVM_APT_RETRY_DELAY, default 10) and run `apt-get update`.
# A mirror error that outlasts Acquire::Retries fails only after the third attempt.
apt_retry() {{
    local attempt delay="${{FCVM_APT_RETRY_DELAY:-10}}"
    for attempt in 1 2 3; do
        if "$@"; then
            return 0
        fi
        if [ "$attempt" -lt 3 ]; then
            echo "apt step failed (attempt $attempt/3): $*; retrying in $((attempt * delay))s..." >&2
            sleep $((attempt * delay))
            apt-get update -qq || true
        fi
    done
    echo "apt step failed after 3 attempts: $*" >&2
    exit 1
}}
# Mark the start of each phase. fcvm times the phases from these lines and names the one
# that was running when an attempt is stopped at its limit.
phase() {{
    echo "{PHASE_MARKER}$1"
}}
phase apt-update
apt_retry apt-get update -qq
phase package-download
# The upstream container runtime's binaries load shared libraries from the packages its
# archive lists. Reading the archive takes xz, which the container image lacks.
apt_retry apt-get install --yes --no-install-recommends -qq xz-utils >/dev/null
runtime_packages=$(tar -xJf {CONTAINER_RUNTIME_MOUNT} -O ./usr/share/fcvm-container-runtime/needed-packages)
[ -n "$runtime_packages" ] || {{ echo "the container runtime archive lists no packages"; exit 1; }}
# Resolve against the cloud image's installed set ({IMAGE_DPKG_STATUS}), not the
# container's: the packages are installed into the cloud image.
apt_retry apt-get install --download-only --yes --no-install-recommends \
    -o Dir::State::status={IMAGE_DPKG_STATUS} {packages} $runtime_packages
cp /var/cache/apt/archives/*.deb /packages/ 2>/dev/null || true
cp {CONTAINER_RUNTIME_MOUNT} /packages/{CONTAINER_RUNTIME_FILE}
phase done
"#,
        codename = codename,
        packages = packages_str,
        PHASE_MARKER = PHASE_MARKER,
        CONTAINER_RUNTIME_MOUNT = CONTAINER_RUNTIME_MOUNT,
        CONTAINER_RUNTIME_FILE = CONTAINER_RUNTIME_FILE,
    )
}

/// The line the download script prints at the start of each phase, followed by the phase's
/// name ([`PhaseClock`]).
const PHASE_MARKER: &str = "FCVM_PHASE ";

/// Where the download container sees the container runtime archive.
const CONTAINER_RUNTIME_MOUNT: &str = "/container-runtime.tar.xz";

/// The archive's name among the packages the setup VM installs.
const CONTAINER_RUNTIME_FILE: &str = "container-runtime.tar.xz";

/// Generate the init script that runs in the initrd during Layer 2 setup.
/// This script mounts filesystems, runs install + setup scripts, then powers off.
///
/// The SHA256 of this complete script determines the rootfs name, ensuring
/// any changes to mounts, commands, or embedded scripts invalidate the cache.
pub fn generate_init_script(install_script: &str, setup_script: &str) -> String {
    format!(
        r#"#!/bin/busybox sh
# FCVM Layer 2 setup initrd
# Runs package installation before systemd
# Packages are embedded in the initrd at /packages

echo "FCVM Layer 2 Setup: Starting..."

# Install busybox commands
/bin/busybox mkdir -p /bin /sbin /proc /sys /dev /newroot
/bin/busybox --install -s /bin
/bin/busybox --install -s /sbin

# Mount essential filesystems
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev

# Populate /dev with device nodes from sysfs
mdev -s

# Debug: show available block devices
echo "FCVM Layer 2 Setup: Available block devices:"
ls -la /dev/vd* 2>/dev/null || echo "No /dev/vd* devices found"

echo "FCVM Layer 2 Setup: Mounting rootfs..."
mount -o rw /dev/vda /newroot
if [ $? -ne 0 ]; then
    echo "ERROR: Failed to mount rootfs"
    sleep 5
    echo 1 > /proc/sys/kernel/sysrq 2>/dev/null || true
    echo o > /proc/sysrq-trigger 2>/dev/null || poweroff -f
fi

# Fix fstab: remove entries for partitions that don't exist in microVM.
# Ubuntu cloud images have LABEL=BOOT and LABEL=UEFI entries that cause
# systemd to enter emergency mode when these partitions are missing.
echo "FCVM Layer 2 Setup: Fixing fstab..."
sed -i '/LABEL=BOOT/d;/LABEL=UEFI/d' /newroot/etc/fstab 2>/dev/null || true

# Copy embedded packages from initrd to rootfs
# Packages are in /packages directory inside the initrd (loaded in RAM)
echo "FCVM Layer 2 Setup: Copying packages from initrd to rootfs..."
mkdir -p /newroot/mnt/packages
cp -a /packages/* /newroot/mnt/packages/
echo "FCVM Layer 2 Setup: Copied $(ls /newroot/mnt/packages/*.deb 2>/dev/null | wc -l) packages"

# Write the install script to rootfs
cat > /newroot/tmp/install-packages.sh << 'INSTALL_SCRIPT_EOF'
{}
INSTALL_SCRIPT_EOF
chmod 755 /newroot/tmp/install-packages.sh

# Write the setup script to rootfs
cat > /newroot/tmp/fcvm-setup.sh << 'SETUP_SCRIPT_EOF'
{}
SETUP_SCRIPT_EOF
chmod 755 /newroot/tmp/fcvm-setup.sh

# Set up chroot environment (proc, sys, dev)
echo "FCVM Layer 2 Setup: Setting up chroot environment..."
mount --bind /proc /newroot/proc
mount --bind /sys /newroot/sys
mount --bind /dev /newroot/dev

# btrfs-convert keeps the ext4 filesystem it converted as a file in the subvolume
# ext2_saved, so that the conversion can be undone. Nothing reads it. It goes before the
# packages are installed, so that they can use the space it held. Blocks that nothing uses
# again keep their old bytes in the image file, because setup does not trim the disk.
if [ -d /newroot/ext2_saved ]; then
    echo "FCVM Layer 2 Setup: Deleting the ext4 filesystem that btrfs-convert saved..."
    if ! chroot /newroot btrfs subvolume delete --commit-after /ext2_saved || \
        ! chroot /newroot btrfs subvolume sync /; then
        echo "FCVM_SETUP_FAILED: ext2_saved was not deleted"
        echo 1 > /proc/sys/kernel/sysrq 2>/dev/null || true
        echo o > /proc/sysrq-trigger 2>/dev/null || poweroff -f
    fi
fi

# Install packages using chroot
echo "FCVM Layer 2 Setup: Installing packages..."
chroot /newroot /bin/bash /tmp/install-packages.sh
INSTALL_RESULT=$?
echo "FCVM Layer 2 Setup: Package installation returned: $INSTALL_RESULT"
if [ $INSTALL_RESULT -ne 0 ]; then
    echo "FCVM_SETUP_FAILED: Package installation failed with exit code $INSTALL_RESULT"
    echo 1 > /proc/sys/kernel/sysrq 2>/dev/null || true
    echo o > /proc/sysrq-trigger 2>/dev/null || poweroff -f
fi

# Run setup script using chroot
echo "FCVM Layer 2 Setup: Running setup script..."
chroot /newroot /bin/bash /tmp/fcvm-setup.sh
SETUP_RESULT=$?
echo "FCVM Layer 2 Setup: Setup script returned: $SETUP_RESULT"
if [ $SETUP_RESULT -ne 0 ]; then
    echo "FCVM_SETUP_FAILED: Setup script failed with exit code $SETUP_RESULT"
    echo 1 > /proc/sys/kernel/sysrq 2>/dev/null || true
    echo o > /proc/sysrq-trigger 2>/dev/null || poweroff -f
fi

# Cleanup chroot mounts (use lazy unmount as fallback)
echo "FCVM Layer 2 Setup: Cleaning up..."
umount /newroot/dev 2>/dev/null || umount -l /newroot/dev 2>/dev/null || true
umount /newroot/sys 2>/dev/null || umount -l /newroot/sys 2>/dev/null || true
umount /newroot/proc 2>/dev/null || umount -l /newroot/proc 2>/dev/null || true
rm -rf /newroot/mnt/packages
rm -f /newroot/tmp/install-packages.sh
rm -f /newroot/tmp/fcvm-setup.sh

# Sanity checks before writing marker file
echo "FCVM Layer 2 Setup: Running sanity checks..."
SANITY_FAILED=0

# Check critical binaries exist
for bin in /usr/bin/podman /usr/bin/crun /usr/bin/conmon /usr/libexec/podman/netavark; do
    if [ ! -x "/newroot$bin" ]; then
        echo "FCVM ERROR: $bin not found at /newroot$bin"
        SANITY_FAILED=1
    fi
done

# Check systemd exists
if [ ! -x "/newroot/lib/systemd/systemd" ] && [ ! -x "/newroot/usr/lib/systemd/systemd" ]; then
    echo "FCVM ERROR: systemd not found"
    SANITY_FAILED=1
fi

# Check resolv.conf exists
if [ ! -f "/newroot/etc/resolv.conf" ]; then
    echo "FCVM ERROR: /etc/resolv.conf not found"
    SANITY_FAILED=1
fi

if [ $SANITY_FAILED -ne 0 ]; then
    echo "FCVM_SETUP_FAILED: Sanity checks failed"
    mount -t proc proc /proc 2>/dev/null || true
    echo o > /proc/sysrq-trigger 2>/dev/null || poweroff -f
fi

echo "FCVM Layer 2 Setup: Sanity checks passed"

# Write marker file to rootfs (proves setup completed successfully)
date -u '+%Y-%m-%dT%H:%M:%SZ' > /newroot/etc/fcvm-setup-complete
echo "FCVM Layer 2 Setup: Wrote marker file /etc/fcvm-setup-complete"

# Sync and unmount rootfs
sync
umount /newroot 2>/dev/null || umount -l /newroot 2>/dev/null || true

echo "FCVM_SETUP_COMPLETE"
echo "FCVM Layer 2 Setup: Complete! Powering off..."

# Re-mount /proc in case bind unmount affected it, then use sysrq for reliable shutdown
mount -t proc proc /proc 2>/dev/null || true
echo 1 > /proc/sys/kernel/sysrq 2>/dev/null || true
echo o > /proc/sysrq-trigger 2>/dev/null || true

# Fallback methods if sysrq didn't work
sleep 1
reboot -f 2>/dev/null || true
poweroff -f 2>/dev/null || true

# Last resort: halt via kernel
echo b > /proc/sysrq-trigger 2>/dev/null || true
"#,
        install_script, setup_script
    )
}

/// The script content is deterministic - same plan always produces same script.
/// The SHA256 of this script determines the rootfs image name.
///
/// NOTE: This script does NOT install packages - they are installed from
/// install-packages.sh before this script runs.
pub fn generate_setup_script(plan: &Plan) -> String {
    let mut s = String::new();

    // Script header - runs after packages are installed from initrd
    s.push_str("#!/bin/bash\n");
    s.push_str("set -euo pipefail\n\n");

    // Note: No partition resize needed - filesystem is already resized on host
    // (we use a raw ext4 filesystem without partition table)\n

    // Note: Packages are already installed by install-packages.sh
    // We just need to include the package list in the script for SHA calculation
    let packages = plan.packages.all_packages();
    s.push_str("# Packages (installed from initrd): ");
    s.push_str(&packages.join(", "));
    s.push_str("\n\n");

    // Write configuration files (sorted for deterministic output)
    let mut file_paths: Vec<_> = plan.files.keys().collect();
    file_paths.sort();

    s.push_str("# Write configuration files\n");
    for path in file_paths {
        let config = &plan.files[path];
        // Create parent directory if needed
        if let Some(parent) = std::path::Path::new(path).parent() {
            if parent != std::path::Path::new("") && parent != std::path::Path::new("/") {
                s.push_str(&format!("mkdir -p {}\n", parent.display()));
            }
        }
        // Remove dangling symlinks (e.g., /etc/resolv.conf -> /run/systemd/...)
        s.push_str(&format!("rm -f {} 2>/dev/null || true\n", path));
        s.push_str(&format!("cat > {} << 'FCVM_EOF'\n", path));
        s.push_str(&config.content);
        if !config.content.ends_with('\n') {
            s.push('\n');
        }
        s.push_str("FCVM_EOF\n\n");
    }

    // Fix fstab (remove problematic entries)
    if !plan.fstab.remove_patterns.is_empty() {
        s.push_str("# Fix /etc/fstab\n");
        for pattern in &plan.fstab.remove_patterns {
            // Use sed to remove lines containing the pattern
            s.push_str(&format!(
                "sed -i '/{}/d' /etc/fstab\n",
                pattern.replace('/', "\\/")
            ));
        }
        s.push('\n');
    }

    // Configure container registries
    s.push_str("# Configure Podman registries\n");
    s.push_str("cat > /etc/containers/registries.conf << 'FCVM_EOF'\n");
    s.push_str("unqualified-search-registries = [\"docker.io\"]\n\n");
    s.push_str("[[registry]]\n");
    s.push_str("location = \"docker.io\"\n");
    s.push_str("FCVM_EOF\n\n");

    // Enable services
    if !plan.services.enable.is_empty() {
        s.push_str("# Enable services\n");
        s.push_str("systemctl enable");
        for svc in &plan.services.enable {
            s.push_str(&format!(" {}", svc));
        }
        s.push('\n');
    }

    // No login prompt: the console is output only (the VMM's stdin is /dev/null). systemd's
    // generator starts a getty on every console= of the kernel command line, whatever is
    // enabled, so the generator is masked.
    s.push_str("# No login prompt on a console without input\n");
    s.push_str("mkdir -p /etc/systemd/system-generators\n");
    s.push_str("ln -sf /dev/null /etc/systemd/system-generators/systemd-getty-generator\n\n");

    // Disable services by removing symlinks from target.wants directories.
    // We run in chroot (no systemd), so `systemctl disable` fails silently.
    // Manually remove all symlinks that reference these units.
    if !plan.services.disable.is_empty() {
        s.push_str("# Disable services (remove symlinks from *.target.wants)\n");
        for svc in &plan.services.disable {
            // Bare names like "multipathd" match multipathd.service, multipathd.socket, etc.
            // Full names like "podman.service" match exactly.
            let pattern = if svc.contains('.') {
                svc.to_string()
            } else {
                format!("{}.*", svc)
            };
            s.push_str(&format!(
                "find /etc/systemd/system -name '{}' -type l -delete 2>/dev/null || true\n",
                pattern
            ));
        }
        s.push('\n');
    }

    // Cleanup
    if !plan.cleanup.remove_dirs.is_empty() {
        s.push_str("# Cleanup unnecessary files\n");
        for pattern in &plan.cleanup.remove_dirs {
            s.push_str(&format!("rm -rf {}\n", pattern));
        }
        s.push('\n');
    }

    // Clean apt cache for smaller image
    s.push_str("# Clean apt cache\n");
    s.push_str("apt-get clean\n");
    s.push_str("rm -rf /var/lib/apt/lists/*\n\n");

    s.push_str("echo 'FCVM_SETUP_COMPLETE'\n");
    s.push_str("# Shutdown to signal completion\n");
    s.push_str("shutdown -h now\n");
    s
}

// ============================================================================
// Config File Loading
// ============================================================================

/// The directory fcvm's config lives in.
///
/// `FCVM_CONFIG_DIR` overrides everything, and exists for exactly one caller:
/// the test harness (`scripts/with-test-config.sh`), which needs a per-run
/// config directory. It deliberately does NOT ride on `XDG_CONFIG_HOME`: that
/// variable is shared with podman and skopeo, and pointing it at a bare temp
/// dir makes container tools re-resolve `containers/storage.conf` — with
/// version- and uid-dependent fallback rules, so the test's `podman build` and
/// fcvm's `skopeo`/`podman` calls can land on DIFFERENT image stores. Observed
/// both ways: rootless skopeo missing the configured graphroot (12 local test
/// failures), and a runner's root podman honouring the redirected config while
/// a nested env-reset `sudo podman build` did not ("image not known").
/// An fcvm-private variable cannot perturb any other tool.
pub fn fcvm_config_dir() -> Result<std::path::PathBuf> {
    fcvm_config_dir_from(std::env::var_os("FCVM_CONFIG_DIR"))
}

/// The rule, with the override already read.
///
/// Split out so the relative-path refusal is asserted by passing a value
/// rather than by writing `FCVM_CONFIG_DIR` into the process:
/// `std::env::set_var` is undefined behaviour while any other thread reads the
/// environment, and plain `cargo test` runs this crate's suite with a thread
/// per test.
fn fcvm_config_dir_from(
    config_dir_override: Option<std::ffi::OsString>,
) -> Result<std::path::PathBuf> {
    if let Some(dir) = config_dir_override {
        let dir = std::path::PathBuf::from(dir);
        // Relative paths are refused rather than resolved: the value crosses
        // process boundaries (nextest -> sudo -> fcvm -> nested launches) where
        // the working directory differs, and the directories crate's silent
        // fallback on bad XDG paths is exactly the trap this replaces.
        anyhow::ensure!(
            dir.is_absolute(),
            "FCVM_CONFIG_DIR must be absolute, got: {}",
            dir.display()
        );
        return Ok(dir.join("fcvm"));
    }
    Ok(dirs::config_dir()
        .context("Could not determine config directory")?
        .join("fcvm"))
}

/// Generate the default config file into the resolved config directory.
///
/// Writes the embedded default config to `$FCVM_CONFIG_DIR/fcvm/rootfs-config.toml`
/// when the override is set (per-run test isolation), otherwise to the platform
/// default (`~/.config/fcvm/rootfs-config.toml` on Linux).
/// The embedded config to write over `existing`, keeping a `[confine] mode = "required"` it
/// sets: `make build` regenerates the config, and a build must never turn a host's required
/// confinement off. A config that does not parse is refused rather than overwritten, since
/// whether it requires confinement cannot be told.
#[cfg(test)]
fn config_keeping_confinement(existing: Option<&str>) -> Result<String> {
    config_with_confinement(confine_required(existing)?)
}

/// Whether `existing` (None: no file) sets `[confine] mode = "required"`.
fn confine_required(existing: Option<&str>) -> Result<bool> {
    Ok(match existing {
        None => false,
        Some(text) => {
            let value: toml::Value = toml::from_str(text).context(
                "the existing config is not valid TOML, so whether its [confine] mode is \
                 required cannot be told; fix or remove it",
            )?;
            match value.get("confine") {
                None => false,
                Some(confine) => {
                    let table = confine.as_table().context(
                        "the existing config's [confine] is not a table, so whether it requires \
                         confinement cannot be told; fix it",
                    )?;
                    // As when the config is loaded (ConfineConfig refuses unknown keys): a
                    // misspelled `mode` is not "no mode".
                    if let Some(unknown) = table
                        .keys()
                        .find(|key| !matches!(key.as_str(), "mode" | "allow_seccomp_log"))
                    {
                        anyhow::bail!(
                            "the existing config's [confine] has the key {unknown:?}, which is \
                             neither \"mode\" nor \"allow_seccomp_log\"; fix it rather than \
                             have it replaced"
                        );
                    }
                    match table.get("mode") {
                        None => false,
                        Some(mode) => match mode.as_str() {
                            Some("off") => false,
                            Some("required") => true,
                            _ => anyhow::bail!(
                                "the existing config's [confine] mode is {mode:?}, which is neither \
                                 \"off\" nor \"required\"; fix it rather than have it replaced"
                            ),
                        },
                    }
                }
            }
        }
    })
}

/// The embedded config with `[confine] mode` set to required or off.
fn config_with_confinement(required: bool) -> Result<String> {
    const OFF: &str = "[confine]\nmode = \"off\"\n";
    anyhow::ensure!(
        EMBEDDED_CONFIG.matches(OFF).count() == 1,
        "the embedded config has no single [confine] mode = \"off\" to set"
    );
    Ok(if required {
        EMBEDDED_CONFIG.replace(OFF, "[confine]\nmode = \"required\"\n")
    } else {
        EMBEDDED_CONFIG.to_string()
    })
}

/// The config `make build` writes for the binary at `exe`, in a directory beside it: each
/// checkout's build then reads its own config, where the user-wide file holds the tables of
/// whichever checkout wrote it last (#2288).
pub fn build_config_path_beside(exe: &Path) -> Option<PathBuf> {
    Some(exe.parent()?.join("build-config").join(CONFIG_FILE))
}

/// The file `make build` writes for the binary at `exe`, naming the checkout it built from.
/// The binary holds no such path: with one compiled in, the same source built in two
/// directories gave two different binaries.
pub fn build_checkout_path_beside(exe: &Path) -> Option<PathBuf> {
    Some(exe.parent()?.join("build-config").join("checkout"))
}

/// Record at `record` the checkout that holds `cwd`, or remove the record when none does.
pub(super) fn record_checkout(record: &Path, cwd: &Path) -> Result<()> {
    let Some(checkout) = super::kernel::checkout_above(cwd) else {
        return match std::fs::remove_file(record) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("removing {}", record.display()))
            }
            _ => Ok(()),
        };
    };
    let dir = record.parent().context("the record has no directory")?;
    // Renamed into place: a running fcvm reads the old record or the new one, never half.
    let mut staged = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("creating a file in {}", dir.display()))?;
    staged.write_all(checkout.as_os_str().as_bytes())?;
    // A temporary file is 0600, and `sudo fcvm` and other users read the config beside it.
    staged
        .as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o644))?;
    staged
        .persist(record)
        .with_context(|| format!("writing {}", record.display()))?;
    Ok(())
}

pub fn generate_config(force: bool, build_local: bool) -> Result<PathBuf> {
    let user_path = fcvm_config_dir()?.join(CONFIG_FILE);
    if build_local {
        let exe = std::env::current_exe().context("finding this binary")?;
        let path = build_config_path_beside(&exe).context("this binary has no directory")?;
        // A build must never turn a host's required confinement off, and the binary now
        // reads this file instead of the user-wide one.
        let written = write_config(&path, Some(&user_path), force)?;
        let record = build_checkout_path_beside(&exe).context("this binary has no directory")?;
        let cwd = std::env::current_dir().context("finding the current directory")?;
        record_checkout(&record, &cwd)?;
        Ok(written)
    } else {
        write_config(&user_path, None, force)
    }
}

/// Write the embedded config to `config_path`, keeping a `[confine] mode = "required"` that
/// `config_path` already holds or that `also_keep_from` (the user-wide file, when writing a
/// build's own) holds.
fn write_config(config_path: &Path, also_keep_from: Option<&Path>, force: bool) -> Result<PathBuf> {
    if config_path.exists() && !force {
        bail!(
            "Config file already exists at {}\n\n\
             Use --force to overwrite, or edit the existing file.",
            config_path.display()
        );
    }

    let read = |path: &Path| match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let existing = read(config_path)?;
    let mut required = confine_required(existing.as_deref())
        .with_context(|| format!("regenerating {}", config_path.display()))?;
    if let Some(other) = also_keep_from {
        let text = read(other)?;
        required |= confine_required(text.as_deref())
            .with_context(|| format!("reading {}", other.display()))?;
    }
    let contents = config_with_confinement(required)?;
    let config_dir = config_path
        .parent()
        .context("the config path has no directory")?;
    crate::paths::ensure_dir(config_dir)
        .with_context(|| format!("creating config directory: {}", config_dir.display()))?;
    std::fs::write(config_path, contents)
        .with_context(|| format!("writing config file: {}", config_path.display()))?;

    info!("Generated config at {}", config_path.display());
    Ok(config_path.to_path_buf())
}

/// Find the config file using the lookup chain.
///
/// Lookup order:
/// 1. Explicit path (--config flag)
/// 2. The config `make build` wrote beside this binary (not when `FCVM_CONFIG_DIR` is set)
/// 3. SUDO_USER's config (when running with sudo, use invoking user's config)
/// 4. XDG user config (~/.config/fcvm/rootfs-config.toml)
/// 5. System config (/etc/fcvm/rootfs-config.toml)
/// 6. Next to binary (development)
///    6b. Current working directory (for test runners like nextest)
/// 7. ERROR (no embedded fallback)
pub fn find_config_file(explicit_path: Option<&str>) -> Result<PathBuf> {
    find_config_file_with(explicit_path, std::env::var_os("FCVM_CONFIG_DIR"))
}

/// The chain, with the `FCVM_CONFIG_DIR` override already read. A parameter
/// for the same reason [`fcvm_config_dir_from`] takes one.
fn find_config_file_with(
    explicit_path: Option<&str>,
    config_dir_override: Option<std::ffi::OsString>,
) -> Result<PathBuf> {
    find_config_file_for(
        explicit_path,
        config_dir_override,
        std::env::current_exe().ok(),
    )
}

/// The chain for the binary at `exe`.
fn find_config_file_for(
    explicit_path: Option<&str>,
    config_dir_override: Option<std::ffi::OsString>,
    exe: Option<PathBuf>,
) -> Result<PathBuf> {
    // 1. Explicit --config
    if let Some(path) = explicit_path {
        let p = PathBuf::from(path);
        if !p.exists() {
            bail!("Config file not found: {}", path);
        }
        return Ok(p);
    }

    // 1b. A --config recorded earlier in this process. Missing is an error, not a
    // reason to fall back: silently reading a different file is the failure this
    // whole path exists to remove.
    if let Some(p) = EXPLICIT_CONFIG.get() {
        if !p.exists() {
            bail!("Config file not found: {}", p.display());
        }
        return Ok(p.clone());
    }

    // 2. FCVM_CONFIG_DIR — an explicit per-run override (test isolation). It
    // outranks SUDO_USER because it is set deliberately for THIS process while
    // SUDO_USER is ambient: a sudoed test run must read its per-run config,
    // not the invoking user's ~/.config/fcvm. A set-but-invalid override
    // (relative path) is an error, not a fallback — silently reading a
    // different file is the failure this chain exists to remove.
    if config_dir_override.is_some() {
        let config_dir = fcvm_config_dir_from(config_dir_override.clone())?;
        let p = config_dir.join(CONFIG_FILE);
        if p.exists() {
            return Ok(p);
        }
        // Not generated yet: continue past SUDO_USER (ambient, would be the
        // wrong file by definition when an override is set) to the shared
        // system/development fallbacks below.
    }

    // 2b. The config `make build` wrote beside this binary. It is this checkout's own,
    // where the user-wide file is whichever checkout wrote it last (#2288), so it outranks
    // the user and SUDO_USER configs. Skipped when an override is set, as they are.
    if config_dir_override.is_none() {
        if let Some(p) = exe.as_deref().and_then(build_config_path_beside) {
            if p.exists() {
                return Ok(p);
            }
        }
    }

    // 3. SUDO_USER's config (when running with sudo). Skipped entirely when an
    // FCVM_CONFIG_DIR override is set — see above.
    if config_dir_override.is_none() {
        if let Ok(sudo_user) = std::env::var("SUDO_USER") {
            // Get the invoking user's home directory
            match nix::unistd::User::from_name(&sudo_user) {
                Ok(Some(user)) => {
                    let p = user.dir.join(".config/fcvm").join(CONFIG_FILE);
                    if p.exists() {
                        return Ok(p);
                    }
                }
                Ok(None) => {
                    tracing::debug!("SUDO_USER '{}' not found in passwd database", sudo_user);
                }
                Err(e) => {
                    tracing::debug!("Failed to lookup SUDO_USER '{}': {}", sudo_user, e);
                }
            }
        }
    }

    // 4. Default user config dir (XDG); FCVM_CONFIG_DIR-set case handled above.
    if let Ok(config_dir) = fcvm_config_dir_from(config_dir_override) {
        let p = config_dir.join(CONFIG_FILE);
        if p.exists() {
            return Ok(p);
        }
    }

    // 4. System config
    let system = Path::new("/etc/fcvm").join(CONFIG_FILE);
    if system.exists() {
        return Ok(system);
    }

    // 5. Next to binary (development)
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            // Check next to binary
            let p = exe_dir.join(CONFIG_FILE);
            if p.exists() {
                return Ok(p);
            }
            // Check parent directories (for development)
            for parent in &[".", "..", "../.."] {
                let p = exe_dir.join(parent).join(CONFIG_FILE);
                if p.exists() {
                    return p.canonicalize().context("canonicalizing config path");
                }
            }
        }
    }

    // 5b. Current working directory (for test runners like nextest)
    if let Ok(cwd) = std::env::current_dir() {
        let p = cwd.join(CONFIG_FILE);
        if p.exists() {
            return p.canonicalize().context("canonicalizing config path");
        }
    }

    // 6. Error with helpful message
    bail!(
        "No rootfs config found.\n\n\
         Searched:\n  \
         ~/.config/fcvm/{}\n  \
         /etc/fcvm/{}\n  \
         <binary-dir>/{}\n  \
         <cwd>/{}\n\n\
         Generate the default config with:\n  \
         fcvm setup --generate-config",
        CONFIG_FILE,
        CONFIG_FILE,
        CONFIG_FILE,
        CONFIG_FILE
    );
}

/// Cached parsed rootfs config keyed by file identity so repeated `load_config`
/// calls within one process avoid re-reading, hashing, and TOML-parsing an
/// unchanged file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfigFileStamp {
    path: PathBuf,
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl ConfigFileStamp {
    fn from_metadata(path: PathBuf, meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            path,
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

struct CachedConfig {
    stamp: ConfigFileStamp,
    parsed: (Plan, String, String),
}

static CONFIG_CACHE: std::sync::Mutex<Vec<CachedConfig>> = std::sync::Mutex::new(Vec::new());

/// Load and parse the config file
pub fn load_config(explicit_path: Option<&str>) -> Result<(Plan, String, String)> {
    load_config_with_cache(explicit_path, &CONFIG_CACHE, || {})
}

fn load_config_with_cache(
    explicit_path: Option<&str>,
    cache: &std::sync::Mutex<Vec<CachedConfig>>,
    on_parse: impl FnOnce(),
) -> Result<(Plan, String, String)> {
    let config_path = find_config_file(explicit_path)?;
    if let Ok(meta) = std::fs::metadata(&config_path) {
        let stamp = ConfigFileStamp::from_metadata(config_path.clone(), &meta);
        let guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = guard.iter().find(|entry| entry.stamp == stamp) {
            return Ok(cached.parsed.clone());
        }
    }
    on_parse();
    let mut file = std::fs::File::open(&config_path)
        .with_context(|| format!("reading config file: {}", config_path.display()))?;
    let stamp = file
        .metadata()
        .ok()
        .map(|meta| ConfigFileStamp::from_metadata(config_path.clone(), &meta));
    let mut config_content = String::new();
    std::io::Read::read_to_string(&mut file, &mut config_content)
        .with_context(|| format!("reading config file: {}", config_path.display()))?;

    // Compute SHA256 of config content (first 12 chars for image naming)
    let config_sha = compute_sha256(config_content.as_bytes());
    let config_sha_short = config_sha[..12].to_string();

    let mut config: Plan = toml::from_str(&config_content)
        .with_context(|| format!("parsing config file: {}", config_path.display()))?;

    // A profile may override the VMM selection. Otherwise the explicit default
    // profile inherits the global Firecracker build just like every cold boot.
    apply_default_firecracker_config(&mut config);
    apply_libseccomp_config(&mut config);
    apply_vmm_artifacts(&mut config);

    let arch = config_arch();
    if config
        .kernel_profiles
        .get("default")
        .and_then(|profiles| profiles.get(arch))
        .is_none()
    {
        bail!("rootfs config must define [kernel_profiles.default.{arch}] for this architecture");
    }

    info!(
        config_file = %config_path.display(),
        config_sha = %config_sha_short,
        "loaded rootfs config"
    );

    let parsed = (config, config_sha, config_sha_short);
    if let Some(stamp) = stamp {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard
            .iter_mut()
            .find(|entry| entry.stamp.path == stamp.path)
        {
            *existing = CachedConfig {
                stamp,
                parsed: parsed.clone(),
            };
        } else {
            if guard.len() >= 16 {
                guard.remove(0);
            }
            guard.push(CachedConfig {
                stamp,
                parsed: parsed.clone(),
            });
        }
    }
    Ok(parsed)
}

/// Resolve the Firecracker binary for the rootfs setup VM.
///
/// Order: `FCVM_FIRECRACKER_BIN`, then the Firecracker fcvm built for this
/// kernel profile. The environment variable is a deliberate override, so it
/// wins. The profile's binary is the one fcvm goes on to run VMs with. PATH is
/// never searched: a system-wide Firecracker is not one of fcvm's builds.
async fn setup_vm_firecracker_bin(profile_name: &str) -> Result<PathBuf> {
    // Resolving a profile's Firecracker reads the config and fails when the
    // profile names a build this host has not made. An override wins outright,
    // so it must not be able to trip over that work.
    let profile_firecracker = if std::env::var_os("FCVM_FIRECRACKER_BIN").is_some() {
        None
    } else {
        profile_firecracker_for_setup_vm(profile_name).await?
    };
    setup_vm_firecracker_bin_from(profile_firecracker)
}

/// The Firecracker `fcvm setup` built for the setup VM's kernel profile.
///
/// A profile that configures no Firecracker of its own (the btrfs profile, for
/// one) falls back to the default profile, which config loading hands the
/// global `[firecracker]` build. `podman run` picks a profile's Firecracker the
/// same way, in `runtime_config_from_kernel_profiles`.
async fn profile_firecracker_for_setup_vm(profile_name: &str) -> Result<Option<PathBuf>> {
    let mut names = vec![profile_name];
    if profile_name != "default" {
        names.push("default");
    }
    for name in names {
        let Some(profile) = get_kernel_profile(name)? else {
            continue;
        };
        if let Some(path) =
            crate::setup::kernel::get_configured_firecracker_for_profile(&profile, name).await?
        {
            info!(
                firecracker_bin = %path.display(),
                profile = %name,
                "setup VM uses the Firecracker built for this profile"
            );
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// The resolution order, with the profile's Firecracker already looked up.
/// Split out from [`setup_vm_firecracker_bin`] so the order is asserted
/// without a config file or an assets directory.
///
/// This reads the process-global the order depends on and hands it to
/// [`setup_vm_firecracker_bin_resolved`], which is the whole rule as a pure
/// function.
fn setup_vm_firecracker_bin_from(profile_firecracker: Option<PathBuf>) -> Result<PathBuf> {
    setup_vm_firecracker_bin_resolved(
        std::env::var_os("FCVM_FIRECRACKER_BIN"),
        profile_firecracker,
    )
}

/// `FCVM_FIRECRACKER_BIN`, then the profile's Firecracker.
fn setup_vm_firecracker_bin_resolved(
    env_override: Option<std::ffi::OsString>,
    profile_firecracker: Option<PathBuf>,
) -> Result<PathBuf> {
    if let Some(path) = env_override {
        let p = PathBuf::from(&path);
        if !p.exists() {
            bail!("FCVM_FIRECRACKER_BIN={} does not exist", p.display());
        }
        return Ok(p);
    }
    if let Some(path) = profile_firecracker {
        return Ok(path);
    }
    bail!("no Firecracker is configured: rootfs-config.toml has no [firecracker] section and no kernel profile names a firecracker_repo; add one, or set FCVM_FIRECRACKER_BIN")
}

/// Apply the global Firecracker selection to explicit default profiles.
///
/// A profile-level repository is an intentional override, so its repository,
/// branch, and commit remain untouched. Otherwise all three come from
/// `[firecracker]`; the commit travels with the repository so a profile build
/// keeps the full Firecracker identity that `setup` verifies.
fn apply_default_firecracker_config(plan: &mut Plan) {
    let Some(firecracker) = plan.firecracker.as_ref() else {
        return;
    };
    let Some(default_profiles) = plan.kernel_profiles.get_mut("default") else {
        return;
    };

    for profile in default_profiles.values_mut() {
        if profile.firecracker_repo.is_none() {
            profile.firecracker_repo = Some(firecracker.repo.clone());
            profile.firecracker_branch = Some(firecracker.branch.clone());
            profile.firecracker_commit = Some(firecracker.commit.clone());
        }
    }
}

/// Give every kernel profile the `[libseccomp]` pin its Firecracker is built
/// against.
///
/// The archive is linked into Firecracker's build script, which compiles the
/// seccomp policy into the binary, so the pin is part of the binary's name
/// (`compute_firecracker_sha_for_fields`). Setup and launch both name the binary
/// from the profile, and a profile that carried no pin would name another one.
fn apply_libseccomp_config(plan: &mut Plan) {
    let libseccomp = plan.libseccomp.clone();
    for profile in plan
        .kernel_profiles
        .values_mut()
        .flat_map(|profiles| profiles.values_mut())
    {
        profile.firecracker_libseccomp = libseccomp.clone();
    }
}

/// Give every kernel profile, and the Cloud Hypervisor config, the `[vmm_artifacts]`
/// table, so the setup step that builds a VMM can look for its published build.
fn apply_vmm_artifacts(plan: &mut Plan) {
    let artifacts = plan.vmm_artifacts.clone();
    for profile in plan
        .kernel_profiles
        .values_mut()
        .flat_map(|profiles| profiles.values_mut())
    {
        profile.vmm_artifacts = artifacts.clone();
    }
    if let Some(ch) = plan.cloud_hypervisor.as_mut() {
        ch.artifacts = artifacts;
    }
}

/// Load the discovered config path used by runtime helpers.
pub fn load_plan() -> Result<(Plan, String, String)> {
    load_config(None)
}

/// Get the arch name used in config files ("arm64" or "amd64")
pub(crate) fn config_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    }
}

/// Get a kernel profile by name for the current architecture.
///
/// Looks up kernel_profiles.{name}.{arch} (e.g., kernel_profiles.nested.arm64).
/// Returns the profile config if found, or None if not defined.
pub fn get_kernel_profile(name: &str) -> Result<Option<KernelProfile>> {
    let (plan, _, _) = load_plan()?;
    let arch = config_arch();
    Ok(plan
        .kernel_profiles
        .get(name)
        .and_then(|arch_profiles| arch_profiles.get(arch))
        .cloned())
}

/// Whether kernel profile `name` boots a kernel that fcvm's own config names: the config
/// built into this binary, not a `[guest] kernel`, a URL, a file or a build of the user's.
pub fn profile_kernel_is_fcvms(name: &str) -> Result<bool> {
    let (plan, _, _) = load_plan()?;
    Ok(kernel_is_embedded(&plan, name, config_arch()))
}

fn kernel_is_embedded(plan: &Plan, name: &str, arch: &str) -> bool {
    if name == "default" && plan.guest.kernel.is_some() {
        return false;
    }
    let of = |plan: &Plan| plan.kernel_profiles.get(name)?.get(arch).cloned();
    let Some(profile) = of(plan) else {
        return false;
    };
    if profile.inherits_kernel() {
        return name != "default" && kernel_is_embedded(plan, "default", arch);
    }
    let Some(own) = toml::from_str::<Plan>(EMBEDDED_CONFIG)
        .ok()
        .and_then(|plan| of(&plan))
    else {
        return false;
    };
    // Every key that says which kernel setup fetches or builds.
    fn keys(p: &KernelProfile) -> impl PartialEq + '_ {
        (
            &p.kernel_url,
            &p.kernel_archive_path,
            &p.kernel_local_path,
            &p.kernel_version,
            &p.kernel_repo,
            &p.build_inputs,
            &p.kernel_sha,
            &p.kernel_artifact_sha256,
            &p.base_config_url,
            &p.kernel_config,
            &p.patches_dir,
        )
    }
    let same = keys(&profile) == keys(&own);
    same
}

/// The running host kernel's release (`uname -r`) when kernel profile `name` (None:
/// "default") runs KVM in its guest (`KernelProfile::guest_kvm`), else None. A snapshot of
/// such a guest restores only under the host kernel that took it.
pub fn guest_kvm_host_kernel(name: Option<&str>) -> Result<Option<String>> {
    let Some(profile) = get_kernel_profile(name.unwrap_or("default"))? else {
        return Ok(None);
    };
    if !profile.guest_kvm {
        return Ok(None);
    }
    Ok(Some(host_kernel_release()?))
}

/// The running host kernel's release, as `uname -r` prints it.
pub fn host_kernel_release() -> Result<String> {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .context("reading /proc/sys/kernel/osrelease")?;
    Ok(release.trim().to_string())
}

/// The Firecracker commit this fcvm build's own config (the one `fcvm setup --generate-config`
/// writes) pins for kernel profile `name` on this architecture. A host whose active config
/// pins another commit is running an older or newer config than the binary.
pub fn embedded_profile_firecracker_commit(name: &str) -> Option<String> {
    embedded_commit_in(EMBEDDED_CONFIG, name, config_arch())
}

/// The Firecracker commit the active config pins for kernel profile `name` on this
/// architecture, resolved as `embedded_profile_firecracker_commit` resolves this build's.
pub fn configured_profile_firecracker_commit(name: &str) -> Result<Option<String>> {
    let (plan, _, _) = load_plan()?;
    Ok(profile_commit_in(&plan, name, config_arch()))
}

fn embedded_commit_in(config: &str, name: &str, arch: &str) -> Option<String> {
    // Parsed as a loaded config is, so a default profile inherits the global Firecracker.
    let mut plan: Plan = toml::from_str(config).ok()?;
    apply_default_firecracker_config(&mut plan);
    profile_commit_in(&plan, name, arch)
}

/// A profile's own Firecracker commit, or, for a profile that names no Firecracker
/// repository of its own, the default profile's: the build it runs.
fn profile_commit_in(plan: &Plan, name: &str, arch: &str) -> Option<String> {
    let profile = plan.kernel_profiles.get(name)?.get(arch)?;
    if profile.firecracker_repo.is_some() {
        return profile.firecracker_commit.clone();
    }
    plan.kernel_profiles
        .get("default")?
        .get(arch)?
        .firecracker_commit
        .clone()
}

/// Resolve rootfs filesystem type from CLI override and kernel profile name.
///
/// Priority: explicit CLI `--rootfs-type` flag > kernel profile config > None (ext4 default).
/// Used by both `setup` and `podman run` commands.
pub fn resolve_rootfs_type(
    cli_rootfs_type: Option<&crate::cli::RootfsType>,
    kernel_profile_name: &str,
) -> Option<String> {
    // CLI override wins
    if let Some(rt) = cli_rootfs_type {
        return match rt {
            crate::cli::RootfsType::Btrfs => Some("btrfs".to_string()),
            crate::cli::RootfsType::Ext4 => None,
        };
    }

    // Read from kernel profile config
    if let Ok(Some(profile)) = get_kernel_profile(kernel_profile_name) {
        return profile.rootfs_type;
    }

    None
}

/// Detect kernel profile from kernel path.
///
/// Checks if the kernel filename matches a configured profile name.
/// Returns the profile name if matched.
pub fn detect_kernel_profile(kernel_path: &Path) -> Option<String> {
    let name = kernel_path.file_name()?.to_str()?;

    // Load config to get all profile names
    if let Ok((config, _, _)) = load_config(None) {
        for profile_name in config.kernel_profiles.keys() {
            // Check if filename contains the profile name
            if name.contains(profile_name) {
                return Some(profile_name.clone());
            }
        }
    }

    None
}

/// Get the active kernel profile from env var or auto-detection
///
/// Checks FCVM_KERNEL_PROFILE first, then tries to detect from kernel path.
pub fn get_active_kernel_profile(kernel_path: Option<&Path>) -> Result<Option<KernelProfile>> {
    // First check env var
    if let Ok(profile_name) = std::env::var("FCVM_KERNEL_PROFILE") {
        if let Some(profile) = get_kernel_profile(&profile_name)? {
            info!(profile = %profile_name, "using kernel profile from FCVM_KERNEL_PROFILE");
            return Ok(Some(profile));
        } else {
            warn!(profile = %profile_name, "FCVM_KERNEL_PROFILE specified but profile not found in config");
        }
    }

    // Then try auto-detection from kernel path
    if let Some(path) = kernel_path {
        if let Some(profile_name) = detect_kernel_profile(path) {
            if let Some(profile) = get_kernel_profile(&profile_name)? {
                info!(profile = %profile_name, path = %path.display(), "auto-detected kernel profile from path");
                return Ok(Some(profile));
            }
        }
    }

    Ok(None)
}

/// Compute SHA256 of bytes, return hex string
pub fn compute_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

// ============================================================================
// Public API
// ============================================================================

/// Ensure rootfs exists, creating if needed (NO ROOT REQUIRED)
///
/// The rootfs is named after the generated setup script SHA256: layer2-{script_sha}.raw
/// If the script changes (due to plan changes), a new rootfs is created automatically.
///
/// Layer 2 creation flow (all rootless):
/// 1. Download Ubuntu cloud image (qcow2)
/// 2. Convert to raw with qemu-img
/// 3. Expand to 10GB with truncate
/// 4. Download packages
/// 5. Create initrd with embedded packages
/// 6. Boot VM with initrd to install packages (no network needed)
/// 6. Wait for VM to shut down
/// 7. Rename to layer2-{sha}.raw
///
/// NOTE: fc-agent is NOT included in Layer 2. It will be injected per-VM at boot time.
/// Layer 2 only contains packages (podman, crun, etc.).
///
/// If `allow_create` is false, bail if rootfs doesn't exist.
pub async fn ensure_rootfs(allow_create: bool, rootfs_type: Option<&str>) -> Result<PathBuf> {
    let (plan, _plan_sha_full, _plan_sha_short) = load_plan()?;

    if let Some(given) = &plan.guest.rootfs {
        anyhow::ensure!(
            rootfs_type != Some("btrfs"),
            "[guest] rootfs is an ext4 disk, and this kernel profile boots a btrfs one"
        );
        let stored =
            super::guest_files::in_store(given, paths::rootfs_dir(), "given-", ".raw").await?;
        super::guest_files::ensure_runtime(&stored, given)?;
        return Ok(stored);
    }

    // Generate all scripts and compute hash of the complete init script
    let setup_script = generate_setup_script(&plan);
    let install_script = generate_install_script();
    let init_script = generate_init_script(&install_script, &setup_script);
    let download_script = generate_download_script(&plan);

    // Hash the complete init script + download script + rootfs_type. The setup
    // kernel is deliberately excluded: it executes the initrd but is never
    // installed into Layer 2, so changing its release cannot change rootfs
    // contents and must not churn a multi-gigabyte rootfs artifact.
    // Any change to:
    // - init logic, install script, or setup script
    // - download method (podman image, codename, packages)
    // - rootfs filesystem type (ext4 vs btrfs)
    // invalidates the cache
    let mut combined = init_script.clone();
    combined.push_str("\n# DOWNLOAD_SCRIPT:\n");
    combined.push_str(&download_script);
    combined.push_str("\n# FC_AGENT_SERVICE:\n");
    combined.push_str(FC_AGENT_SERVICE);
    combined.push_str("\n# FC_AGENT_SERVICE_STRACE:\n");
    combined.push_str(FC_AGENT_SERVICE_STRACE);
    // An image made before it was rewritten in few extents (#2546) is built again once.
    combined.push_str("\n# LAYOUT: rewritten in few extents before publication\n");
    if let Some(fs_type) = rootfs_type {
        combined.push_str("\n# ROOTFS_TYPE: ");
        combined.push_str(fs_type);
    }
    let script_sha = compute_sha256(combined.as_bytes());
    let script_sha_short = &script_sha[..12];

    let rootfs_dir = paths::rootfs_dir();
    // Different rootfs types use different cache filenames
    let rootfs_path = if rootfs_type == Some("btrfs") {
        rootfs_dir.join(format!("layer2-{}-btrfs.raw", script_sha_short))
    } else {
        rootfs_dir.join(format!("layer2-{}.raw", script_sha_short))
    };
    let lock_file = rootfs_dir.join(".rootfs-creation.lock");

    // If rootfs exists for this script, return it
    if rootfs_path.exists() {
        info!(
            path = %rootfs_path.display(),
            script_sha = %script_sha_short,
            "rootfs exists for current script (using cached)"
        );
        return Ok(rootfs_path);
    }

    // Bail if creation not allowed
    if !allow_create {
        bail!("Rootfs not found. Run 'fcvm setup' first, or use --setup flag.");
    }

    // Acquire lock to prevent concurrent rootfs creation
    info!("acquiring rootfs creation lock");
    let flock = super::lock_store_dir(&lock_file, "rootfs creation").await?;

    // Check again after acquiring lock
    if rootfs_path.exists() {
        info!(
            path = %rootfs_path.display(),
            "rootfs exists (created by another process)"
        );
        flock.unlock().map_err(|(_, err)| err).ok();
        return Ok(rootfs_path);
    }

    // Create the rootfs
    info!(
        script_sha = %script_sha_short,
        "creating Layer 2 rootfs (first-time may take 5-15 minutes)"
    );

    // Log the generated script for debugging
    debug!("generated setup script:\n{}", setup_script);

    let temp_rootfs = super::StoreTemp::new(&rootfs_path)?;
    let result = match create_layer2_rootless(
        &plan,
        script_sha_short,
        &setup_script,
        temp_rootfs.path(),
        rootfs_type,
    )
    .await
    {
        Ok(()) => {
            // Every clone reflinks this image, and a reflink costs one item per extent of
            // it: the setup VM's writes leave thousands (#2546).
            let image = temp_rootfs.path().to_path_buf();
            let rewrite = tokio::task::spawn_blocking(move || {
                crate::storage::disk::write_contiguously(&image)
            })
            .await
            .context("rewriting the Layer 2 rootfs")
            .and_then(|done| done.context("syncing the Layer 2 rootfs"));
            match rewrite {
                Ok(Some(rewrite)) => {
                    info!(
                        extents_before = rewrite.before,
                        extents_after = rewrite.after,
                        uncompressed = rewrite.uncompressed,
                        "rewrote the Layer 2 rootfs in few extents"
                    );
                    temp_rootfs.publish(&rootfs_path, "rootfs").await
                }
                Ok(None) => {
                    warn!("the store does not rewrite the Layer 2 rootfs in few extents; clones of it reflink every extent the setup left");
                    temp_rootfs.publish(&rootfs_path, "rootfs").await
                }
                // Not published: the image's data may not be on disk.
                Err(error) => Err(error),
            }
        }
        Err(err) => Err(err),
    };
    if result.is_ok() {
        info!(
            path = %rootfs_path.display(),
            script_sha = %script_sha_short,
            "Layer 2 rootfs creation complete"
        );
    }

    // Release lock. Deliberately leave the lock file in place (matching the kernel
    // and initrd locks): unlinking it lets a process still blocked in flock() on the
    // old inode and a new arrival that re-creates the path both "hold" the lock at
    // the same time, allowing two concurrent rootfs builds to clobber each other.
    flock
        .unlock()
        .map_err(|(_, err)| err)
        .context("releasing rootfs creation lock")?;

    result?;
    Ok(rootfs_path)
}

/// Find the fc-agent binary for per-VM injection
///
/// fc-agent is NOT included in Layer 2 (the base rootfs). Instead, it is
/// injected per-VM at boot time via initrd. This function is used to locate
/// the binary for that injection.
///
/// `make build` puts fc-agent beside fcvm in the build's profile directory, and an
/// install puts them side by side too. Search order:
/// 1. The fc-agent of this process's build ([`crate::cargo_layout::find_build_binary`]):
///    beside this executable, or, for a test binary, in the profile directory Cargo
///    built it in
/// 2. FC_AGENT_PATH environment variable
pub fn find_fc_agent_binary() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("getting current executable path")?;
    find_fc_agent_binary_for(&exe, std::env::var_os("FC_AGENT_PATH").map(PathBuf::from))
}

pub(crate) fn find_fc_agent_binary_for(exe: &Path, from_env: Option<PathBuf>) -> Result<PathBuf> {
    let build = match crate::cargo_layout::find_build_binary(exe, "fc-agent") {
        Ok(path) => return Ok(path),
        Err(error) => error,
    };
    if let Some(path) = from_env {
        if path.exists() {
            return Ok(path);
        }
    }
    Err(build
        .context("fc-agent binary not found, and FC_AGENT_PATH names none. Build with: make build"))
}

// ============================================================================
// fc-agent Initrd Creation
// ============================================================================

/// The fc-agent systemd service unit file content
/// Supports optional strace via kernel cmdline parameter fc_agent_strace=1
const FC_AGENT_SERVICE: &str = r#"[Unit]
Description=fcvm guest agent for container orchestration
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/fc-agent
Restart=on-failure
RestartSec=1
# Send stdout/stderr to serial console so fcvm host can see fc-agent logs
StandardOutput=journal+console
StandardError=journal+console
# Delegate cgroup control so podman can use pids/memory/cpu controllers
Delegate=yes
# The agent's death ends the agent only. The container runs in this unit's cgroup,
# so the default (control-group) killed it and its conmon with the agent; the agent
# systemd starts next takes the container over (#2158).
KillMode=process
# The agent runs in agent/ and starts podman in container/ beside it. podman takes
# over the cgroup it starts in (a runtime/ child, controllers enabled), and systemd
# cannot start a restarted agent in a cgroup that has controllers enabled.
DelegateSubgroup=agent
# The egress proxy's listening sockets are kept here while the agent is restarted, so a
# connection the guest makes meanwhile waits for the next agent instead of being refused
# (fc-agent/src/fdstore.rs). The agent sends them with sd_notify, from its main process.
FileDescriptorStoreMax=4
NotifyAccess=main

[Install]
WantedBy=multi-user.target
"#;

/// The fc-agent systemd service unit file with strace enabled
const FC_AGENT_SERVICE_STRACE: &str = r#"[Unit]
Description=fcvm guest agent for container orchestration (with strace)
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/fc-agent-strace-wrapper
Restart=on-failure
RestartSec=1
# Send stdout/stderr directly to kernel console (/dev/ttyS0).
# Do NOT use journal+console — journald crashes after snapshot restore.
# Delegate cgroup control so podman can use pids/memory/cpu controllers
Delegate=yes
# As in FC_AGENT_SERVICE: the container outlives the agent (#2158).
KillMode=process
DelegateSubgroup=agent
StandardOutput=console
StandardError=console

[Install]
WantedBy=multi-user.target
"#;

/// The init script for the initrd
/// This runs before the real init, copies fc-agent to the rootfs, then switches root
const INITRD_INIT_SCRIPT: &str = r#"#!/bin/busybox sh
# fc-agent injection initrd
# This runs before systemd, copies fc-agent to the rootfs, then switch_root

# Install busybox applets
/bin/busybox mkdir -p /bin /sbin /proc /sys /dev /newroot
/bin/busybox --install -s /bin
/bin/busybox --install -s /sbin

# Mount essential filesystems
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev

# Parse kernel cmdline to find root device and debug flags
ROOT=""
FC_AGENT_STRACE=""
for param in $(cat /proc/cmdline); do
    case "$param" in
        root=*)
            ROOT="${param#root=}"
            ;;
        fc_agent_strace=1)
            FC_AGENT_STRACE="1"
            echo "fc-agent strace debugging ENABLED"
            ;;
    esac
done

if [ -z "$ROOT" ]; then
    echo "ERROR: No root= parameter found in kernel cmdline"
    exec /bin/sh
fi

# Handle /dev/vda1 style paths
case "$ROOT" in
    /dev/*)
        # Wait for device to appear
        for i in 1 2 3 4 5; do
            if [ -b "$ROOT" ]; then
                break
            fi
            echo "Waiting for $ROOT..."
            sleep 1
        done
        ;;
esac

# Mount the real root filesystem
echo "Mounting $ROOT as real root..."
# ext4 reads all its block bitmaps ahead in the background after a mount. A startup snapshot
# is taken meanwhile, and every clone then did the rest, writing about 0.9 MiB. The allocator
# reads the ones it needs itself. A root that is not ext4 is mounted by the second command.
mount -t ext4 -o rw,no_prefetch_block_bitmaps "$ROOT" /newroot 2>/dev/null ||
    mount -o rw "$ROOT" /newroot

if [ ! -d /newroot/usr ]; then
    echo "ERROR: Failed to mount root filesystem"
    exec /bin/sh
fi

# Copy fc-agent binary
echo "Installing fc-agent..."
cp /fc-agent /newroot/usr/local/bin/fc-agent
chmod 755 /newroot/usr/local/bin/fc-agent

# Copy service file (use strace version if debugging enabled)
if [ -n "$FC_AGENT_STRACE" ]; then
    echo "Installing fc-agent with strace wrapper..."
    cp /fc-agent.service.strace /newroot/etc/systemd/system/fc-agent.service
    # Create wrapper script that tees strace to both file and serial console
    cat > /newroot/usr/local/bin/fc-agent-strace-wrapper << 'STRACE_WRAPPER'
#!/bin/bash
# Write strace output to both file and serial console (/dev/console)
# This ensures we see crash info in Firecracker serial output
exec strace -f -o >(tee /tmp/fc-agent.strace > /dev/console 2>&1) /usr/local/bin/fc-agent "$@"
STRACE_WRAPPER
    chmod 755 /newroot/usr/local/bin/fc-agent-strace-wrapper
else
    cp /fc-agent.service /newroot/etc/systemd/system/fc-agent.service
fi

# Enable the service (create symlink)
mkdir -p /newroot/etc/systemd/system/multi-user.target.wants
ln -sf ../fc-agent.service /newroot/etc/systemd/system/multi-user.target.wants/fc-agent.service

echo "fc-agent installed successfully"

# Install a systemd service that tells the host, on a guest `reboot`, to relaunch
# the VM in place (disk-only-clone semantics) instead of terminating.
#
# It is WantedBy=reboot.target, so it is pulled in ONLY on reboot — never on
# poweroff/halt (those isolate to poweroff.target/halt.target). It is ordered
# Before=systemd-reboot.service so it runs while the full rootfs is still mounted
# and the fc-agent binary + vsock are available — crucially BEFORE systemd pivots
# to the finalrd shutdown ramdisk (a system-shutdown hook would run in that
# minimal ramdisk, where /usr/local/bin/fc-agent does not exist).
#
# fc-agent's own post-container shutdown uses `poweroff -f`, which never reaches
# reboot.target, so a normal shutdown never emits the reboot signal.
cat > /newroot/etc/systemd/system/fcvm-reboot-notify.service << 'REBOOTUNIT'
[Unit]
Description=Signal fcvm host of reboot intent (relaunch in place)
DefaultDependencies=no
Before=systemd-reboot.service reboot.target shutdown.target
[Service]
Type=oneshot
ExecStart=/usr/local/bin/fc-agent --notify-reboot
TimeoutStartSec=5
[Install]
WantedBy=reboot.target
REBOOTUNIT
mkdir -p /newroot/etc/systemd/system/reboot.target.wants
ln -sf ../fcvm-reboot-notify.service \
    /newroot/etc/systemd/system/reboot.target.wants/fcvm-reboot-notify.service

# Also ensure MMDS route config exists (in case setup script failed)
mkdir -p /newroot/etc/systemd/network/10-eth0.network.d
if [ ! -f /newroot/etc/systemd/network/10-eth0.network.d/mmds.conf ]; then
    echo "Adding MMDS route config..."
    cat > /newroot/etc/systemd/network/10-eth0.network.d/mmds.conf << 'MMDSCONF'
[Route]
Destination=169.254.169.254/32
Scope=link
MMDSCONF
fi

# Also create the base network config if missing
if [ ! -f /newroot/etc/systemd/network/10-eth0.network ]; then
    echo "Adding base network config..."
    cat > /newroot/etc/systemd/network/10-eth0.network << 'NETCONF'
[Match]
Name=eth0

[Network]
KeepConfiguration=yes
NETCONF
fi

# Cleanup
umount /proc
umount /sys
umount /dev

# Switch to the real root and exec init
exec switch_root /newroot /sbin/init
"#;

/// Ensure the fc-agent initrd exists, creating if needed
///
/// The initrd is cached by a combined hash of:
/// - fc-agent binary
/// - init script content (INITRD_INIT_SCRIPT)
/// - service file content (FC_AGENT_SERVICE, FC_AGENT_SERVICE_STRACE)
///
/// This ensures the initrd is regenerated when any of these change.
///
/// Returns the path to the initrd file.
///
/// Uses file locking to prevent race conditions when multiple VMs start
/// simultaneously and all try to create the initrd.
///
/// If `allow_create` is false, bail if initrd doesn't exist.
pub async fn ensure_fc_agent_initrd(allow_create: bool) -> Result<PathBuf> {
    // Find fc-agent binary
    let fc_agent_path = find_fc_agent_binary()?;

    // Combined hash of all initrd contents: sha256(fc-agent bytes ++ init script
    // ++ service files). Reading + hashing the ~4.4MB fc-agent binary costs
    // ~17ms and sits on every VM-launch / clone hot path, so the result is
    // memoised per binary identity (path+mtime+size — the version-cache
    // pattern). The embedded scripts are compile-time constants; their hash
    // goes into the cache namespace so an fcvm rebuild that changes only the
    // scripts can never reuse a stale combined SHA.
    let scripts_sha = {
        let mut scripts = Vec::new();
        scripts.extend_from_slice(INITRD_INIT_SCRIPT.as_bytes());
        scripts.extend_from_slice(FC_AGENT_SERVICE.as_bytes());
        scripts.extend_from_slice(FC_AGENT_SERVICE_STRACE.as_bytes());
        compute_sha256(&scripts)
    };
    let initrd_sha = crate::version_cache::derived(
        &fc_agent_path,
        &format!("initrd-sha:{}", scripts_sha),
        || {
            let mut combined = std::fs::read(&fc_agent_path).with_context(|| {
                format!("reading fc-agent binary at {}", fc_agent_path.display())
            })?;
            combined.extend_from_slice(INITRD_INIT_SCRIPT.as_bytes());
            combined.extend_from_slice(FC_AGENT_SERVICE.as_bytes());
            combined.extend_from_slice(FC_AGENT_SERVICE_STRACE.as_bytes());
            Ok(compute_sha256(&combined))
        },
    )?;
    let initrd_sha_short = &initrd_sha[..12];

    // Check if initrd already exists for this version (fast path, no lock)
    let initrd_dir = paths::initrd_dir();
    let initrd_path = initrd_dir.join(format!("fc-agent-{}.initrd", initrd_sha_short));

    if initrd_path.exists() {
        debug!(
            path = %initrd_path.display(),
            initrd_sha = %initrd_sha_short,
            "using cached fc-agent initrd"
        );
        return Ok(initrd_path);
    }

    // Bail if creation not allowed
    if !allow_create {
        bail!("fc-agent initrd not found. Run 'fcvm setup' first, or use --setup flag.");
    }

    // Acquire exclusive lock to prevent race conditions
    let flock = super::lock_store_dir(
        &initrd_dir.join(format!("fc-agent-{}.lock", initrd_sha_short)),
        "initrd creation",
    )
    .await?;

    // Double-check after acquiring lock - another process may have created it
    if initrd_path.exists() {
        debug!(
            path = %initrd_path.display(),
            initrd_sha = %initrd_sha_short,
            "using cached fc-agent initrd (created by another process)"
        );
        flock
            .unlock()
            .map_err(|(_, err)| err)
            .context("releasing initrd lock")?;
        return Ok(initrd_path);
    }

    info!(
        fc_agent = %fc_agent_path.display(),
        initrd_sha = %initrd_sha_short,
        "creating fc-agent initrd"
    );

    let busybox = std::fs::read(find_busybox()?).context("reading busybox")?;
    let fc_agent = std::fs::read(&fc_agent_path).context("reading fc-agent")?;
    use super::cpio::Entry;
    let archive = super::cpio::newc(&[
        ("bin", Entry::Dir),
        ("sbin", Entry::Dir),
        ("dev", Entry::Dir),
        ("proc", Entry::Dir),
        ("sys", Entry::Dir),
        ("newroot", Entry::Dir),
        ("bin/busybox", Entry::Program(&busybox)),
        ("init", Entry::Program(INITRD_INIT_SCRIPT.as_bytes())),
        ("fc-agent", Entry::Program(&fc_agent)),
        ("fc-agent.service", Entry::File(FC_AGENT_SERVICE.as_bytes())),
        (
            "fc-agent.service.strace",
            Entry::File(FC_AGENT_SERVICE_STRACE.as_bytes()),
        ),
    ]);
    let temp_initrd = super::StoreTemp::new(&initrd_path)?;
    tokio::fs::write(temp_initrd.path(), &archive)
        .await
        .context("writing the initrd")?;

    // Rename to final path (atomic)
    temp_initrd.publish(&initrd_path, "initrd").await?;

    info!(
        path = %initrd_path.display(),
        initrd_sha = %initrd_sha_short,
        "fc-agent initrd created"
    );

    // Release lock (file created successfully)
    flock
        .unlock()
        .map_err(|(_, err)| err)
        .context("releasing initrd lock after creation")?;

    Ok(initrd_path)
}

/// Find busybox binary (prefer static version)
fn find_busybox() -> Result<PathBuf> {
    find_busybox_on(std::env::var_os("PATH").as_deref())
}

/// The busybox in the folders of `path`, the static one first.
fn find_busybox_on(path: Option<&std::ffi::OsStr>) -> Result<PathBuf> {
    ["busybox-static", "busybox"]
        .iter()
        .find_map(|name| which::which_in_global(name, path).ok()?.next())
        .context("busybox not found. Install with: apt-get install busybox-static")
}

// ============================================================================
// Layer 2 Creation (Rootless)
// ============================================================================

/// Convert an ext4 image file to btrfs in-place using btrfs-convert.
///
/// Requires a clean ext4 filesystem (runs e2fsck first).
/// btrfs-convert works on image files, not just block devices.
async fn convert_to_btrfs(image: &super::StoreTemp) -> Result<()> {
    let image_path = image.path();
    // Verify btrfs-convert is available (from btrfs-progs package)
    if which::which("btrfs-convert").is_err() {
        bail!("btrfs-convert not found — install btrfs-progs: apt-get install btrfs-progs");
    }

    // e2fsck first — btrfs-convert requires a clean ext4 filesystem
    let e2fsck_output = image
        .command("e2fsck")?
        .args(["-f", "-y", path_to_str(image_path)?])
        .output()
        .await
        .context("e2fsck before btrfs-convert")?;
    // e2fsck exit codes: 0=clean, 1=corrected, 2=corrected+reboot needed, >=4=uncorrectable
    if e2fsck_output.status.code().unwrap_or(255) >= 4 {
        bail!(
            "e2fsck found uncorrectable errors: {}",
            String::from_utf8_lossy(&e2fsck_output.stderr)
        );
    }

    let output = image
        .command("btrfs-convert")?
        .arg(path_to_str(image_path)?)
        .output()
        .await
        .context("running btrfs-convert")?;

    if !output.status.success() {
        bail!(
            "btrfs-convert failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    info!("rootfs converted from ext4 to btrfs");
    Ok(())
}

/// Create Layer 2 rootfs without requiring root
///
/// NOTE: fc-agent is NOT included - it will be injected per-VM at boot time.
async fn create_layer2_rootless(
    plan: &Plan,
    script_sha_short: &str,
    script: &str,
    output_path: &Path,
    rootfs_type: Option<&str>,
) -> Result<()> {
    // Step 1: Download cloud image (cached by URL)
    let cloud_image = download_cloud_image(plan).await?;

    // Step 2: Convert qcow2 to raw (no root required!)
    info!("converting qcow2 to raw format (no root required)");
    // Intermediates beside the output, unique to this builder like it and removed
    // when they drop.
    let full_disk = super::StoreTemp::new(output_path)?;
    let full_disk_path = full_disk.path();
    let output = full_disk
        .command("qemu-img")?
        .args([
            "convert",
            "-f",
            "qcow2",
            "-O",
            "raw",
            path_to_str(&cloud_image)?,
            path_to_str(full_disk_path)?,
        ])
        .output()
        .await
        .context("running qemu-img convert")?;

    if !output.status.success() {
        bail!(
            "qemu-img convert failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Step 3: Extract partition 1 (root filesystem) using fdisk and dd
    // This avoids GPT partition table issues with Firecracker
    info!("extracting root partition from GPT disk (no root required)");
    let partition = super::StoreTemp::new(output_path)?;
    let partition_path = partition.path();

    // Get partition info using sfdisk
    let output = full_disk
        .command("sfdisk")?
        .args(["-J", path_to_str(full_disk_path)?])
        .output()
        .await
        .context("getting partition info")?;

    if !output.status.success() {
        bail!("sfdisk failed: {}", String::from_utf8_lossy(&output.stderr));
    }

    // Parse sfdisk JSON output to find partition 1
    #[derive(serde::Deserialize)]
    struct SfdiskOutput {
        partitiontable: PartitionTable,
    }
    #[derive(serde::Deserialize)]
    struct PartitionTable {
        partitions: Vec<Partition>,
    }
    #[derive(serde::Deserialize)]
    struct Partition {
        node: String,
        start: u64,
        size: u64,
        #[serde(rename = "type")]
        ptype: String,
    }

    let sfdisk_output: SfdiskOutput =
        serde_json::from_slice(&output.stdout).context("parsing sfdisk JSON output")?;

    // Find the Linux filesystem partition (type ends with 0FC63DAF-8483-4772-8E79-3D69D8477DE4 or similar)
    let root_part = sfdisk_output
        .partitiontable
        .partitions
        .iter()
        .find(|p| p.ptype.contains("0FC63DAF") || p.node.ends_with("1"))
        .ok_or_else(|| anyhow::anyhow!("Could not find root partition in GPT disk"))?;

    info!(
        partition = %root_part.node,
        start_sector = root_part.start,
        size_sectors = root_part.size,
        "found root partition"
    );

    // Extract partition using dd (sector size is 512 bytes)
    let output = partition
        .command("dd")?
        .args([
            &format!("if={}", path_to_str(full_disk_path)?),
            &format!("of={}", path_to_str(partition_path)?),
            "bs=512",
            &format!("skip={}", root_part.start),
            &format!("count={}", root_part.size),
            "status=progress",
        ])
        .output()
        .await
        .context("extracting partition with dd")?;

    if !output.status.success() {
        bail!("dd failed: {}", String::from_utf8_lossy(&output.stderr));
    }

    // Remove full disk image (no longer needed)
    drop(full_disk);

    // Step 4: Expand the extracted partition to 10GB
    info!("expanding partition to {}", LAYER2_SIZE);
    let output = partition
        .command("truncate")?
        .args(["-s", LAYER2_SIZE, path_to_str(partition_path)?])
        .output()
        .await
        .context("expanding partition")?;

    if !output.status.success() {
        bail!(
            "truncate failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Resize the ext4 filesystem to fill the partition
    info!("resizing ext4 filesystem");
    let _output = partition
        .command("e2fsck")?
        .args(["-f", "-y", path_to_str(partition_path)?])
        .output()
        .await
        .context("running e2fsck")?;
    // e2fsck may return non-zero even on success (exit code 1 = errors corrected)

    let output = partition
        .command("resize2fs")?
        .args([path_to_str(partition_path)?])
        .output()
        .await
        .context("running resize2fs")?;

    if !output.status.success() {
        bail!(
            "resize2fs failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Step 4a: Read the cloud image's dpkg status while it is still ext4, so the
    // package download resolves against what the image has installed (#1759).
    let image_dpkg_status = read_image_dpkg_status(partition_path).await?;

    // Step 4b: Convert ext4 to btrfs if requested (before setup VM boot)
    if rootfs_type == Some("btrfs") {
        info!("converting rootfs from ext4 to btrfs");
        convert_to_btrfs(&partition).await?;
    }

    // Step 5: Download packages on host (host has network!)
    let packages_dir = download_packages(plan, &image_dpkg_status).await?;

    // Step 6: Create initrd for Layer 2 setup with embedded packages
    // The initrd runs before systemd and:
    // - Mounts rootfs at /newroot
    // - Copies packages from initrd to rootfs
    // - Runs dpkg -i to install packages
    // - Runs the setup script
    // - Powers off
    // Packages are embedded in the initrd (no second disk needed)
    let install_script = generate_install_script();

    let setup_initrd = create_layer2_setup_initrd(&install_script, script, &packages_dir).await?;

    // Step 7: Boot VM with initrd to run setup
    // Boots a partition (ext4 or btrfs) with root=/dev/vda
    // Uses btrfs kernel profile when rootfs is btrfs (needs CONFIG_BTRFS_FS)
    info!(
        script_sha = %script_sha_short,
        "booting VM with setup initrd (packages embedded)"
    );

    boot_vm_for_setup(partition_path, &setup_initrd, rootfs_type).await?;

    // Step 8: Rename to the output path
    partition.publish(output_path, "rootfs partition").await?;

    info!("Layer 2 creation complete (packages embedded in initrd)");
    Ok(())
}

/// Create a Layer 2 setup initrd with embedded packages
///
/// This creates a busybox-based initrd that:
/// 1. Mounts /dev/vda (rootfs) at /newroot
/// 2. Copies packages from /packages (embedded in initrd) to rootfs
/// 3. Runs dpkg -i to install packages inside rootfs
/// 4. Runs the setup script
/// 5. Powers off the VM
///
/// Packages are embedded directly in the initrd, so the setup kernel does not
/// need ISO9660 or SquashFS support and no second disk is required.
/// Copies what the setup VM installs from /mnt/packages into the initrd's packages directory:
/// every .deb, and the container runtime archive. Returns how many files it copied.
async fn copy_setup_packages(packages_dir: &Path, dest_dir: &Path) -> Result<usize> {
    let mut entries = tokio::fs::read_dir(packages_dir).await?;
    let mut count = 0;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.extension().map(|e| e == "deb").unwrap_or(false)
            || entry.file_name() == CONTAINER_RUNTIME_FILE
        {
            tokio::fs::copy(&path, dest_dir.join(entry.file_name())).await?;
            count += 1;
        }
    }
    Ok(count)
}

async fn create_layer2_setup_initrd(
    install_script: &str,
    setup_script: &str,
    packages_dir: &Path,
) -> Result<PathBuf> {
    info!("creating Layer 2 setup initrd with embedded packages");

    // Use UID in path to avoid permission conflicts between root and non-root
    let uid = unsafe { libc::getuid() };
    let temp_dir = PathBuf::from(format!("/tmp/fcvm-layer2-initrd-{}", uid));
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    crate::paths::ensure_dir_async(&temp_dir).await?;

    // Create the init script that runs before systemd
    let init_script = generate_init_script(install_script, setup_script);

    // Write init script
    let init_path = temp_dir.join("init");
    tokio::fs::write(&init_path, &init_script).await?;

    // Make init executable
    let output = Command::new("chmod")
        .args(["755", path_to_str(&init_path)?])
        .output()
        .await
        .context("making init executable")?;

    if !output.status.success() {
        bail!(
            "Failed to chmod init: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Copy busybox static binary (prefer busybox-static if available)
    let busybox_src = find_busybox()?;
    let busybox_dst = temp_dir.join("bin").join("busybox");
    crate::paths::ensure_dir_async(temp_dir.join("bin")).await?;
    tokio::fs::copy(&busybox_src, &busybox_dst)
        .await
        .context("copying busybox")?;

    let output = Command::new("chmod")
        .args(["755", path_to_str(&busybox_dst)?])
        .output()
        .await
        .context("making busybox executable")?;

    if !output.status.success() {
        bail!(
            "Failed to chmod busybox: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Copy packages into initrd
    let initrd_packages_dir = temp_dir.join("packages");
    crate::paths::ensure_dir_async(&initrd_packages_dir).await?;

    let package_count = copy_setup_packages(packages_dir, &initrd_packages_dir).await?;
    info!(count = package_count, "embedded packages in initrd");

    // Create the initrd using cpio
    // Use bash with pipefail so cpio errors aren't masked by gzip success
    let initrd_path = temp_dir.join("initrd.cpio.gz");
    let cpio_output = Command::new("bash")
        .args([
            "-c",
            &format!(
                "set -o pipefail && cd {} && find . | cpio -o -H newc | gzip > {}",
                temp_dir.display(),
                initrd_path.display()
            ),
        ])
        .output()
        .await
        .context("creating initrd cpio archive")?;

    if !cpio_output.status.success() {
        bail!(
            "Failed to create initrd: stdout={}, stderr={}",
            String::from_utf8_lossy(&cpio_output.stdout),
            String::from_utf8_lossy(&cpio_output.stderr)
        );
    }

    // Log initrd size
    if let Ok(meta) = tokio::fs::metadata(&initrd_path).await {
        let size_mb = meta.len() as f64 / 1024.0 / 1024.0;
        info!(path = %initrd_path.display(), size_mb = format!("{:.1}", size_mb), "Layer 2 setup initrd created");
    }

    Ok(initrd_path)
}

/// How the package-download container reaches the Ubuntu archive: environment, read-only
/// bind mounts (host path, container path), and shell run before the download script.
/// None of it is part of the download script, so the rootfs hash does not depend on the
/// host's proxy.
#[derive(Debug, Default, PartialEq)]
struct AptTransport {
    env: Vec<(String, String)>,
    mounts: Vec<(PathBuf, String)>,
    prelude: String,
}

/// The host's CA bundle, for apt to verify the archive over HTTPS: the ubuntu image has
/// no ca-certificates.
fn host_ca_bundle() -> Option<PathBuf> {
    [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
}

/// Where the container sees the host's CA bundle.
const CONTAINER_CA_BUNDLE: &str = "/run/fcvm-host-ca.crt";

/// How apt reaches the archive through the host's proxy, if one is set.
///
/// The archive's sources are http:// URLs, and apt sends a plain-HTTP request to a proxy
/// as an absolute-form GET, which a proxy that only tunnels refuses (405 Method Not
/// Allowed). Every forward proxy tunnels (CONNECT), so apt fetches the archive over
/// HTTPS through the proxy (`https_proxy`, else `http_proxy`) and verifies it against the
/// host's CA bundle. The packages are the same bytes either way: apt checks them against
/// the archive's signed index.
///
/// Without a CA bundle apt cannot verify HTTPS, so it keeps the http:// sources and uses
/// the proxy for both schemes, as before.
fn apt_transport(
    http_proxy: Option<&str>,
    https_proxy: Option<&str>,
    ca_bundle: Option<PathBuf>,
) -> AptTransport {
    let Some(tunnel) = https_proxy.or(http_proxy) else {
        return AptTransport::default();
    };
    let Some(ca_bundle) = ca_bundle else {
        warn!(
            "no host CA bundle found; apt fetches the archive over http:// through the proxy, \
             which a proxy that only tunnels refuses"
        );
        let plain = http_proxy.or(https_proxy).unwrap_or(tunnel);
        let env = [
            ("http_proxy", plain),
            ("HTTP_PROXY", plain),
            ("https_proxy", tunnel),
            ("HTTPS_PROXY", tunnel),
        ]
        .into_iter()
        .map(|(name, proxy)| (name.to_string(), proxy.to_string()))
        .collect();
        return AptTransport {
            env,
            ..Default::default()
        };
    };
    // The download script writes 99proxy from $http_proxy when it is set; this file
    // sorts after it, so its https proxy is the one apt uses.
    let prelude = format!(
        "sed -i 's#http://#https://#g' /etc/apt/sources.list.d/*.sources\n\
         cat > /etc/apt/apt.conf.d/99zz-fcvm-transport <<'FCVM_APT_TRANSPORT'\n\
         Acquire::https::Proxy \"{tunnel}\";\n\
         Acquire::https::CaInfo \"{CONTAINER_CA_BUNDLE}\";\n\
         FCVM_APT_TRANSPORT\n"
    );
    AptTransport {
        env: vec![
            ("https_proxy".to_string(), tunnel.to_string()),
            ("HTTPS_PROXY".to_string(), tunnel.to_string()),
        ],
        mounts: vec![(ca_bundle, CONTAINER_CA_BUNDLE.to_string())],
        prelude,
    }
}

/// What decides the package set, as the name of its cache directory: the script that runs in
/// the container (codename, package list, container runtime archive), the container image, the architecture
/// and the cloud image's dpkg status. The rootfs type, the init and setup scripts and the fc-agent
/// services change what is done with the packages, not which are downloaded, so the default and
/// the btrfs rootfs share one set.
fn package_set_key(plan: &Plan, image_dpkg_status: &[u8]) -> String {
    let inputs = format!(
        "image ubuntu:{}\narch {}\ndpkg-status {}\nscript\n{}",
        plan.base.codename,
        std::env::consts::ARCH,
        compute_sha256(image_dpkg_status),
        generate_download_script(plan)
    );
    compute_sha256(inputs.as_bytes())[..12].to_string()
}

/// Attempts of the package download container before setup fails.
const PACKAGE_DOWNLOAD_ATTEMPTS: u32 = 3;

/// How long one attempt of the package download container may run before it is stopped and
/// retried: `FCVM_PACKAGE_DOWNLOAD_ATTEMPT_SECS`, default [`PACKAGE_ATTEMPT_DEFAULT_SECS`].
/// apt retries its own failed fetches inside the container (`apt_retry`); this limit covers an
/// attempt that stops making progress without failing.
fn package_download_attempt_limit() -> std::time::Duration {
    let secs = std::env::var("FCVM_PACKAGE_DOWNLOAD_ATTEMPT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(PACKAGE_ATTEMPT_DEFAULT_SECS);
    std::time::Duration::from_secs(secs)
}
/// Ten times a measured healthy attempt: 26 s on a c8g.12xlarge (arm64) with a fresh store,
/// pulling ubuntu:noble included (`make setup-default`, 2026-11-27). A CI attempt that stalled
/// spent 8.7 min with its disks idle. With the conmon rebuild, healthy CI attempts on an empty
/// store took 31 to 42 s on arm64 and 33 to 51 s on x86_64 (13 Host, Host-Root and Container
/// jobs of 3bd362eb7 and 11bcd530e, 2026-12-12), so the limit is 5.1 times the slowest.
const PACKAGE_ATTEMPT_DEFAULT_SECS: u64 = 260;

/// How one streamed run ended.
#[derive(Debug)]
pub(crate) struct StreamedRun {
    /// The exit status, or `None` when the run reached its limit and was killed.
    pub status: Option<std::process::ExitStatus>,
    /// The last lines of its stdout and stderr, oldest first.
    pub tail: Vec<String>,
    pub elapsed: std::time::Duration,
    /// How long each phase the command marked took, and which one was running when it
    /// ended ([`PhaseClock::report`]), when the command marks its phases.
    pub phases: Option<String>,
}

/// Times the phases a command marks with [`PHASE_MARKER`] lines, as the lines arrive.
#[derive(Debug, Default)]
pub(crate) struct PhaseClock {
    finished: Vec<(String, std::time::Duration)>,
    running: Option<(String, std::time::Instant)>,
}

impl PhaseClock {
    /// Note `line`, which arrived at `now`. A marker ends the running phase and starts the
    /// one it names; the phase `done` ends the last one.
    pub(crate) fn line(&mut self, line: &str, now: std::time::Instant) {
        let Some(name) = line.strip_prefix(PHASE_MARKER) else {
            return;
        };
        if let Some((previous, started)) = self.running.take() {
            self.finished.push((previous, now - started));
        }
        let name = name.trim();
        if name != "done" {
            self.running = Some((name.to_string(), now));
        }
    }

    /// Each finished phase with its duration, then the phase still running at `now` and for
    /// how long, e.g. `apt-update 2.1s, package-download 44.0s; conmon-build-dep was running
    /// for 210.4s`. `None` when no phase was marked.
    pub(crate) fn report(&self, now: std::time::Instant) -> Option<String> {
        if self.finished.is_empty() && self.running.is_none() {
            return None;
        }
        let mut out = self
            .finished
            .iter()
            .map(|(name, took)| format!("{name} {:.1}s", took.as_secs_f64()))
            .collect::<Vec<_>>()
            .join(", ");
        if let Some((name, started)) = &self.running {
            if !out.is_empty() {
                out.push_str("; ");
            }
            out.push_str(&format!(
                "{name} was running for {:.1}s",
                (now - *started).as_secs_f64()
            ));
        }
        Some(out)
    }
}

/// [`run_streamed`] for a command that marks its phases: the run carries the report of
/// [`PhaseClock`] as of when the command ended or was stopped.
pub(crate) async fn run_streamed_phases(
    command: Command,
    limit: std::time::Duration,
    mut sink: impl FnMut(&str),
) -> Result<StreamedRun> {
    let mut clock = PhaseClock::default();
    let mut run = run_streamed(command, limit, |line| {
        clock.line(line, std::time::Instant::now());
        sink(line);
    })
    .await?;
    run.phases = clock.report(std::time::Instant::now());
    Ok(run)
}

/// Lines of output a [`StreamedRun`] keeps for an error message.
const STREAMED_TAIL_LINES: usize = 40;

/// Run `command` with each line of its stdout and stderr handed to `sink` as it arrives, and
/// kill it when it runs longer than `limit`.
pub(crate) async fn run_streamed(
    mut command: Command,
    limit: std::time::Duration,
    mut sink: impl FnMut(&str),
) -> Result<StreamedRun> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let started = std::time::Instant::now();
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting the command")?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        let tx = tx.clone();
        readers.push(tokio::spawn(async move {
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx.send(line);
            }
        }));
    }
    if let Some(err) = child.stderr.take() {
        let tx = tx.clone();
        readers.push(tokio::spawn(async move {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx.send(line);
            }
        }));
    }
    drop(tx);
    let mut tail = std::collections::VecDeque::with_capacity(STREAMED_TAIL_LINES);
    let mut keep = |line: String, sink: &mut dyn FnMut(&str)| {
        sink(&line);
        if tail.len() == STREAMED_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
    };
    let deadline = tokio::time::sleep(limit);
    tokio::pin!(deadline);
    let mut streaming = true;
    let status = loop {
        tokio::select! {
            line = rx.recv(), if streaming => match line {
                Some(line) => keep(line, &mut sink),
                None => streaming = false,
            },
            status = child.wait() => break Some(status.context("waiting for the command")?),
            _ = &mut deadline => break None,
        }
    };
    if status.is_none() {
        let _ = child.kill().await;
    }
    // What the command wrote before it ended. A descendant that kept the pipes open cannot
    // hold this past a few seconds.
    let drain = async {
        while let Some(line) = rx.recv().await {
            keep(line, &mut sink);
        }
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), drain).await;
    for reader in readers {
        reader.abort();
    }
    Ok(StreamedRun {
        status,
        tail: tail.into_iter().collect(),
        elapsed: started.elapsed(),
        phases: None,
    })
}

/// The exit status of a `podman run` that failed before its container ran: an image that could
/// not be pulled, say.
const PODMAN_NEVER_RAN: i32 = 125;

/// Run `one`, a container, up to `attempts` times, until a run of the container ends on its own
/// (with any exit status) before its limit. A run that reached its limit is reported by name,
/// with its last output, and run again; when the last attempt reached it, the error says so. A
/// container podman could not run is tried again after attempt*10 s, and the last attempt's
/// status is returned. `limit` and `limit_var` (the variable that sets it) are only for the
/// messages: `one` applies the limit.
async fn run_attempts<T, F, Fut>(
    what: &str,
    attempts: u32,
    limit: std::time::Duration,
    limit_var: &str,
    mut one: F,
) -> Result<(u32, StreamedRun, T)>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<(StreamedRun, T)>>,
{
    for attempt in 1..=attempts {
        let (run, held) = one(attempt).await?;
        let never_ran = run.status.and_then(|s| s.code()) == Some(PODMAN_NEVER_RAN);
        if run.status.is_some() && (!never_ran || attempt == attempts) {
            return Ok((attempt, run, held));
        }
        let last_lines = run.tail.join("\n");
        if never_ran {
            let wait = std::time::Duration::from_secs(u64::from(attempt) * 10);
            warn!(
                attempt,
                attempts,
                "{what} attempt {attempt}/{attempts} did not start its container; trying again in \
                 {}s. Its output ended with:\n{last_lines}",
                wait.as_secs()
            );
            drop(held);
            tokio::time::sleep(wait).await;
            continue;
        }
        let phases = run
            .phases
            .as_deref()
            .map(|p| format!(" Phases: {p}."))
            .unwrap_or_default();
        if attempt == attempts {
            bail!(
                "{what} ran past its {}s limit ({limit_var}) in the last of its {attempts} attempts and \
                 was stopped.{phases} That attempt's output ended with:\n{last_lines}",
                limit.as_secs()
            );
        }
        warn!(
            attempt,
            attempts,
            "{what} attempt {attempt}/{attempts} ran past its {}s limit ({limit_var}) and was \
             stopped; trying again.{phases} Its output ended with:\n{last_lines}",
            limit.as_secs()
        );
    }
    bail!("{what}: no attempts were allowed")
}

/// Download all required .deb packages on the host
///
/// Returns the path to the packages directory (not an ISO).
/// Packages will be embedded directly in the initrd.
///
/// NOTE: fc-agent is NOT included - it will be injected per-VM at boot time.
async fn download_packages(plan: &Plan, image_dpkg_status: &[u8]) -> Result<PathBuf> {
    let cache_dir = paths::cache_dir();
    let packages_dir = cache_dir.join(format!(
        "packages-{}",
        package_set_key(plan, image_dpkg_status)
    ));

    // If packages directory already exists with .deb files, use it.
    // The directory is populated under a temp name and renamed into place only
    // after the download succeeds, so its existence implies a complete set.
    if packages_dir.exists() {
        if count_debs(&packages_dir).await > 0 {
            info!(path = %packages_dir.display(), "using cached packages directory");
            println!("  ✓ Packages ready (cached): {}", packages_dir.display());
            return Ok(packages_dir);
        }
        // The publish below never produces a directory without packages, and a
        // rename cannot replace a directory that holds entries.
        let _ = tokio::fs::remove_dir_all(&packages_dir).await;
    }

    let status_sha = &compute_sha256(image_dpkg_status)[..12];
    crate::paths::ensure_dir_async(&cache_dir).await?;
    super::give_store_entry_to_invoker(&cache_dir);
    // The status file the container reads, removed when it drops.
    let status_file = super::StoreTemp::new(&cache_dir.join(format!("dpkg-status-{status_sha}")))?;
    tokio::fs::write(status_file.path(), image_dpkg_status)
        .await
        .context("writing the cloud image's dpkg status for the package download")?;

    let codename = &plan.base.codename;
    let container_image = format!("ubuntu:{}", codename);
    let download_script = generate_download_script(plan);
    // The download step reads the packages the runtime's libraries need from its archive, and
    // hands the archive to the setup VM with the packages.
    let runtime_archive =
        super::container_runtime::ensure(&paths::assets_dir(), &plan.vmm_artifacts).await?;
    let transport = apt_transport(
        std::env::var("http_proxy")
            .or_else(|_| std::env::var("HTTP_PROXY"))
            .ok()
            .as_deref(),
        std::env::var("https_proxy")
            .or_else(|_| std::env::var("HTTPS_PROXY"))
            .ok()
            .as_deref(),
        host_ca_bundle(),
    );
    let limit = package_download_attempt_limit();

    let (attempt, run, download) = run_attempts(
        "the package download",
        PACKAGE_DOWNLOAD_ATTEMPTS,
        limit,
        "FCVM_PACKAGE_DOWNLOAD_ATTEMPT_SECS",
        |attempt| {
            let transport = &transport;
            let container_image = &container_image;
            let download_script = &download_script;
            let runtime_archive = &runtime_archive;
            let status_file = status_file.path();
            let packages_dir = &packages_dir;
            async move {
                // Each attempt downloads into a temp directory of its own, renamed to the
                // final cache path only on success. An interrupted, failed or stopped attempt
                // never leaves a partial package set at the content-addressed path, and the
                // temp is removed when it drops unpublished.
                let download = super::StoreTemp::new(packages_dir)?;
                crate::paths::ensure_dir_async(download.path()).await?;
                let container = format!("fcvm-packages-{}", uuid::Uuid::new_v4().simple());
                let mut command = download.command("podman")?;
                let mut podman_args = vec![
                    "run".to_string(),
                    "--rm".to_string(),
                    format!("--name={container}"),
                    "--cgroups=disabled".to_string(),
                    "--network=host".to_string(),
                ];
                for (name, value) in &transport.env {
                    super::container_env(&mut command, &mut podman_args, name, value);
                }
                for (host, guest) in &transport.mounts {
                    podman_args
                        .extend(["-v".to_string(), format!("{}:{guest}:ro", host.display())]);
                }
                podman_args.extend([
                    "-v".to_string(),
                    format!("{}:{IMAGE_DPKG_STATUS}:ro", status_file.display()),
                    "-v".to_string(),
                    format!(
                        "{}:{CONTAINER_RUNTIME_MOUNT}:ro",
                        runtime_archive.display()
                    ),
                    "-v".to_string(),
                    format!("{}:/packages", download.path().display()),
                    container_image.clone(),
                    "bash".to_string(),
                    "-c".to_string(),
                    format!("{}{download_script}", transport.prelude),
                ]);
                info!(
                    codename = %codename,
                    attempt,
                    attempts = PACKAGE_DOWNLOAD_ATTEMPTS,
                    limit_secs = limit.as_secs(),
                    "downloading .deb packages using container"
                );
                println!(
                    "  → Downloading packages for Ubuntu {codename} (attempt {attempt}/{PACKAGE_DOWNLOAD_ATTEMPTS}, limit {}s)...",
                    limit.as_secs()
                );
                command.args(&podman_args);
                // Printed, not logged: setup's log filter hides info, and a stalled download
                // has to show where it stopped.
                let run =
                    run_streamed_phases(command, limit, |line| println!("    [packages] {line}"))
                        .await
                        .context("downloading packages with podman")?;
                if run.status.is_none() {
                    // The killed client leaves its container running.
                    // Through the temp, like every helper spawned while it exists: the
                    // helper holds the temp's owner lock (#1316).
                    if let Ok(mut rm) = download.command("podman") {
                        let _ = rm
                            .args(["rm", "--force", "--time=0", &container])
                            .output()
                            .await;
                    }
                }
                Ok((run, download))
            }
        },
    )
    .await?;
    let last_lines = run.tail.join("\n");
    let phases = run.phases.as_deref().unwrap_or("none marked");
    let status = run
        .status
        .expect("run_attempts returns a run that ended on its own");
    if !status.success() {
        bail!(
            "Package download failed (podman exited with {:?}). Phases: {phases}. Its output \
             ended with:\n{last_lines}",
            status.code()
        );
    }
    info!(attempt, phases, "package download finished");
    println!("  ✓ Package download phases: {phases}");
    let count = count_debs(download.path()).await;
    if count == 0 {
        bail!("No packages downloaded; the output ended with:\n{last_lines}");
    }

    // Atomically publish the completed download as the cache directory. When
    // another VM sharing the store published the same set first, its directory
    // is kept and this one removed. The .deb files inside may stay root-owned
    // after a sudo run; that is fine, because the handed-back parent directory is what
    // governs a rootless run's ability to read, replace, or unlink them.
    download
        .publish(&packages_dir, "downloaded packages")
        .await?;
    info!(
        path = %packages_dir.display(),
        count,
        attempt,
        elapsed_secs = run.elapsed.as_secs(),
        "packages downloaded"
    );
    println!(
        "  ✓ Packages ready: {} ({count} packages, attempt {attempt}, {}s)",
        packages_dir.display(),
        run.elapsed.as_secs()
    );
    Ok(packages_dir)
}

/// The number of .deb files directly in `dir`, 0 when it cannot be read.
async fn count_debs(dir: &Path) -> usize {
    let mut count = 0;
    if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.path().extension().is_some_and(|e| e == "deb") {
                count += 1;
            }
        }
    }
    count
}

/// The cloud image's `/var/lib/dpkg/status`, read from its ext4 root partition
/// with debugfs (no mount, no root).
async fn read_image_dpkg_status(partition: &Path) -> Result<Vec<u8>> {
    let output = Command::new("debugfs")
        .args(["-R", "cat /var/lib/dpkg/status", path_to_str(partition)?])
        .output()
        .await
        .context("running debugfs to read the cloud image's dpkg status")?;
    check_image_dpkg_status(output.status.success(), output.stdout, &output.stderr)
}

/// debugfs exits 0 when the path is missing and says so only on stderr, so the
/// content itself has to show it is a dpkg status file.
fn check_image_dpkg_status(success: bool, stdout: Vec<u8>, stderr: &[u8]) -> Result<Vec<u8>> {
    if !success || !stdout.starts_with(b"Package: ") {
        bail!(
            "could not read /var/lib/dpkg/status from the cloud image (debugfs exit ok={success}, \
             {} bytes read): {}",
            stdout.len(),
            String::from_utf8_lossy(stderr).trim()
        );
    }
    Ok(stdout)
}

/// Download cloud image (cached by URL hash)
async fn download_cloud_image(plan: &Plan) -> Result<PathBuf> {
    let cache_dir = paths::cache_dir();
    crate::paths::ensure_dir_async(&cache_dir)
        .await
        .context("creating cache directory")?;
    super::give_store_entry_to_invoker(&cache_dir);

    // Get arch-specific config
    let arch_config = match std::env::consts::ARCH {
        "x86_64" => &plan.base.amd64,
        "aarch64" => &plan.base.arm64,
        other => bail!("unsupported architecture: {}", other),
    };

    let arch_name = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };

    // Cache by URL hash - changing URL triggers re-download
    let url_hash = &compute_sha256(arch_config.url.as_bytes())[..12];
    let image_path = cache_dir.join(format!(
        "ubuntu-{}-{}-{}.img",
        plan.base.version, arch_name, url_hash
    ));

    // If cached, use it
    if image_path.exists() {
        info!(path = %image_path.display(), "using cached cloud image");
        return Ok(image_path);
    }

    // Download
    info!(
        url = %arch_config.url,
        "downloading Ubuntu cloud image (this may take several minutes)"
    );

    let temp = super::StoreTemp::new(&image_path)?;

    // -f makes curl fail on HTTP errors instead of saving the error page as the
    // image; -S still prints the error despite --progress-bar.
    let output = temp
        .command("curl")?
        .args([
            "-fSL",
            "-o",
            path_to_str(temp.path())?,
            "--progress-bar",
            &arch_config.url,
        ])
        .status()
        .await
        .context("downloading cloud image")?;

    if !output.success() {
        bail!(
            "curl failed to download cloud image from {}",
            arch_config.url
        );
    }

    // Rename to final path
    temp.publish(&image_path, "downloaded cloud image").await?;

    info!(
        path = %image_path.display(),
        "cloud image downloaded"
    );

    Ok(image_path)
}

/// Boot a Firecracker VM to run the Layer 2 setup initrd
///
/// This boots with an initrd that has packages embedded:
/// - Mounts rootfs (/dev/vda) at /newroot
/// - Copies packages from /packages (in initrd RAM) to rootfs
/// - Runs dpkg -i to install packages inside rootfs via chroot
/// - Runs the setup script
/// - Powers off when complete
///
/// Only one disk is needed because packages are embedded in the initrd; the
/// setup kernel does not need ISO9660 or SquashFS support.
async fn boot_vm_for_setup(
    disk_path: &Path,
    initrd_path: &Path,
    rootfs_type: Option<&str>,
) -> Result<()> {
    use std::time::Duration;
    use tokio::time::timeout;

    // The setup VM does not support confinement: under a host's `required` mode it is
    // refused here, before this function creates anything.
    let decision = crate::confine::resolve(&layer2_setup_confinement_request())?;

    // Create a temporary directory for this setup VM
    // Use UID in path to avoid permission conflicts between root and non-root
    let uid = unsafe { libc::getuid() };
    let temp_dir = PathBuf::from(format!("/tmp/fcvm-layer2-setup-{}", uid));
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    crate::paths::ensure_dir_async(&temp_dir).await?;

    let api_socket = temp_dir.join("firecracker.sock");
    let log_path = temp_dir.join("firecracker.log");

    // Create log file (Firecracker requires it to exist)
    std::fs::File::create(&log_path).context("creating Firecracker log file")?;

    // Find kernel — rootfs_type ("btrfs") matches the kernel profile name by convention.
    // Falls back to "default" profile for ext4 rootfs.
    let kernel_profile_name = rootfs_type.unwrap_or("default");
    let kernel_path = crate::setup::kernel::ensure_kernel(kernel_profile_name, true, false).await?;

    // Create serial console output file
    let serial_path = temp_dir.join("serial.log");
    let serial_file =
        std::fs::File::create(&serial_path).context("creating serial console file")?;

    // Start Firecracker with serial console output
    info!(
        "starting Firecracker for Layer 2 setup (serial output: {})",
        serial_path.display()
    );
    let firecracker_bin = setup_vm_firecracker_bin(kernel_profile_name).await?;
    let mut fc_cmd = Command::new(&firecracker_bin);
    fc_cmd
        .args([
            "--api-sock",
            path_to_str(&api_socket)?,
            "--log-path",
            path_to_str(&log_path)?,
            "--level",
            "Info",
        ])
        .stdout(serial_file.try_clone().context("cloning serial file")?)
        .stderr(std::process::Stdio::null())
        // Several `?` between here and the wait loop below return without killing the VM.
        // kill_on_drop closes those windows while fcvm is still alive; pdeathsig covers the
        // case where fcvm itself dies without unwinding.
        .kill_on_drop(true);
    // The Layer 2 build boots a VM for MINUTES. Every other VMM spawn in fcvm goes
    // through this helper for PR_SET_PDEATHSIG; this one did not, so a `fcvm setup`
    // that died without running its cleanup (SIGKILL, a cancelled CI job) orphaned a
    // live Firecracker to init. No namespaces here — the setup VM runs on the host
    // network — so the helper installs only the parent-death hook.
    crate::utils::install_namespace_pre_exec(
        &mut fc_cmd,
        &crate::utils::NamespaceParams::new("layer2-setup", decision),
    )?;
    let mut fc_process = fc_cmd.spawn().context("starting Firecracker")?;

    // Wait for socket to be ready
    for _ in 0..50 {
        if api_socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    if !api_socket.exists() {
        fc_process.kill().await.ok();
        bail!("Firecracker API socket not created");
    }

    // Configure VM via API
    let client = crate::firecracker::api::FirecrackerClient::new(api_socket.clone())?;

    // Set boot source - boot from raw partition (ext4 or btrfs, no GPT)
    // The disk IS the filesystem, so use root=/dev/vda directly
    // No cloud-init needed - scripts are injected via initrd
    client
        .set_boot_source(crate::firecracker::api::BootSource {
            kernel_image_path: kernel_path.display().to_string(),
            // Boot with initrd that runs setup before trying to use systemd
            // The initrd handles everything and powers off, so we don't need to worry about systemd
            boot_args: Some("console=ttyS0 reboot=k panic=1 pci=off".to_string()),
            initrd_path: Some(initrd_path.display().to_string()),
        })
        .await?;

    // Add root drive (raw filesystem, no partition table)
    client
        .add_drive(
            "rootfs",
            crate::firecracker::api::Drive::new(
                "rootfs".to_string(),
                disk_path.display().to_string(),
                true,
                false,
                crate::commands::common::firecracker_drive_queue(&firecracker_bin),
                crate::commands::common::firecracker_takes_discard(&firecracker_bin),
            ),
        )
        .await?;

    // No packages drive needed - packages are embedded in the initrd

    // Configure machine (minimal for setup)
    client
        .set_machine_config(crate::firecracker::api::MachineConfig {
            vcpu_count: 2,
            mem_size_mib: 2048, // 2GB for package installation
            smt: Some(false),
            cpu_template: None,
            track_dirty_pages: None,
            huge_pages: None,
            prefault_memory: None,
        })
        .await?;

    // No network needed! Packages are installed from local ISO.

    // Start the VM
    client
        .put_action(crate::firecracker::api::InstanceAction::InstanceStart)
        .await?;
    info!("Layer 2 setup VM started, waiting for completion (this takes several minutes)");

    // Wait for VM to shut down (setup script runs shutdown -h now when done)
    // Timeout after 15 minutes
    let start = std::time::Instant::now();
    let mut last_serial_len = 0usize;
    let result = timeout(Duration::from_secs(900), async {
        loop {
            // Check if Firecracker process has exited
            match fc_process.try_wait() {
                Ok(Some(status)) => {
                    let elapsed = start.elapsed();
                    info!(
                        "Firecracker exited with status: {:?} after {:?}",
                        status, elapsed
                    );
                    return Ok(elapsed);
                }
                Ok(None) => {
                    // Still running, stream serial output to show progress
                    if let Ok(serial_content) = tokio::fs::read_to_string(&serial_path).await {
                        if serial_content.len() > last_serial_len {
                            let new_output = &serial_content[last_serial_len..];
                            for line in new_output.lines() {
                                if !line.trim().is_empty() {
                                    info!(target: "layer2_setup", "{}", line);
                                }
                            }
                            last_serial_len = serial_content.len();
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                Err(e) => {
                    return Err(anyhow::anyhow!("Error checking Firecracker status: {}", e));
                }
            }
        }
    })
    .await;

    // Cleanup
    fc_process.kill().await.ok();

    match result {
        Ok(Ok(elapsed)) => {
            // Check for completion marker in serial output
            let serial_content = tokio::fs::read_to_string(&serial_path)
                .await
                .unwrap_or_default();
            if serial_content.contains("FCVM_SETUP_FAILED") {
                warn!("Setup failed! Serial console output:\n{}", serial_content);
                if let Ok(log_content) = tokio::fs::read_to_string(&log_path).await {
                    warn!("Firecracker log:\n{}", log_content);
                }
                let _ = tokio::fs::remove_dir_all(&temp_dir).await;
                bail!("Layer 2 setup failed (script exited with error - check logs above)");
            }
            if !serial_content.contains("FCVM_SETUP_COMPLETE") {
                warn!("Setup failed! Serial console output:\n{}", serial_content);
                if let Ok(log_content) = tokio::fs::read_to_string(&log_path).await {
                    warn!("Firecracker log:\n{}", log_content);
                }
                let _ = tokio::fs::remove_dir_all(&temp_dir).await;
                bail!("Layer 2 setup failed (no FCVM_SETUP_COMPLETE marker found)");
            }

            let _ = tokio::fs::remove_dir_all(&temp_dir).await;
            info!(
                elapsed_secs = elapsed.as_secs(),
                "Layer 2 setup VM completed successfully"
            );
            Ok(())
        }
        Ok(Err(e)) => {
            let _ = tokio::fs::remove_dir_all(&temp_dir).await;
            Err(e)
        }
        Err(_) => {
            // Print serial log on timeout for debugging
            if let Ok(serial_content) = tokio::fs::read_to_string(&serial_path).await {
                eprintln!(
                    "=== Layer 2 setup VM timed out! Serial console output: ===\n{}",
                    serial_content
                );
            }
            if let Ok(log_content) = tokio::fs::read_to_string(&log_path).await {
                eprintln!("=== Firecracker log: ===\n{}", log_content);
            }
            let _ = tokio::fs::remove_dir_all(&temp_dir).await;
            bail!("Layer 2 setup VM timed out after 15 minutes")
        }
    }
}

/// Helper to convert Path to str
fn path_to_str(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow::anyhow!("path contains invalid UTF-8: {:?}", path))
}

/// The setup VM's confinement request: never asked for by a flag, and refused under a
/// host's `required` mode, with what to do instead.
#[cfg(test)]
pub(crate) fn layer2_setup_request_for_test() -> crate::confine::Request<'static> {
    layer2_setup_confinement_request()
}

fn layer2_setup_confinement_request() -> crate::confine::Request<'static> {
    crate::confine::Request {
        flag: false,
        backend: crate::hypervisor::Backend::Firecracker,
        network: crate::confine::Network::Rootless,
        firecracker_args: None,
        unsupported: Some(
            "fcvm setup's Layer 2 VM runs unconfined; run fcvm setup with confinement off \
             first (it is a one-time step), then start VMs confined",
        ),
        kernel_profile: None,
        passthrough_devices: 0,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_kernel_this_binarys_config_names_is_fcvms() {
        use super::{kernel_is_embedded, KernelProfile, Plan, EMBEDDED_CONFIG};
        fn shipped() -> Plan {
            toml::from_str(EMBEDDED_CONFIG).unwrap()
        }
        fn default_kernel(plan: &mut Plan) -> &mut KernelProfile {
            let arches = plan.kernel_profiles.get_mut("default").unwrap();
            arches.get_mut("amd64").unwrap()
        }
        let is_fcvms = |plan: &Plan, name: &str| kernel_is_embedded(plan, name, "amd64");
        assert!(is_fcvms(&shipped(), "default"));
        assert!(kernel_is_embedded(&shipped(), "default", "arm64"));
        assert!(!is_fcvms(&shipped(), "no-such-profile"));

        let changes: [fn(&mut KernelProfile); 4] = [
            |p| p.kernel_local_path = Some("/elsewhere/vmlinux".into()),
            |p| p.kernel_url = Some("https://example.invalid/kernel.tar".into()),
            |p| p.kernel_config = Some("my.conf".into()),
            |p| p.kernel_version = "6.1".into(),
        ];
        for change in changes {
            let mut plan = shipped();
            change(default_kernel(&mut plan));
            assert!(!is_fcvms(&plan, "default"));
        }

        let mut plan = shipped();
        plan.guest.kernel = Some("/elsewhere/vmlinux".into());
        assert!(!is_fcvms(&plan, "default"));

        // A profile without a kernel of its own boots the default profile's.
        let mut plan = shipped();
        plan.kernel_profiles
            .entry("mine".into())
            .or_default()
            .insert("amd64".into(), KernelProfile::default());
        assert!(is_fcvms(&plan, "mine"));
        default_kernel(&mut plan).kernel_local_path = Some("/elsewhere/vmlinux".into());
        assert!(!is_fcvms(&plan, "mine"));
    }

    /// A container can have busybox on PATH and no `which` program to look it up with.
    #[test]
    fn busybox_is_found_on_path_with_nothing_else_there() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = Some(dir.path().as_os_str());
        assert!(super::find_busybox_on(path).is_err());
        for name in ["busybox", "busybox-static"] {
            let program = dir.path().join(name);
            std::fs::write(&program, "").unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(super::find_busybox_on(path).unwrap(), program);
        }
    }

    /// Regenerating the config (`make build` runs `fcvm setup --generate-config --force`)
    /// keeps a host's required confinement and otherwise writes the embedded config.
    #[test]
    fn regenerating_the_config_never_turns_required_confinement_off() {
        let required = EMBEDDED_CONFIG.replace(
            "[confine]\nmode = \"off\"\n",
            "[confine]\nmode = \"required\"\n",
        );
        let written = super::config_keeping_confinement(Some(&required)).unwrap();
        let plan: Plan = toml::from_str(&written).unwrap();
        assert_eq!(plan.confine.mode, crate::confine::Mode::Required);
        let off = super::config_keeping_confinement(Some(EMBEDDED_CONFIG)).unwrap();
        assert_eq!(off, EMBEDDED_CONFIG);
        assert_eq!(
            super::config_keeping_confinement(None).unwrap(),
            EMBEDDED_CONFIG
        );
        assert!(super::config_keeping_confinement(Some("[confine\n")).is_err());
        // A mode that is neither "off" nor "required" fails closed when loaded; replacing it
        // with the embedded "off" would turn that host unconfined.
        for bad in [
            "[confine]\nmode = \"Required\"\n",
            "[confine]\nmode = \"on\"\n",
            "[confine]\nmode = 1\n",
            "confine = \"required\"\n",
            // A misspelled key read as no mode, and the regenerated config said "off".
            "[confine]\nmdoe = \"required\"\n",
        ] {
            assert!(
                super::config_keeping_confinement(Some(bad)).is_err(),
                "{bad:?} was replaced"
            );
        }
        assert_eq!(
            super::config_keeping_confinement(Some("[confine]\n")).unwrap(),
            EMBEDDED_CONFIG
        );
        assert_eq!(
            super::config_keeping_confinement(Some("[confine]\nallow_seccomp_log = true\n"))
                .unwrap(),
            EMBEDDED_CONFIG
        );
    }

    use super::*;

    /// Every profile whose guest kernel builds KVM (`CONFIG_KVM=y` or `=m`) runs VMs inside
    /// the guest, and its snapshots hold the host kernel's nested virtualization state, so
    /// `guest_kvm` must say so: its snapshots then record the host kernel and refuse another.
    /// Read from each profile's own kernel config, so a new profile cannot miss it; a profile
    /// whose config cannot be read fails the test rather than being skipped.
    #[test]
    fn guest_kvm_marks_exactly_the_profiles_whose_guest_kernel_has_kvm() {
        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut marked = Vec::new();
        for (name, by_arch) in &plan.kernel_profiles {
            for (arch, profile) in by_arch {
                let config = profile
                    .kernel_config
                    .as_deref()
                    .unwrap_or_else(|| panic!("{name}.{arch} names no kernel_config to read"));
                let text = std::fs::read_to_string(repo.join(config))
                    .unwrap_or_else(|e| panic!("{name}.{arch}: {config}: {e}"));
                let kvm = text
                    .lines()
                    .any(|line| matches!(line.trim(), "CONFIG_KVM=y" | "CONFIG_KVM=m"));
                assert_eq!(
                    profile.guest_kvm, kvm,
                    "{name}.{arch}: guest_kvm must say whether {config} builds KVM"
                );
                if kvm {
                    marked.push(format!("{name}.{arch}"));
                }
            }
        }
        for expected in ["phone.amd64", "nested.arm64", "nested.amd64"] {
            assert!(
                marked.iter().any(|m| m == expected),
                "{expected} runs KVM in its guest: {marked:?}"
            );
        }
    }

    /// The commit a build pins for a profile comes from its embedded config, per
    /// architecture, as a loaded config resolves it: a default profile inherits the global
    /// `[firecracker]` commit (review of #1871).
    #[test]
    fn a_profile_with_its_own_firecracker_repository_never_reports_the_default_commit() {
        let mut plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        apply_default_firecracker_config(&mut plan);
        let nested = plan
            .kernel_profiles
            .get_mut("nested")
            .and_then(|by_arch| by_arch.get_mut("arm64"))
            .unwrap();
        nested.firecracker_repo = Some("example/firecracker".into());
        nested.firecracker_commit = None;
        // A repository and a branch without a commit run that branch's head, not the
        // default build.
        assert_eq!(profile_commit_in(&plan, "nested", "arm64"), None);
        assert!(profile_commit_in(&plan, "default", "arm64").is_some());
    }

    #[test]
    fn the_embedded_config_names_each_profiles_firecracker_commit() {
        let mut plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        apply_default_firecracker_config(&mut plan);
        for arch in ["amd64", "arm64"] {
            for (name, by_arch) in &plan.kernel_profiles {
                let Some(profile) = by_arch.get(arch) else {
                    continue;
                };
                let default = plan.kernel_profiles["default"][arch]
                    .firecracker_commit
                    .clone();
                let expected = match profile.firecracker_repo {
                    Some(_) => profile.firecracker_commit.clone(),
                    None => default,
                };
                assert_eq!(
                    embedded_commit_in(EMBEDDED_CONFIG, name, arch),
                    expected,
                    "{name}.{arch}"
                );
            }
        }
        let global = plan.firecracker.as_ref().unwrap().commit.clone();
        assert_eq!(
            embedded_commit_in(EMBEDDED_CONFIG, "default", "amd64"),
            Some(global)
        );
        assert!(embedded_commit_in(EMBEDDED_CONFIG, "phone", "amd64").is_some());
        // nested pins no Firecracker of its own and runs the default build.
        assert_eq!(
            embedded_commit_in(EMBEDDED_CONFIG, "nested", "arm64"),
            embedded_commit_in(EMBEDDED_CONFIG, "default", "arm64")
        );
        assert!(embedded_commit_in(EMBEDDED_CONFIG, "nested", "arm64").is_some());
        assert_eq!(
            embedded_commit_in(EMBEDDED_CONFIG, "no-such-profile", "amd64"),
            None
        );
    }

    /// A [pasta] section without its source archives is refused when the config
    /// loads, not accepted until a pasta build needs them: make build regenerates
    /// the config, and fcvm keeps no older schema (review of #1008).
    #[test]
    fn a_pasta_section_without_its_archive_sources_is_refused() {
        let error = toml::from_str::<PastaConfig>(
            "repo = \"https://passt.top/passt\"\ncommit = \"4e8aa70379a3f3d2c5d4e3b3a1f0e9d8c7b6a5f4\"\n",
        )
        .expect_err("a [pasta] section with only repo and commit");
        assert!(error.to_string().contains("archive_sha256"), "{error}");
    }

    /// Setup builds a profile's Firecracker and launch resolves it, each from a
    /// profile config loading handed out. Every profile carries the `[libseccomp]`
    /// pin after a load, so the two name the same binary, and a profile key of that
    /// name in the file is not read.
    #[test]
    fn every_profile_carries_the_libseccomp_pin_after_a_load() {
        let mut plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        let pin = plan.libseccomp.clone().expect("[libseccomp] is configured");
        assert!(
            plan.kernel_profiles
                .values()
                .flat_map(|profiles| profiles.values())
                .all(|profile| profile.firecracker_libseccomp.is_none()),
            "a profile read a libseccomp pin of its own from the file"
        );
        apply_libseccomp_config(&mut plan);
        let mut profiles = 0;
        for (name, arches) in &plan.kernel_profiles {
            for (arch, profile) in arches {
                assert_eq!(
                    profile.firecracker_libseccomp.as_ref(),
                    Some(&pin),
                    "{name}.{arch}"
                );
                profiles += 1;
            }
        }
        assert!(profiles > 0);

        plan.libseccomp = None;
        apply_libseccomp_config(&mut plan);
        assert!(plan
            .kernel_profiles
            .values()
            .flat_map(|profiles| profiles.values())
            .all(|profile| profile.firecracker_libseccomp.is_none()));
    }

    /// A proxy that only tunnels (CONNECT) answers a plain-HTTP request with 405, so a
    /// proxy given as HTTPS_PROXY alone must not be handed to apt for the archive's
    /// http:// URLs: apt fetches the archive over HTTPS through it, verified against the
    /// host's CA bundle.
    #[test]
    fn apt_reaches_the_archive_over_https_through_a_proxy() {
        let ca = PathBuf::from("/host/ca.crt");
        for (http, https) in [
            (None, Some("http://proxy:3128")),
            (Some("http://proxy:3128"), None),
            (Some("http://plain:8080"), Some("http://proxy:3128")),
        ] {
            let t = apt_transport(http, https, Some(ca.clone()));
            let tunnel = https.or(http).unwrap();
            assert!(
                !t.env
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case("http_proxy")),
                "apt would send plain-HTTP requests to a proxy: {t:?}"
            );
            assert!(
                t.prelude
                    .contains("sed -i 's#http://#https://#g' /etc/apt/sources.list.d/*.sources"),
                "the archive stays on http://: {t:?}"
            );
            assert!(
                t.prelude
                    .contains(&format!("Acquire::https::Proxy \"{tunnel}\";")),
                "apt does not tunnel through {tunnel}: {t:?}"
            );
            assert!(
                t.prelude
                    .contains("Acquire::https::CaInfo \"/run/fcvm-host-ca.crt\";"),
                "{t:?}"
            );
            assert_eq!(
                t.mounts,
                vec![(ca.clone(), "/run/fcvm-host-ca.crt".to_string())]
            );
        }
    }

    /// Without a CA bundle apt keeps the http:// sources, so each scheme keeps the proxy
    /// it had before: its own variable, else the other one.
    #[test]
    fn apt_transport_without_a_ca_bundle_keeps_each_schemes_proxy() {
        let env = |pairs: [(&str, &str); 4]| {
            pairs
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .to_vec()
        };
        let t = apt_transport(Some("http://plain:8080"), Some("http://tunnel:3128"), None);
        assert_eq!(
            t,
            AptTransport {
                env: env([
                    ("http_proxy", "http://plain:8080"),
                    ("HTTP_PROXY", "http://plain:8080"),
                    ("https_proxy", "http://tunnel:3128"),
                    ("HTTPS_PROXY", "http://tunnel:3128"),
                ]),
                ..Default::default()
            }
        );
        let t = apt_transport(None, Some("http://tunnel:3128"), None);
        assert!(
            t.env.iter().all(|(_, value)| value == "http://tunnel:3128") && t.env.len() == 4,
            "{t:?}"
        );
    }

    /// With no proxy the container gets nothing: apt reaches the archive directly.
    #[test]
    fn apt_transport_without_a_proxy_changes_nothing() {
        assert_eq!(
            apt_transport(None, None, Some(PathBuf::from("/host/ca.crt"))),
            AptTransport::default()
        );
    }

    /// The bash functions of the generated download script, by name: from the
    /// `name() {` line to the next line that is a bare `}`.
    fn download_script_function(script: &str, name: &str) -> String {
        let head = format!("{name}() {{");
        let mut out = Vec::new();
        let mut inside = false;
        for line in script.lines() {
            if line == head {
                inside = true;
            }
            if inside {
                out.push(line);
                if line == "}" {
                    return out.join("\n") + "\n";
                }
            }
        }
        panic!("download script has no function {name}");
    }

    /// Layer 2 is rewritten in few extents before it is published, and the image's name
    /// changes with that, so a store holding an image the setup VM left in thousands of
    /// extents builds it again. RED BEFORE THE FIX (#2546): the image was published as the
    /// setup VM left it, 1676 extents for #2524's, and every clone's reflink copied them.
    #[test]
    fn layer2_is_rewritten_in_few_extents_before_it_is_published() {
        let source = include_str!("rootfs.rs");
        let source = &source[..source.find("\n#[cfg(test)]\nmod tests").unwrap()];
        let at = source
            .find("pub async fn ensure_rootfs(")
            .expect("ensure_rootfs is gone");
        let body = &source[at..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let rewrite = body
            .find("write_contiguously(&image)")
            .expect("ensure_rootfs publishes Layer 2 without rewriting it in few extents");
        let publish = body
            .find("temp_rootfs.publish(&rootfs_path")
            .expect("ensure_rootfs no longer publishes Layer 2");
        assert!(
            rewrite < publish,
            "Layer 2 is published before it is rewritten"
        );
        assert!(
            body.contains(
                "// Not published: the image's data may not be on disk.\n                Err(error) => Err(error),"
            ),
            "a failed sync of Layer 2 still publishes it"
        );
        let hashed = body
            .find("# LAYOUT: ")
            .expect("the layout is not in the image's name");
        assert!(hashed < body.find("compute_sha256(combined").unwrap());
    }

    /// The default and the btrfs rootfs differ only in what is done with the packages, so
    /// they download one set: the cache directory is named for what decides the download, not
    /// for the rootfs script hash, which carries the rootfs type. On a fresh CI store the btrfs
    /// rootfs downloaded the whole set a second time.
    #[test]
    fn default_and_btrfs_rootfs_share_one_package_set() {
        let source = include_str!("rootfs.rs");
        let source = &source[..source.find("\n#[cfg(test)]\nmod tests").unwrap()];
        let at = source
            .find("async fn download_packages(")
            .expect("download_packages is gone");
        let body = &source[at..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(
            !body.contains("script_sha"),
            "download_packages is keyed by the rootfs script hash, which carries the rootfs \
             type, so the default and the btrfs rootfs download the same packages twice"
        );
        assert!(body.contains("package_set_key(plan, image_dpkg_status)"));

        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        let status = b"Package: base-files\nStatus: install ok installed\n";
        let key = package_set_key(&plan, status);
        assert_eq!(key.len(), 12);
        assert_eq!(key, package_set_key(&plan, status));
        assert_ne!(key, package_set_key(&plan, b"Package: other\n"));
        let mut other = plan.clone();
        other.base.codename.push('x');
        assert_ne!(key, package_set_key(&other, status));
        let mut other = plan.clone();
        other.packages.system.push("example-package".into());
        assert_ne!(key, package_set_key(&other, status));
    }

    /// The streamed-run tests' hang guard: below the 120 s at which nextest's default profile
    /// kills a test (60 s slow period, terminate after 2), so the guard's message is what a hang
    /// reports.
    const STREAM_TEST_GUARD_SECS: u64 = 90;

    /// Each line the command writes reaches the sink while the command still runs, and the
    /// run returns its exit status and its last lines. The child writes its last line only
    /// after the sink has received its first one, so output held until the command ends never
    /// arrives.
    /// The setup VM's install script extracts /mnt/packages/container-runtime.tar.xz, so the
    /// archive travels into the initrd with the .debs.
    #[tokio::test]
    async fn the_setup_initrd_carries_the_debs_and_the_container_runtime() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        for name in ["a_1.0_arm64.deb", CONTAINER_RUNTIME_FILE, "partial.tmp"] {
            std::fs::write(src.path().join(name), name).unwrap();
        }
        assert_eq!(
            copy_setup_packages(src.path(), dst.path()).await.unwrap(),
            2
        );
        let mut names: Vec<String> = std::fs::read_dir(dst.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["a_1.0_arm64.deb", CONTAINER_RUNTIME_FILE]);
    }

    #[tokio::test]
    async fn a_streamed_run_hands_over_each_line_as_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join("go");
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                r#"echo first; echo second >&2; while [ ! -e "$GO" ]; do sleep 0.05; done; echo last; exit 3"#,
            ])
            .env("GO", &go);
        let mut seen = Vec::new();
        let run = tokio::time::timeout(
            std::time::Duration::from_secs(STREAM_TEST_GUARD_SECS),
            run_streamed(command, std::time::Duration::from_secs(600), |line| {
                if line == "first" {
                    std::fs::write(&go, b"").unwrap();
                }
                seen.push(line.to_string());
            }),
        )
        .await
        .expect(
            "hang guard: 90 s without the child's last line, which it writes only after the \
             sink has received its first line",
        )
        .unwrap();
        assert_eq!(run.status.and_then(|s| s.code()), Some(3));
        assert!(seen.contains(&"second".to_string()), "{seen:?}");
        // stdout and stderr are separate pipes, read by separate tasks: no order is fixed.
        for line in ["first", "last"] {
            assert!(seen.contains(&line.to_string()), "{line} missing: {seen:?}");
        }
        assert_eq!(run.tail, seen);
    }

    /// A run past its limit is killed and reported as such, with what it wrote.
    #[tokio::test]
    async fn a_streamed_run_past_its_limit_is_killed() {
        let mut command = Command::new("sh");
        command.args(["-c", "echo started; exec sleep 600"]);
        let run = tokio::time::timeout(
            std::time::Duration::from_secs(STREAM_TEST_GUARD_SECS),
            run_streamed(command, std::time::Duration::from_secs(1), |_| {}),
        )
        .await
        .expect("hang guard: a run past its 1 s limit was not stopped in 90 s")
        .unwrap();
        assert!(run.status.is_none(), "{run:?}");
        assert_eq!(run.tail, vec!["started".to_string()]);
    }

    /// An attempt that ran past its limit is run again, and the error after the last one names
    /// the step, the limit and the variable that sets it, with the last output.
    #[tokio::test]
    async fn an_attempt_past_its_limit_is_retried_and_named() {
        fn ran(status: Option<i32>, line: &str) -> StreamedRun {
            use std::os::unix::process::ExitStatusExt;
            StreamedRun {
                status: status.map(|c| std::process::ExitStatus::from_raw(c << 8)),
                tail: vec![line.to_string()],
                elapsed: std::time::Duration::ZERO,
                phases: None,
            }
        }
        let limit = std::time::Duration::from_secs(7);
        let mut calls = Vec::new();
        let (attempt, run, held) = run_attempts("the step", 3, limit, "EXAMPLE_SECS", |a| {
            calls.push(a);
            async move {
                Ok((
                    if a == 1 {
                        ran(None, "stuck")
                    } else {
                        ran(Some(0), "done")
                    },
                    a,
                ))
            }
        })
        .await
        .unwrap();
        assert_eq!((attempt, held, calls), (2, 2, vec![1, 2]));
        assert_eq!(run.tail, vec!["done".to_string()]);

        let err = run_attempts("the step", 3, limit, "EXAMPLE_SECS", |_| async {
            Ok((ran(None, "still stuck"), ()))
        })
        .await
        .expect_err("three attempts past the limit succeeded");
        let err = format!("{err:#}");
        for part in [
            "the step",
            "7s limit",
            "EXAMPLE_SECS",
            "the last of its 3 attempts",
            "still stuck",
        ] {
            assert!(err.contains(part), "{part:?} missing from: {err}");
        }
    }

    /// Podman exits 125 when it never ran the container. A registry's 502 on the image's
    /// manifest ended setup at the first of its three attempts this way. The step's own
    /// failures are not tried again, and the last attempt's are returned.
    #[tokio::test(start_paused = true)]
    async fn an_attempt_podman_never_started_is_tried_again() {
        let limit = std::time::Duration::from_secs(7);
        for (codes, used, waited) in [
            (vec![125, 0], 2, 10),
            (vec![125, 125, 125], 3, 30),
            (vec![100], 1, 0),
        ] {
            let began = tokio::time::Instant::now();
            let (attempt, run, ()) = run_attempts("the step", 3, limit, "EXAMPLE_SECS", |a| {
                let code = codes[a as usize - 1];
                async move {
                    use std::os::unix::process::ExitStatusExt;
                    let run = StreamedRun {
                        status: Some(std::process::ExitStatus::from_raw(code << 8)),
                        tail: vec!["502 Bad Gateway".to_string()],
                        elapsed: std::time::Duration::ZERO,
                        phases: None,
                    };
                    Ok((run, ()))
                }
            })
            .await
            .unwrap();
            assert_eq!(attempt, used, "{codes:?}");
            assert_eq!(began.elapsed().as_secs(), waited, "{codes:?}");
            assert_eq!(run.status.unwrap().code(), codes.last().copied());
        }
    }

    /// An attempt stopped at its limit names the phase that was running and how long the
    /// earlier phases took, even when the phase wrote more than the error's tail of output
    /// after its marker (a CI download was stopped three times after the conmon source fetch
    /// with no word of which step had stalled).
    #[tokio::test]
    async fn a_stalled_phase_is_named_in_the_error() {
        let script = format!(
            "echo {m}apt-update; echo {m}conmon-build-dep; \
             i=0; while [ $i -lt {n} ]; do echo progress $i; i=$((i+1)); done; exec sleep 600",
            m = PHASE_MARKER,
            n = STREAMED_TAIL_LINES + 10,
        );
        let limit = std::time::Duration::from_secs(1);
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(STREAM_TEST_GUARD_SECS),
            run_attempts("the package download", 1, limit, "EXAMPLE_SECS", |_| {
                let mut command = Command::new("sh");
                command.args(["-c", &script]);
                async move { Ok((run_streamed_phases(command, limit, |_| {}).await?, ())) }
            }),
        )
        .await
        .expect("hang guard: a run past its 1 s limit was not stopped in 90 s")
        .expect_err("a run past its limit succeeded");
        let err = format!("{err:#}");
        assert!(
            !err.contains("FCVM_PHASE"),
            "the markers left the tail: {err}"
        );
        for part in ["apt-update 0.", "conmon-build-dep was running for "] {
            assert!(err.contains(part), "{part:?} missing from: {err}");
        }
    }

    /// The clock times each marked phase from its marker to the next, `done` ends the last,
    /// and a phase with no later marker is reported as running.
    #[test]
    fn the_phase_clock_times_each_marked_phase() {
        let t0 = std::time::Instant::now();
        let at = |s: u64| t0 + std::time::Duration::from_secs(s);
        let mut clock = PhaseClock::default();
        assert_eq!(clock.report(at(0)), None);
        clock.line("Get:1 http://archive.ubuntu.com noble InRelease", at(0));
        assert_eq!(clock.report(at(0)), None);
        clock.line(&format!("{PHASE_MARKER}apt-update"), at(0));
        clock.line(&format!("{PHASE_MARKER}package-download"), at(2));
        clock.line(&format!("{PHASE_MARKER}conmon-build-dep"), at(46));
        assert_eq!(
            clock.report(at(256)).as_deref(),
            Some(
                "apt-update 2.0s, package-download 44.0s; conmon-build-dep was running for 210.0s"
            )
        );
        clock.line(&format!("{PHASE_MARKER}done"), at(60));
        assert_eq!(
            clock.report(at(256)).as_deref(),
            Some("apt-update 2.0s, package-download 44.0s, conmon-build-dep 14.0s")
        );
    }

    /// The download script marks every phase in order.
    #[test]
    fn the_download_script_marks_its_phases() {
        let script = embedded_download_script();
        let mut at = 0;
        for name in ["apt-update", "package-download", "done"] {
            let call = format!("\nphase {name}\n");
            let found = script[at..]
                .find(&call)
                .unwrap_or_else(|| panic!("no {call:?} after byte {at} of:\n{script}"));
            at += found + call.len();
        }
    }

    fn embedded_download_script() -> String {
        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        generate_download_script(&plan)
    }

    /// Every apt-get call in the download script outside the helper's own body goes
    /// through `apt_retry`, so a mirror error that outlasts apt's own retries re-runs
    /// the step (issue #1202).
    #[test]
    fn every_apt_get_call_in_the_download_script_goes_through_apt_retry() {
        let script = embedded_download_script();
        let mut in_helper = false;
        let mut calls = 0;
        let mut bare = Vec::new();
        for line in script.lines() {
            if line == "apt_retry() {" {
                in_helper = true;
            }
            if in_helper {
                if line == "}" {
                    in_helper = false;
                }
                continue;
            }
            let code = line.trim_start();
            if code.starts_with('#') || code.starts_with("echo") || !code.contains("apt-get") {
                continue;
            }
            calls += 1;
            if !code.contains("apt_retry apt-get") {
                bare.push(line.to_string());
            }
        }
        assert!(
            bare.is_empty(),
            "apt-get calls outside apt_retry:\n{}",
            bare.join("\n")
        );
        assert_eq!(
            calls, 3,
            "expected update, install xz-utils, install the packages:\n{script}"
        );
    }

    /// The package download resolves against the cloud image's dpkg status, not
    /// the container's (#1759). The status here is the container's own with gpgv
    /// at noble's release version, as in a cloud image built before the archive
    /// updated gpgv; the container holds the archive's gpgv. gnupg depends on the
    /// archive's gpgv, so a download for that image has to include gpgv. Runs the
    /// generated script's download step in `ubuntu:<codename>` (podman, network).
    #[cfg(feature = "integration-fast")]
    #[test]
    fn the_package_download_resolves_against_the_cloud_images_dpkg_status() {
        let mut plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        plan.packages = PackagesConfig {
            runtime: vec!["gnupg".to_string()],
            fuse: vec![],
            nfs: vec![],
            system: vec![],
            debug: vec![],
        };
        let download_step = generate_download_script(&plan);
        let packages = tempfile::tempdir().unwrap();
        // A container runtime archive that needs no packages beyond gnupg's.
        let runtime = tempfile::tempdir().unwrap();
        let listed = runtime.path().join("root/usr/share/fcvm-container-runtime");
        std::fs::create_dir_all(&listed).unwrap();
        std::fs::write(listed.join("needed-packages"), "gnupg\n").unwrap();
        let archive = runtime.path().join("runtime.tar.xz");
        let tar = std::process::Command::new("tar")
            .arg("-cJf")
            .arg(&archive)
            .arg("-C")
            .arg(runtime.path().join("root"))
            .arg(".")
            .status()
            .unwrap();
        assert!(tar.success());
        let transport = apt_transport(
            std::env::var("http_proxy")
                .or_else(|_| std::env::var("HTTP_PROXY"))
                .ok()
                .as_deref(),
            std::env::var("https_proxy")
                .or_else(|_| std::env::var("HTTPS_PROXY"))
                .ok()
                .as_deref(),
            host_ca_bundle(),
        );
        let mut podman = std::process::Command::new("podman");
        let mut args = vec![
            "run".to_string(),
            "--rm".to_string(),
            "--network=host".to_string(),
        ];
        for (name, value) in &transport.env {
            crate::setup::container_env(&mut podman, &mut args, name, value);
        }
        for (host, guest) in &transport.mounts {
            args.extend(["-v".to_string(), format!("{}:{guest}:ro", host.display())]);
        }
        args.extend([
            "-v".to_string(),
            format!("{}:{CONTAINER_RUNTIME_MOUNT}:ro", archive.display()),
            "-v".to_string(),
            format!("{}:/packages", packages.path().display()),
            format!("ubuntu:{}", plan.base.codename),
            "bash".to_string(),
            "-c".to_string(),
            format!(
                "{}sed '/^Package: gpgv$/,/^$/ s/^Version: .*/Version: 2.4.4-2ubuntu17/' \
                 /var/lib/dpkg/status > {IMAGE_DPKG_STATUS}\n\
                 grep -qx 'Version: 2.4.4-2ubuntu17' {IMAGE_DPKG_STATUS}\n{download_step}\n",
                transport.prelude
            ),
        ]);
        let out = podman.args(&args).output().expect("running podman");
        assert!(
            out.status.success(),
            "download step failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let names: Vec<String> = std::fs::read_dir(packages.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n.starts_with("gnupg_")),
            "gnupg itself was not downloaded: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.starts_with("gpgv_")),
            "gpgv is older in the image than gnupg needs and was not downloaded: {names:?}"
        );
    }

    /// Runs `body` under bash with `apt_retry` from the generated script and a stub `apt-get` that logs its arguments to `calls`.
    /// Returns (exit status, calls log, stderr).
    fn run_apt_retry(
        dir: &std::path::Path,
        stub_apt_get: &str,
        body: &str,
    ) -> (bool, String, String) {
        use std::os::unix::fs::PermissionsExt;
        let script = embedded_download_script();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("apt-get");
        std::fs::write(&stub, format!("#!/bin/bash\n{stub_apt_get}")).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = format!(
            "set -euo pipefail\n{}\n{body}\n",
            download_script_function(&script, "apt_retry"),
        );
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(program)
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("FCVM_APT_RETRY_DELAY", "0")
            .env("STUB_DIR", dir)
            .output()
            .unwrap();
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
        (
            out.status.success(),
            calls,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// A stub whose `install` fails until it has been called more than twice.
    const STUB_FLAKY_INSTALL: &str = r#"echo "$*" >> "$STUB_DIR/calls"
if [ "$1" = update ]; then exit 0; fi
n=$(grep -c '^install' "$STUB_DIR/calls")
[ "$n" -gt 2 ]
"#;

    #[test]
    fn apt_retry_reruns_a_failing_step_after_an_apt_get_update() {
        let dir = tempfile::tempdir().unwrap();
        let (ok, calls, err) = run_apt_retry(
            dir.path(),
            STUB_FLAKY_INSTALL,
            "apt_retry apt-get install --yes foo",
        );
        assert!(ok, "two failures then a success must pass: {err}");
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            [
                "install --yes foo",
                "update -qq",
                "install --yes foo",
                "update -qq",
                "install --yes foo"
            ]
        );
    }

    #[test]
    fn apt_retry_gives_up_after_three_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let (ok, calls, err) = run_apt_retry(
            dir.path(),
            "echo \"$*\" >> \"$STUB_DIR/calls\"\n[ \"$1\" = update ]\n",
            "apt_retry apt-get install --yes foo\necho reached-after-failure",
        );
        assert!(!ok, "three failures must fail the script");
        assert!(err.contains("after 3 attempts"), "{err}");
        assert_eq!(calls.matches("install --yes foo").count(), 3, "{calls}");
        assert_eq!(calls.matches("update -qq").count(), 2, "{calls}");
    }

    #[test]
    fn global_firecracker_config_without_a_commit_is_refused() {
        let error = toml::from_str::<FirecrackerConfig>(
            r#"
repo = "ejc3/firecracker"
branch = "agent/nv2"
"#,
        )
        .expect_err("a [firecracker] section must pin the commit it builds");
        assert!(error.to_string().contains("commit"), "{error}");
    }

    /// The guest image starts none of Ubuntu's periodic maintenance jobs: every clone of a
    /// snapshot fires them at the same wall-clock time, and fwupd-refresh's fwupd ran 256
    /// MiB potato guests out of memory. The setup script removes each timer's enablement.
    ///
    /// RED BEFORE THE FIX: the image kept the cloud image's timers, fwupd-refresh.timer
    /// among them.
    #[test]
    fn the_guest_image_starts_no_maintenance_timers() {
        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        let script = generate_setup_script(&plan);
        for timer in [
            "fwupd-refresh.timer",
            "apt-daily.timer",
            "apt-daily-upgrade.timer",
            "motd-news.timer",
            "man-db.timer",
        ] {
            assert!(
                plan.services.disable.iter().any(|s| s == timer),
                "{timer} is not in [services] disable"
            );
            assert!(
                script.contains(&format!(
                    "find /etc/systemd/system -name '{timer}' -type l -delete"
                )),
                "the setup script does not remove {timer}'s enablement"
            );
        }
    }

    /// The guest image runs no job on the wall clock. cron and a calendar timer run the jobs a
    /// restore skipped over soon after the restore, at a moment that depends on when the
    /// snapshot was taken, so no clone of it can have them recorded ahead.
    ///
    /// RED BEFORE THE FIX: cron.service and logrotate.timer were left enabled.
    #[test]
    fn the_guest_image_runs_no_wall_clock_jobs() {
        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        let script = generate_setup_script(&plan);
        for unit in ["cron.service", "logrotate.timer"] {
            assert!(
                plan.services.disable.iter().any(|s| s == unit),
                "{unit} is not in [services] disable"
            );
            assert!(
                script.contains(&format!(
                    "find /etc/systemd/system -name '{unit}' -type l -delete"
                )),
                "the setup script does not remove {unit}'s enablement"
            );
        }
    }

    /// The guest image starts no daemon that nothing in the guest uses, and no login prompt on
    /// a console that has no input. Each one that wakes costs every clone the pages it writes.
    ///
    /// RED BEFORE THE FIX: the image kept the cloud image's daemons and enabled a getty on
    /// ttyS0.
    #[test]
    fn the_guest_image_starts_no_service_it_has_no_use_for() {
        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        let script = generate_setup_script(&plan);
        for unit in [
            "ModemManager.service",
            "networkd-dispatcher.service",
            "udisks2.service",
            "unattended-upgrades.service",
            "rsyslog.service",
            "syslog.service",
            "getty@tty1.service",
        ] {
            assert!(
                script.contains(&format!(
                    "find /etc/systemd/system -name '{unit}' -type l -delete"
                )),
                "the setup script does not remove {unit}'s enablement"
            );
        }
        assert!(!script.contains("systemctl enable serial-getty"));
        assert!(
            script.contains(
                "ln -sf /dev/null /etc/systemd/system-generators/systemd-getty-generator"
            ),
            "systemd starts a getty on the kernel's console by itself"
        );
    }

    /// ext4 does not read every block bitmap ahead after the mount: a startup snapshot is
    /// taken while it does, and every clone would then do the rest.
    ///
    /// RED BEFORE THE FIX: the root was mounted with the default, which prefetches them.
    #[test]
    fn the_root_is_mounted_without_reading_the_block_bitmaps_ahead() {
        let mount = INITRD_INIT_SCRIPT
            .find("mount -t ext4 -o rw,no_prefetch_block_bitmaps \"$ROOT\" /newroot")
            .expect("the initrd mounts the root with the default");
        // A root that is not ext4 is mounted as before.
        let other = INITRD_INIT_SCRIPT
            .find("mount -o rw \"$ROOT\" /newroot")
            .unwrap();
        assert!(mount < other);
    }

    /// The guest boot does not wait for network-online.target. fc-agent configures the
    /// guest's network itself, so networkd never reports it online and the wait ran into its
    /// 2 min timeout on every boot. A snapshot taken during that wait carried it into every
    /// clone, which then started the 24 jobs queued behind it together, about 120 s after
    /// the guest booted.
    ///
    /// RED BEFORE THE FIX: systemd-networkd-wait-online.service was left enabled.
    #[test]
    fn the_guest_boot_does_not_wait_for_network_online() {
        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        let script = generate_setup_script(&plan);
        let unit = "systemd-networkd-wait-online.service";
        assert!(
            plan.services.disable.iter().any(|s| s == unit),
            "{unit} is not in [services] disable"
        );
        let removal = script
            .find(&format!(
                "find /etc/systemd/system -name '{unit}' -type l -delete"
            ))
            .unwrap_or_else(|| panic!("the setup script does not remove {unit}'s enablement"));
        // `systemctl enable systemd-networkd` links the wait back in, so the removal must
        // come after every enable.
        let last_enable = script
            .rfind("systemctl enable")
            .expect("the setup script enables services");
        assert!(
            removal > last_enable,
            "the setup script removes {unit}'s enablement before an enable that re-creates it"
        );
    }

    /// A VM started without a kernel profile, or with the btrfs one, has its devices on PCI.
    /// btrfs names no Firecracker of its own, and a restore of it takes the default profile's
    /// arguments only when it sets none, so both set them.
    #[test]
    fn the_default_and_btrfs_profiles_run_on_pci() {
        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        for name in ["default", "btrfs"] {
            for arch in ["arm64", "amd64"] {
                let args = plan.kernel_profiles[name][arch].firecracker_args.as_deref();
                assert!(
                    crate::gpu::pci_transport_enabled(args),
                    "kernel_profiles.{name}.{arch}: {args:?}"
                );
            }
        }
    }

    /// The fork commits whose x86_64 snapshot load ends with a paravirtual kick for every
    /// runnable vCPU (`KvmVm::restore_kvm_state`, ejc3/firecracker), one for each branch an
    /// x86_64 profile builds. KVM holds a spinlock kick that is pending for a runnable vCPU
    /// in a flag no ioctl reads, so a snapshot does not hold it, and a clone restored
    /// without the kick can halt a vCPU with interrupts off for good (#2131).
    const RESTORE_KICK_COMMITS: [&str; 2] = [
        // [firecracker]: the default, btrfs and nested profiles.
        "f4e00ba7193b6238286927da73bb062aaf81435a",
        // gpu.amd64 and phone.amd64: the [firecracker] chain with the gpu commits on top.
        "2a793a34dddf90a2eb5997b37813582ab7a9e7a8",
    ];

    /// The fork commits whose arm64 snapshot load writes the complement of the saved bits to
    /// the vGIC's clear-registers (`VgicRegEngine::clears_on_write`, ejc3/firecracker), one
    /// for each branch an arm64 profile builds. A load that writes the saved bits themselves
    /// leaves every interrupt enabled that the new VM starts with and the guest had
    /// disabled: all sixteen SGIs of each vCPU (#2172).
    const RESTORE_CLEARS_GIC_STATE_COMMITS: [&str; 2] = [
        // [firecracker]: the default, btrfs and nested profiles. The chain on upstream main
        // carries the fix as its own commit (4fbc6b230, firecracker#6486), not as a descendant
        // of the v1.17.0-based branches' commit.
        "f4e00ba7193b6238286927da73bb062aaf81435a",
        // gpu.arm64: the [firecracker] chain with the gpu commits on top.
        "2a793a34dddf90a2eb5997b37813582ab7a9e7a8",
    ];

    /// The fork commits whose arm64 snapshot holds the input line of every SPI
    /// (`KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO`, `gic::gicv3::regs::level_info`, ejc3/firecracker),
    /// one for each branch an arm64 profile builds. Without it a level-triggered interrupt
    /// asserted and not yet acknowledged at the pause is not pending in the clone (#2173).
    const SAVES_SPI_LINES_COMMITS: [&str; 2] = [
        // [firecracker]: the default, btrfs and nested profiles.
        "f4e00ba7193b6238286927da73bb062aaf81435a",
        // gpu.arm64: the same commit cherry-picked onto the gpu chain.
        "2a793a34dddf90a2eb5997b37813582ab7a9e7a8",
    ];

    /// No device of fcvm's guests raises a level-triggered interrupt today, so a pin that
    /// moves to a commit without the SPI lines fails no VM test.
    #[test]
    fn every_arm64_firecracker_pin_saves_the_spi_lines() {
        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        let global = &plan.firecracker.as_ref().unwrap().commit;
        let mut checked = 0;
        for (name, arches) in &plan.kernel_profiles {
            let Some(profile) = arches.get("arm64") else {
                continue;
            };
            // A profile that names no fork of its own runs the [firecracker] build.
            let commit = profile.firecracker_commit.as_ref().unwrap_or(global);
            checked += 1;
            assert!(
                SAVES_SPI_LINES_COMMITS.contains(&commit.as_str()),
                "{name}.arm64 pins Firecracker {commit}, which is not known to save the SPIs' \
                 input lines in a snapshot. Add it to SAVES_SPI_LINES_COMMITS once `git \
                 merge-base --is-ancestor <a listed commit of its branch> {commit}` succeeds in \
                 the fork, or the fix has been cherry-picked onto it"
            );
        }
        assert!(checked > 3, "only {checked} arm64 profiles were checked");
    }

    /// A pin that moves to a commit without that fix brings #2172 back, and only a test that
    /// reads KVM's own state as root would say so.
    #[test]
    fn every_arm64_firecracker_pin_restores_the_gic_enables_as_saved() {
        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        let global = &plan.firecracker.as_ref().unwrap().commit;
        let mut checked = 0;
        for (name, arches) in &plan.kernel_profiles {
            let Some(profile) = arches.get("arm64") else {
                continue;
            };
            // A profile that names no fork of its own runs the [firecracker] build.
            let commit = profile.firecracker_commit.as_ref().unwrap_or(global);
            checked += 1;
            assert!(
                RESTORE_CLEARS_GIC_STATE_COMMITS.contains(&commit.as_str()),
                "{name}.arm64 pins Firecracker {commit}, which is not known to restore the \
                 vGIC's enable bits as saved. Add it to RESTORE_CLEARS_GIC_STATE_COMMITS once \
                 `git merge-base --is-ancestor <a listed commit of its branch> {commit}` \
                 succeeds in the fork, or the fix has been cherry-picked onto it"
            );
        }
        assert!(checked > 3, "only {checked} arm64 profiles were checked");
    }

    /// A pin that moves to a commit without the restore kick brings #2131 back with no test
    /// of fcvm's failing: the window is a few guest instructions wide.
    #[test]
    fn every_x86_64_firecracker_pin_kicks_runnable_vcpus_on_restore() {
        let plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        let global = &plan.firecracker.as_ref().unwrap().commit;
        let mut checked = 0;
        for (name, arches) in &plan.kernel_profiles {
            let Some(profile) = arches.get("amd64") else {
                continue;
            };
            // A profile that names no fork of its own runs the [firecracker] build.
            let commit = profile.firecracker_commit.as_ref().unwrap_or(global);
            checked += 1;
            assert!(
                RESTORE_KICK_COMMITS.contains(&commit.as_str()),
                "{name}.amd64 pins Firecracker {commit}, which is not known to kick runnable \
                 vCPUs after a snapshot load. Add it to RESTORE_KICK_COMMITS once `git \
                 merge-base --is-ancestor <a listed commit of its branch> {commit}` succeeds in \
                 the fork, or the fix has been cherry-picked onto it"
            );
        }
        assert!(checked > 3, "only {checked} amd64 profiles were checked");
    }

    /// Every Firecracker the embedded config builds is pinned, so setup keeps a
    /// built binary without the network and launch resolves it offline.
    #[test]
    fn embedded_config_pins_every_firecracker_it_builds() {
        let mut plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        apply_default_firecracker_config(&mut plan);
        let mut built = 0;
        for (name, arches) in &plan.kernel_profiles {
            for (arch, profile) in arches {
                if profile.firecracker_repo.is_none() {
                    continue;
                }
                built += 1;
                let commit = profile.firecracker_commit.as_deref().unwrap_or_else(|| {
                    panic!("{name}.{arch} builds Firecracker with no pinned commit")
                });
                assert!(
                    commit.len() == 40
                        && commit
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
                    "{name}.{arch} pins {commit:?}, which is not a full lowercase commit"
                );
            }
        }
        assert!(
            plan.kernel_profiles["default"]
                .values()
                .all(|profile| profile.firecracker_repo.is_some()),
            "the default profiles must build the [firecracker] fork"
        );
        assert!(built > 2, "only {built} profiles build Firecracker");
    }

    #[test]
    fn firecracker_commit_pins_deserialize_for_global_and_profile_configs() {
        let global: FirecrackerConfig = toml::from_str(
            r#"
repo = "ejc3/firecracker"
branch = "agent/nv2"
commit = "27305f49ab3a5d862dc56b5108713b6536d2baa7"
"#,
        )
        .unwrap();
        assert_eq!(global.commit, "27305f49ab3a5d862dc56b5108713b6536d2baa7");

        let profile: KernelProfile = toml::from_str(
            r#"
firecracker_repo = "ejc3/firecracker"
firecracker_branch = "agent/nv2"
firecracker_commit = "27305f49ab3a5d862dc56b5108713b6536d2baa7"
"#,
        )
        .unwrap();
        assert_eq!(
            profile.firecracker_commit.as_deref(),
            Some("27305f49ab3a5d862dc56b5108713b6536d2baa7")
        );

        // The commit travels with the repository into every explicit default
        // profile. Dropping it here would leave a profile build with a branch
        // name and no pinned identity, which is what `setup` refuses to do.
        let mut plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        plan.firecracker = Some(global);
        apply_default_firecracker_config(&mut plan);

        for (arch, profile) in plan.kernel_profiles.get("default").unwrap() {
            assert_eq!(
                profile.firecracker_repo.as_deref(),
                Some("ejc3/firecracker"),
                "default.{arch} lost the global Firecracker repository"
            );
            assert_eq!(
                profile.firecracker_branch.as_deref(),
                Some("agent/nv2"),
                "default.{arch} lost the global Firecracker branch"
            );
            assert_eq!(
                profile.firecracker_commit.as_deref(),
                Some("27305f49ab3a5d862dc56b5108713b6536d2baa7"),
                "default.{arch} lost the pinned Firecracker commit"
            );
        }
    }

    /// The whole resolution order, asserted without touching the process
    /// environment: the override is an argument.
    ///
    /// The profile arm is the one a fresh host depends on. `fcvm setup` builds
    /// a Firecracker under the assets directory and then boots the rootfs setup
    /// VM with it.
    #[test]
    fn setup_vm_firecracker_bin_prefers_env_then_profile() {
        let real = std::env::current_exe().expect("test binary path");
        // Stands in for <assets_dir>/firecracker/firecracker-default-<sha>.bin,
        // the binary `fcvm setup` builds just before booting the setup VM.
        let assets = tempfile::tempdir().expect("temp assets dir");
        let built = assets.path().join("firecracker-default-0123456789ab.bin");
        std::fs::write(&built, b"#!/bin/sh\nexit 0\n").expect("write stub");
        let override_of = |p: &std::path::Path| Some(std::ffi::OsString::from(p));

        // Set and existing: returned as-is, ahead of the profile's binary.
        assert_eq!(
            setup_vm_firecracker_bin_resolved(override_of(&real), Some(built.clone())).unwrap(),
            real
        );

        // Set and missing: the error names the variable, so the reader knows
        // which knob is wrong instead of getting a bare ENOENT.
        let err = setup_vm_firecracker_bin_resolved(
            override_of(std::path::Path::new("/nonexistent/firecracker")),
            Some(built.clone()),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("FCVM_FIRECRACKER_BIN"),
            "error should name the variable, got: {err}"
        );

        // Unset, a Firecracker built for the profile: the built binary is used.
        assert_eq!(
            setup_vm_firecracker_bin_resolved(None, Some(built.clone()))
                .expect("the Firecracker fcvm built must satisfy the setup VM"),
            built
        );

        // Unset, nothing configured: an error that says what to configure.
        let err = setup_vm_firecracker_bin_resolved(None, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("[firecracker]") && err.contains("FCVM_FIRECRACKER_BIN"),
            "error should name the config section and the override, got: {err}"
        );
    }

    /// No Firecracker resolver searches PATH. A system-wide Firecracker is not
    /// one of fcvm's builds (none of the fork's patches, another snapshot
    /// format), so the three places that pick the binary use the configured
    /// build or `FCVM_FIRECRACKER_BIN` and otherwise fail.
    #[test]
    fn no_firecracker_resolver_searches_path() {
        for (file, source) in [
            ("src/setup/rootfs.rs", include_str!("rootfs.rs")),
            ("src/setup/kernel.rs", include_str!("kernel.rs")),
            (
                "src/commands/common.rs",
                include_str!("../commands/common.rs"),
            ),
        ] {
            for needle in [
                ["which::which(", "\"firecracker\")"].concat(),
                ["which::which_in(", "\"firecracker\""].concat(),
            ] {
                assert!(
                    !source.contains(&needle),
                    "{file} searches PATH for Firecracker ({needle})"
                );
            }
        }
    }

    /// Tells a re-executed copy of this test binary to run the child arm of
    /// `setup_vm_firecracker_bin_from_reads_the_environment_override`.
    const FIRECRACKER_WRAPPER_CHILD: &str = "FCVM_TEST_FIRECRACKER_WRAPPER_CHILD";

    /// The wrapper reads the process global and the resolver applies it.
    ///
    /// `FCVM_FIRECRACKER_BIN` is set on a CHILD with `Command::env`, and this
    /// test re-executes its own binary to be that child. Setting it here
    /// instead would be `std::env::set_var`, which is undefined behaviour
    /// while any other thread reads the environment; plain `cargo test` runs
    /// this crate's suite with a thread per test, so there is always such a
    /// thread. The child's own environment is private to it, so the three
    /// cases below need no lock and are visible to nothing else.
    #[test]
    fn setup_vm_firecracker_bin_from_reads_the_environment_override() {
        if let Some(case) = std::env::var_os(FIRECRACKER_WRAPPER_CHILD) {
            return firecracker_wrapper_child(&case.to_string_lossy());
        }

        let real = std::env::current_exe().expect("test binary path");
        let assets = tempfile::tempdir().expect("temp assets dir");
        let built = assets.path().join("firecracker-default-0123456789ab.bin");
        std::fs::write(&built, b"#!/bin/sh\nexit 0\n").expect("write stub");

        for (case, value) in [
            ("set-and-present", Some(real.clone().into_os_string())),
            (
                "set-and-missing",
                Some(std::ffi::OsString::from("/nonexistent/firecracker")),
            ),
            ("unset", None),
        ] {
            let mut child = std::process::Command::new(&real);
            child
                .args([
                    "--exact",
                    "setup::rootfs::tests::setup_vm_firecracker_bin_from_reads_the_environment_override",
                    "--nocapture",
                ])
                .env(FIRECRACKER_WRAPPER_CHILD, case)
                .env("FCVM_TEST_FIRECRACKER_STUB", &built);
            match value {
                Some(v) => child.env("FCVM_FIRECRACKER_BIN", v),
                None => child.env_remove("FCVM_FIRECRACKER_BIN"),
            };
            let out = child.output().expect("re-running this test binary");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            // A filter that matches nothing runs zero tests and exits 0, which
            // would make every case below pass without evaluating anything.
            assert!(
                stdout.contains(&format!("child arm ran: {case}")),
                "the child never reached the arm for '{case}', so this case \
                 asserted nothing:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(
                out.status.success(),
                "the '{case}' child failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                out.status
            );
        }
    }

    /// One case of the test above, running in a child whose environment the
    /// parent set with `Command::env`.
    fn firecracker_wrapper_child(case: &str) {
        let stub = PathBuf::from(
            std::env::var_os("FCVM_TEST_FIRECRACKER_STUB").expect("the parent names a stub"),
        );
        match case {
            "set-and-present" => {
                let real = std::env::current_exe().expect("test binary path");
                assert_eq!(
                    setup_vm_firecracker_bin_from(None).unwrap(),
                    real,
                    "the wrapper must consult FCVM_FIRECRACKER_BIN"
                );
            }
            "set-and-missing" => {
                let err = setup_vm_firecracker_bin_from(None).unwrap_err().to_string();
                assert!(
                    err.contains("FCVM_FIRECRACKER_BIN"),
                    "error should name the variable, got: {err}"
                );
            }
            // Unset, and a profile binary present: the wrapper falls through
            // to it without consulting PATH.
            "unset" => {
                assert_eq!(
                    setup_vm_firecracker_bin_from(Some(stub.clone())).unwrap(),
                    stub
                );
            }
            other => panic!("unknown child case '{other}'"),
        }
        println!("child arm ran: {case}");
    }

    /// A binary reads the config `make build` wrote beside it before the user-wide file,
    /// which holds whichever checkout wrote it last (#2288); a config-dir override still
    /// outranks it, and a binary with none beside it falls through as before.
    #[test]
    fn a_binary_reads_the_config_built_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("release").join("fcvm");
        let beside = build_config_path_beside(&exe).unwrap();
        std::fs::create_dir_all(beside.parent().unwrap()).unwrap();
        std::fs::write(&beside, "").unwrap();
        assert_eq!(
            find_config_file_for(None, None, Some(exe.clone())).unwrap(),
            beside
        );
        let elsewhere = tempfile::tempdir().unwrap();
        let other = elsewhere.path().join("fcvm");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(CONFIG_FILE), "").unwrap();
        assert_eq!(
            find_config_file_for(None, Some(elsewhere.path().into()), Some(exe.clone())).unwrap(),
            other.join(CONFIG_FILE),
            "FCVM_CONFIG_DIR outranks the config beside the binary"
        );
        let found = find_config_file_for(None, None, Some(dir.path().join("x").join("fcvm")));
        assert!(
            found.as_ref().map_or(true, |path| path != &beside),
            "a binary elsewhere read this one's config"
        );
    }

    /// A build's own config is the embedded one, keeps a required confinement from either
    /// the build's previous file or the user-wide one, and never writes the user-wide file.
    #[test]
    fn the_build_config_keeps_required_confinement_and_leaves_the_user_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (built, user) = (
            dir.path().join("build/rootfs-config.toml"),
            dir.path().join("user.toml"),
        );
        write_config(&built, Some(&user), true).unwrap();
        assert_eq!(std::fs::read_to_string(&built).unwrap(), EMBEDDED_CONFIG);
        assert!(!user.exists(), "the user-wide file was written");
        let required = EMBEDDED_CONFIG.replace(
            "[confine]\nmode = \"off\"\n",
            "[confine]\nmode = \"required\"\n",
        );
        std::fs::write(&user, &required).unwrap();
        write_config(&built, Some(&user), true).unwrap();
        assert_eq!(std::fs::read_to_string(&built).unwrap(), required);
        assert_eq!(std::fs::read_to_string(&user).unwrap(), required);
        std::fs::remove_file(&user).unwrap();
        write_config(&built, Some(&user), true).unwrap();
        assert_eq!(
            std::fs::read_to_string(&built).unwrap(),
            required,
            "the build's own required confinement was turned off"
        );
        assert!(
            write_config(&built, Some(&user), false).is_err(),
            "no --force"
        );
    }

    /// A --config path that does not exist must fail, not quietly fall back to
    /// the discovered config, which is the bug this whole path removes.
    #[test]
    fn find_config_file_propagates_a_relative_fcvm_config_dir() {
        // A set-but-invalid override must ERROR, not silently fall through to
        // some other config location. The override is an argument, so the
        // process the rest of the suite shares keeps its own FCVM_CONFIG_DIR.
        let err = find_config_file_with(None, Some("relative/not-absolute".into()))
            .expect_err("a relative FCVM_CONFIG_DIR must be an error, not a fallthrough");
        assert!(
            format!("{err:#}").contains("absolute"),
            "error should name the absolute-path requirement: {err:#}"
        );
    }

    /// With no override, the config directory is the XDG one documented above:
    /// `$XDG_CONFIG_HOME/fcvm` when that is absolute, else `$HOME/.config/fcvm`.
    /// The resolver runs in a child copy of this test binary with a fixed
    /// environment, because this process's own may lack HOME or hold an empty
    /// one, which the resolver replaces with the passwd home.
    #[cfg(target_os = "linux")]
    #[test]
    fn default_config_dir_is_the_xdg_config_dir() {
        const PROBE: &str = "FCVM_TEST_CONFIG_DIR_PROBE";
        if std::env::var_os(PROBE).is_some() {
            println!(
                "CONFIG_DIR={}",
                fcvm_config_dir_from(None).unwrap().display()
            );
            return;
        }
        let module = module_path!().split_once("::").unwrap().1;
        let name = format!("{module}::default_config_dir_is_the_xdg_config_dir");
        let resolve = |xdg: Option<&str>| -> String {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", &name, "--nocapture", "--test-threads=1"])
                .env_clear()
                .env(PROBE, "1")
                .env("HOME", "/fcvm-test-home");
            if let Some(xdg) = xdg {
                cmd.env("XDG_CONFIG_HOME", xdg);
            }
            let out = cmd.output().expect("run the probe");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "probe failed: {stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            stdout
                .lines()
                // libtest prints the line after its own "test <name> ... ".
                .find_map(|l| l.split_once("CONFIG_DIR=").map(|(_, dir)| dir))
                .unwrap_or_else(|| panic!("probe printed no CONFIG_DIR: {stdout}"))
                .to_string()
        };
        assert_eq!(resolve(None), "/fcvm-test-home/.config/fcvm");
        assert_eq!(resolve(Some("/fcvm-test-xdg")), "/fcvm-test-xdg/fcvm");
        // A relative XDG_CONFIG_HOME is invalid by the XDG spec and ignored.
        assert_eq!(resolve(Some("relative")), "/fcvm-test-home/.config/fcvm");
    }

    /// The wrapper reads the variable the chain is documented to honour.
    /// Without this, `find_config_file_with` could be correct while nothing
    /// ever handed it the override.
    #[test]
    fn find_config_file_reads_the_config_dir_override() {
        let src = include_str!("rootfs.rs");
        let start = src
            .find("pub fn find_config_file(explicit_path: Option<&str>)")
            .expect("find_config_file present in rootfs.rs");
        let body = &src[start..start + src[start..].find("\n}\n").expect("its closing brace")];
        assert!(
            body.contains(
                r#"find_config_file_with(explicit_path, std::env::var_os("FCVM_CONFIG_DIR"))"#
            ),
            "find_config_file must pass FCVM_CONFIG_DIR to the chain, got:\n{body}"
        );
    }

    #[test]
    fn find_config_file_rejects_a_missing_explicit_path() {
        let err = find_config_file(Some("/nonexistent/rootfs-config.toml"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Config file not found"),
            "should refuse a missing --config, got: {err}"
        );
    }

    #[test]
    fn explicit_default_profiles_inherit_global_firecracker_without_overriding_profile() {
        let mut plan: Plan = toml::from_str(EMBEDDED_CONFIG).unwrap();
        // Read the global pin from the config under test rather than naming a
        // branch here: this asserts the inheritance rule, and hardcoding the
        // value made every repin of [firecracker] fail an unrelated test.
        let global = plan
            .firecracker
            .as_ref()
            .expect("embedded config declares a global [firecracker] pin")
            .clone();
        let arm64 = plan
            .kernel_profiles
            .get_mut("default")
            .unwrap()
            .get_mut("arm64")
            .unwrap();
        arm64.firecracker_repo = Some("owner/profile-firecracker".to_string());
        arm64.firecracker_branch = Some("profile-branch".to_string());

        apply_default_firecracker_config(&mut plan);

        let defaults = plan.kernel_profiles.get("default").unwrap();
        let arm64 = defaults.get("arm64").unwrap();
        assert_eq!(
            arm64.firecracker_repo.as_deref(),
            Some("owner/profile-firecracker")
        );
        assert_eq!(arm64.firecracker_branch.as_deref(), Some("profile-branch"));

        let amd64 = defaults.get("amd64").unwrap();
        assert_eq!(
            amd64.firecracker_repo.as_deref(),
            Some(global.repo.as_str())
        );
        assert_eq!(
            amd64.firecracker_branch.as_deref(),
            Some(global.branch.as_str())
        );
    }

    /// Repeated `load_config` calls for an unchanged file reuse the parsed `Plan`
    /// instead of re-reading, hashing, and TOML-parsing on every call, and
    /// immediately reload when the file is modified or atomically replaced.
    ///
    /// Uses a test-local cache and counter so concurrent library tests running in
    /// the same process cannot perturb the assertions, and also checks that two
    /// distinct config paths coexist in the cache without evicting each other.
    #[test]
    fn load_config_caches_unchanged_file_and_invalidates_on_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rootfs-config.toml");
        let other_path = dir.path().join("other-config.toml");
        std::fs::write(&path, EMBEDDED_CONFIG).unwrap();
        std::fs::write(&other_path, EMBEDDED_CONFIG).unwrap();
        let path_str = path.to_str().unwrap();
        let other_str = other_path.to_str().unwrap();

        let cache = std::sync::Mutex::new(Vec::new());
        let parses = std::sync::atomic::AtomicUsize::new(0);
        let bump = || {
            parses.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        };

        let (plan1, sha1, short1) = load_config_with_cache(Some(path_str), &cache, bump).unwrap();
        assert_eq!(
            parses.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "first load must parse"
        );

        // Interleaving another config path must not evict the first path's entry.
        let _ = load_config_with_cache(Some(other_str), &cache, bump).unwrap();
        assert_eq!(parses.load(std::sync::atomic::Ordering::Relaxed), 2);

        let (plan2, sha2, short2) = load_config_with_cache(Some(path_str), &cache, bump).unwrap();
        assert_eq!(
            parses.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "second load of unchanged config must hit cache even after loading another path"
        );
        assert_eq!(sha1, sha2);
        assert_eq!(short1, short2);
        assert_eq!(plan1.paths.data_dir, plan2.paths.data_dir);

        // Atomic replacement with updated content must invalidate the cache.
        let tmp = dir.path().join("rootfs-config.toml.new");
        let updated = format!("{EMBEDDED_CONFIG}\n# updated-marker\n");
        std::fs::write(&tmp, &updated).unwrap();
        std::fs::rename(&tmp, &path).unwrap();

        let (_plan3, sha3, _short3) = load_config_with_cache(Some(path_str), &cache, bump).unwrap();
        assert_eq!(
            parses.load(std::sync::atomic::Ordering::Relaxed),
            3,
            "atomic replacement must invalidate cache and re-parse"
        );
        assert_ne!(sha1, sha3);

        // Smoke-check the public `load_config` entry point on the updated file.
        let (_pub_plan, pub_sha, _) = load_config(Some(path_str)).unwrap();
        assert_eq!(pub_sha, sha3);
    }
}
