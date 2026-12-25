//! Host-side scrub of a GPU's memory between tenants, and the quarantine of a
//! GPU whose scrub fails.
//!
//! A GPU goes from one VM to the next. fc-agent zeroes its memory inside each
//! new VM before the container starts (fc-agent/src/gpu.rs). This is the
//! second layer, run on the host after a VM's Firecracker has exited and
//! before the GPU is handed to another VM: `fcvm gpu scrub <sbdf>`.
//!
//! On Turing, Ampere and Ada the GPU clears its own memory after a secondary
//! bus reset, and reports in BAR0 when that clear has finished. This follows
//! NVIDIA's gpu-admin-tools for `--reset-with-sbr --clear-memory`: hold the
//! GPU in D0 (`power/control` on; an idle GPU on vfio-pci is in D3, where BAR0
//! reads all ones), set a scratch register the reset clears (VBIOS scratch 22,
//! `0x1458`), reset the bus, require the scratch to read 0, then wait for boot
//! (`0x118234 & 0x3ff == 0x3ff`) and for the clear (`0x100b20 & 1`). Hopper
//! and later report both elsewhere and are refused, as is anything older
//! than Turing.
//!
//! While it runs, the scrub holds the GPU's VFIO group open. A group has one
//! opener at a time, so no VM can open the GPU in the middle of a scrub, and a
//! GPU some VM still holds is refused as busy rather than reset under it.
//!
//! The group alone leaves a window: a launch checks the quarantine before its
//! VMM opens the group, so a scrub could start and fail in between. Every
//! `--gpu` launch therefore takes a shared lease on the GPU's lock file before
//! its check and holds it until the VM is gone ([`lease_gpu`]), and a scrub
//! takes that lock exclusively without waiting, reporting `busy` when a VM
//! holds it.
//!
//! Every outcome is recorded per GPU under [`state_dir`]: scrubs done,
//! failures, and whether the GPU is quarantined. A failed scrub quarantines
//! the GPU, and `--gpu` refuses a quarantined GPU, until a later scrub of it
//! succeeds.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Where the per-GPU records live: host-wide, not under a user's data
/// directory, because a rootless run must see a quarantine that root set.
pub const DEFAULT_STATE_DIR: &str = "/var/lib/fcvm/gpu";

/// The records' directory: `FCVM_GPU_STATE_DIR`, else [`DEFAULT_STATE_DIR`].
pub fn state_dir() -> PathBuf {
    std::env::var_os("FCVM_GPU_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_DIR))
}

const NVIDIA_VENDOR: &str = "0x10de";
/// `NV_PMC_BOOT_0`: bits 28:24 are the architecture.
const PMC_BOOT_0: u64 = 0x0;
/// VBIOS scratch 22: set before a reset, it must read 0 after it. Software may write it, a
/// VM's driver included.
const RESET_SCRATCH: u64 = 0x1458;
const BOOT_COMPLETE: u64 = 0x118234;
const BOOT_COMPLETE_MASK: u32 = 0x3ff;
/// Bit 0 reads 0 from the end of a reset's boot until the GPU has cleared its memory. Writes
/// to it change nothing (measured from the host and from a guest, T4). Until boot is complete
/// it means nothing: it read 1 twice in the first 80 ms after a reset.
const MEMORY_CLEAR_FINISHED: u64 = 0x100b20;
/// The registers above all sit in the first 2 MiB of BAR0.
const BAR0_MAP_BYTES: usize = 2 << 20;
/// PCI command register, and its memory-space enable bit.
const PCI_COMMAND: u64 = 0x4;
const PCI_COMMAND_MEMORY: u16 = 0x2;
/// gpu-admin-tools waits 5 s for each of boot and the clear.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(1);

/// The architectures whose clear this module knows how to wait for.
fn architecture(boot0: u32) -> Option<&'static str> {
    match (boot0 >> 24) & 0x1f {
        0x16 => Some("turing"),
        0x17 => Some("ampere"),
        0x19 => Some("ada"),
        _ => None,
    }
}

/// A read that did not reach the GPU: all ones (no response) or NVIDIA's
/// 0xbadfxxxx (the unit is not up).
fn unreadable(value: u32) -> bool {
    value == 0xffff_ffff || value >> 16 == 0xbadf
}

/// A VM holds the GPU: the scrub found its lease on the GPU's lock file, or
/// its VFIO group open.
#[derive(Debug)]
pub struct GpuBusy(pub String);

impl std::fmt::Display for GpuBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GpuBusy {}

/// Milliseconds spent in each part of a successful scrub.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScrubTimings {
    pub architecture: String,
    pub reset_ms: f64,
    pub boot_ms: f64,
    pub clear_ms: f64,
    pub total_ms: f64,
}

fn ms(since: Instant) -> f64 {
    (since.elapsed().as_secs_f64() * 1e6).round() / 1e3
}

/// The first 2 MiB of BAR0, mapped through sysfs `resource0`.
struct Bar0 {
    map: memmap2::MmapMut,
}

impl Bar0 {
    fn open(path: &Path) -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("opening {} (needs root)", path.display()))?;
        // SAFETY: a device BAR, accessed with volatile 32-bit loads and stores
        // only; nothing else in this process maps it.
        let map = unsafe {
            memmap2::MmapOptions::new()
                .len(BAR0_MAP_BYTES)
                .map_mut(&file)
        }
        .with_context(|| format!("mapping {}", path.display()))?;
        Ok(Self { map })
    }

    fn word(&self, offset: u64) -> *mut u32 {
        let offset = offset as usize;
        assert!(offset.is_multiple_of(4) && offset + 4 <= self.map.len());
        // SAFETY: in bounds and aligned (checked above).
        unsafe { self.map.as_ptr().add(offset) as *mut u32 }
    }

    fn read32(&self, offset: u64) -> u32 {
        // SAFETY: `word` returns an in-bounds, aligned pointer into the map.
        unsafe { std::ptr::read_volatile(self.word(offset)) }
    }

    fn write32(&self, offset: u64, value: u32) {
        // SAFETY: as for read32; the map is writable.
        unsafe { std::ptr::write_volatile(self.word(offset), value) }
    }

    /// The register's first readable value within `timeout`, or the last read.
    fn wait_readable(&self, offset: u64, timeout: Duration) -> u32 {
        let started = Instant::now();
        loop {
            let value = self.read32(offset);
            if !unreadable(value) || started.elapsed() >= timeout {
                return value;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Wait until `read32(offset) & mask == mask` from a readable register.
    fn poll(&self, name: &str, offset: u64, mask: u32, timeout: Duration) -> Result<f64> {
        let started = Instant::now();
        loop {
            let value = self.read32(offset);
            if !unreadable(value) && value & mask == mask {
                return Ok(ms(started));
            }
            if started.elapsed() >= timeout {
                bail!(
                    "{name} (BAR0 {offset:#x}) did not reach {mask:#x} within {timeout:?}; \
                     last read {value:#010x}"
                );
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

/// Restores the PCI command register on drop if the scrub had to turn on
/// memory decoding to read BAR0.
struct CommandRestore {
    config: std::fs::File,
    original: Option<u16>,
}

impl Drop for CommandRestore {
    fn drop(&mut self) {
        if let Some(original) = self.original {
            let _ = self
                .config
                .write_all_at(&original.to_le_bytes(), PCI_COMMAND);
        }
    }
}

/// Restores `power/control` on drop. vfio-pci lets an idle GPU suspend to D3
/// (`auto`), where its BAR0 reads all ones; the scrub holds it in D0 (`on`).
struct PowerRestore {
    path: PathBuf,
    original: String,
}

impl Drop for PowerRestore {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.path, &self.original);
    }
}

fn hold_in_d0(device: &Path) -> Result<PowerRestore> {
    let path = device.join("power/control");
    let original = read_trimmed(&path)?;
    std::fs::write(&path, "on").with_context(|| format!("writing 'on' to {}", path.display()))?;
    Ok(PowerRestore { path, original })
}

fn enable_memory_decoding(config_path: &Path) -> Result<CommandRestore> {
    let mut config = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(config_path)
        .with_context(|| format!("opening {} (needs root)", config_path.display()))?;
    let mut bytes = [0u8; 2];
    config.seek(SeekFrom::Start(PCI_COMMAND))?;
    config
        .read_exact(&mut bytes)
        .with_context(|| format!("reading the command register of {}", config_path.display()))?;
    let command = u16::from_le_bytes(bytes);
    if command & PCI_COMMAND_MEMORY != 0 {
        return Ok(CommandRestore {
            config,
            original: None,
        });
    }
    config
        .write_all_at(&(command | PCI_COMMAND_MEMORY).to_le_bytes(), PCI_COMMAND)
        .with_context(|| format!("enabling memory decoding in {}", config_path.display()))?;
    Ok(CommandRestore {
        config,
        original: Some(command),
    })
}

fn read_trimmed(path: &Path) -> Result<String> {
    Ok(std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?
        .trim()
        .to_string())
}

/// Reset the GPU at `sbdf` and wait until it reports its memory cleared.
///
/// `sysfs` and `dev` are normally `/sys` and `/dev`. Fails with [`GpuBusy`]
/// when the GPU's VFIO group is open, and with an error naming the step for
/// anything else.
pub fn scrub_device(
    sysfs: &Path,
    dev: &Path,
    sbdf: &str,
    timeout: Duration,
) -> Result<ScrubTimings> {
    scrub_device_with(sysfs, dev, sbdf, timeout, &sysfs_reset)
}

/// The real reset: the kernel's function reset, a bus reset for these GPUs.
fn sysfs_reset(device: &Path) -> Result<()> {
    let reset = device.join("reset");
    std::fs::write(&reset, "1").with_context(|| format!("writing {}", reset.display()))
}

/// [`scrub_device`] with the reset supplied, so a test can stand in for the
/// hardware.
pub fn scrub_device_with(
    sysfs: &Path,
    dev: &Path,
    sbdf: &str,
    timeout: Duration,
    reset: &dyn Fn(&Path) -> Result<()>,
) -> Result<ScrubTimings> {
    scrub_device_marked(sysfs, dev, sbdf, timeout, reset, &|| Ok(()))
}

/// The scrub, calling `before_touching` once the checks have passed and the
/// VFIO group is held, before the GPU is changed in any way. An error from it
/// ends the scrub with the GPU untouched.
fn scrub_device_marked(
    sysfs: &Path,
    dev: &Path,
    sbdf: &str,
    timeout: Duration,
    reset: &dyn Fn(&Path) -> Result<()>,
    before_touching: &dyn Fn() -> Result<()>,
) -> Result<ScrubTimings> {
    let started = Instant::now();
    let device = sysfs.join("bus/pci/devices").join(sbdf);
    if !device.exists() {
        bail!("no PCI device {sbdf} on this host");
    }
    let vendor = read_trimmed(&device.join("vendor"))?;
    if vendor != NVIDIA_VENDOR {
        bail!("PCI device {sbdf} has vendor {vendor}, not NVIDIA ({NVIDIA_VENDOR})");
    }
    let driver = std::fs::read_link(device.join("driver"))
        .ok()
        .and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned()));
    if driver.as_deref() != Some("vfio-pci") {
        bail!(
            "GPU {sbdf} is bound to {}, not vfio-pci; only a GPU on vfio-pci is scrubbed",
            driver.as_deref().unwrap_or("no driver")
        );
    }
    // A restore killed while it kept the open from resetting the GPU left the method empty
    // (src/gpu/reset.rs); the scrub puts `bus` back before it checks.
    let method = crate::gpu::reset::repair_reset_method(&device)?;
    if method != "bus" {
        bail!(
            "GPU {sbdf} resets by '{method}'; its memory clear runs after a secondary bus \
             reset, so reset_method must be 'bus' (echo bus > {})",
            device.join("reset_method").display()
        );
    }

    // Hold the group: while it is open no VM can open the GPU, and if a VM has
    // it open the kernel refuses this open with EBUSY.
    let _group = hold_vfio_group(&device, dev, sbdf)?;

    before_touching()?;
    // Dropped in reverse order: memory decoding, then power control.
    let _power = hold_in_d0(&device)?;
    let _command = enable_memory_decoding(&device.join("config"))?;
    let bar0 = Bar0::open(&device.join("resource0"))?;
    let boot0 = bar0.read32(PMC_BOOT_0);
    if unreadable(boot0) {
        bail!("GPU {sbdf} does not answer on BAR0 (PMC_BOOT_0 = {boot0:#010x})");
    }
    let Some(architecture) = architecture(boot0) else {
        bail!(
            "GPU {sbdf} (PMC_BOOT_0 = {boot0:#010x}, architecture {:#x}) is not Turing, Ampere \
             or Ada, the architectures whose memory clear this scrub can wait for",
            (boot0 >> 24) & 0x1f
        );
    };
    mark(&bar0, sbdf)?;

    let reset_started = Instant::now();
    reset(&device).with_context(|| format!("resetting GPU {sbdf}"))?;
    let reset_ms = ms(reset_started);
    confirm_reset(&bar0, sbdf, timeout)?;
    let boot_ms = bar0.poll("boot complete", BOOT_COMPLETE, BOOT_COMPLETE_MASK, timeout)?;
    let clear_ms = bar0.poll("memory clear finished", MEMORY_CLEAR_FINISHED, 1, timeout)?;
    Ok(ScrubTimings {
        architecture: architecture.to_string(),
        reset_ms,
        boot_ms,
        clear_ms,
        total_ms: ms(started),
    })
}

/// Set the reset scratch, which the next bus reset sets back to 0.
fn mark(bar0: &Bar0, sbdf: &str) -> Result<()> {
    bar0.write32(RESET_SCRATCH, 1);
    let scratch = bar0.read32(RESET_SCRATCH);
    if scratch != 1 {
        bail!(
            "GPU {sbdf}: the reset scratch register ({RESET_SCRATCH:#x}) reads {scratch:#x} \
             after writing 1, so the reset could not be confirmed"
        );
    }
    Ok(())
}

/// After a reset of a GPU that was marked: the scratch must read 0.
fn confirm_reset(bar0: &Bar0, sbdf: &str, timeout: Duration) -> Result<()> {
    let scratch = bar0.wait_readable(RESET_SCRATCH, timeout);
    if scratch != 0 {
        bail!(
            "GPU {sbdf} was not reset: the scratch register ({RESET_SCRATCH:#x}) set before the \
             reset still reads {scratch:#x}"
        );
    }
    Ok(())
}

/// A GPU no VM holds, awake and readable, for a restore's reset (src/gpu/reset.rs). The caller
/// holds its VFIO group for as long as this exists. Dropping it puts the command register and
/// `power/control` back; the scratch and a running clear survive the D3 the GPU then enters.
pub(crate) struct IdleGpu {
    bar0: Bar0,
    sbdf: String,
    arch: &'static str,
    // Dropped in this order: memory decoding, then power control.
    _command: CommandRestore,
    _power: PowerRestore,
}

impl IdleGpu {
    /// Fails for a GPU that does not answer, or whose clear this module cannot read.
    pub(crate) fn wake(device: &Path, sbdf: &str) -> Result<Self> {
        let power = hold_in_d0(device)?;
        let command = enable_memory_decoding(&device.join("config"))?;
        let bar0 = Bar0::open(&device.join("resource0"))?;
        let boot0 = bar0.read32(PMC_BOOT_0);
        // `unreadable` values (all ones, 0xbadfxxxx) map to no architecture, so this one check
        // also catches a GPU that does not answer.
        let Some(arch) = architecture(boot0) else {
            bail!("GPU {sbdf} reports no memory clear (PMC_BOOT_0 = {boot0:#010x})");
        };
        Ok(Self {
            bar0,
            sbdf: sbdf.to_string(),
            arch,
            _command: command,
            _power: power,
        })
    }

    /// Whether the GPU has been reset since [`Self::mark`] and is still clearing its memory.
    /// A clear that has finished is not enough: software can write the scratch, and the
    /// finished bit reads 1 on a GPU nobody reset. DESIGN.md ("The reset at the last VM's
    /// release") lists what a guest tried on a T4 to make that bit read 0. The reading was
    /// measured on Turing only, so this is false on any other architecture and the restore
    /// resets the GPU.
    pub(crate) fn is_clearing_after_a_reset(&self, timeout: Duration) -> bool {
        self.arch == "turing"
            && self
                .bar0
                .poll("boot complete", BOOT_COMPLETE, BOOT_COMPLETE_MASK, timeout)
                .is_ok()
            && self.bar0.read32(RESET_SCRATCH) == 0
            && {
                let clear = self.bar0.read32(MEMORY_CLEAR_FINISHED);
                !unreadable(clear) && clear & 1 == 0
            }
    }

    /// Mark the GPU, once it has booted (the boot writes registers).
    pub(crate) fn mark(&self, timeout: Duration) -> Result<()> {
        self.bar0
            .poll("boot complete", BOOT_COMPLETE, BOOT_COMPLETE_MASK, timeout)?;
        mark(&self.bar0, &self.sbdf)
    }

    /// Whether a reset since [`Self::mark`] happened.
    pub(crate) fn confirm_reset(&self, timeout: Duration) -> Result<()> {
        confirm_reset(&self.bar0, &self.sbdf, timeout)
    }
}

/// One GPU's record: what the fleet agent counts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuRecord {
    pub sbdf: String,
    /// Successful scrubs.
    pub scrubs: u64,
    /// Failed scrubs (each one quarantined the GPU).
    pub failures: u64,
    /// Set by a failed scrub, cleared by the next successful one.
    pub quarantined: bool,
    pub last_error: Option<String>,
    pub last_scrub: Option<ScrubTimings>,
    /// RFC 3339 time of the last scrub, either outcome.
    pub updated: Option<String>,
}

fn record_path(state_dir: &Path, sbdf: &str) -> PathBuf {
    state_dir.join(format!("{sbdf}.json"))
}

/// A GPU's record, or None if it was never scrubbed. An unreadable record is
/// an error: it may hold a quarantine.
pub fn read_record(state_dir: &Path, sbdf: &str) -> Result<Option<GpuRecord>> {
    let path = record_path(state_dir, sbdf);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("GPU record {} is not valid", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Every record in `state_dir`, sorted by address.
pub fn read_records(state_dir: &Path) -> Result<Vec<GpuRecord>> {
    let mut records = Vec::new();
    let entries = match std::fs::read_dir(state_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(records),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", state_dir.display()))
        }
    };
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(sbdf) = name.strip_suffix(".json") {
            if let Some(record) = read_record(state_dir, sbdf)? {
                records.push(record);
            }
        }
    }
    records.sort_by(|a, b| a.sbdf.cmp(&b.sbdf));
    Ok(records)
}

/// Open the GPU's VFIO group and hold it: a group has one opener, so while the returned file
/// is open no VM can open the GPU, and a GPU a VM holds is refused with [`GpuBusy`]. `device`
/// is the GPU's sysfs directory and `dev` the `/dev` the group node is under. The host scrub
/// holds it across its reset, and so does a restore's early reset (src/gpu/reset.rs), which
/// must never reset a GPU another VM is running on.
pub fn hold_vfio_group(device: &Path, dev: &Path, sbdf: &str) -> Result<std::fs::File> {
    let group = std::fs::read_link(device.join("iommu_group"))
        .with_context(|| format!("GPU {sbdf} has no IOMMU group"))?;
    let group = group
        .file_name()
        .with_context(|| format!("GPU {sbdf}: unreadable IOMMU group link"))?;
    let group_node = dev.join("vfio").join(group);
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&group_node)
    {
        Ok(file) => Ok(file),
        Err(error) if error.raw_os_error() == Some(libc::EBUSY) => Err(GpuBusy(format!(
            "GPU {sbdf} is in use: {} is open (a VM still holds it)",
            group_node.display()
        ))
        .into()),
        Err(error) => Err(error).with_context(|| format!("opening {}", group_node.display())),
    }
}

/// The GPU's lock file, `<state_dir>/<sbdf>.lock`. A scrub holds it
/// exclusively (`LOCK_EX`) and every VM given the GPU holds it shared
/// (`LOCK_SH`, [`lease_gpu`]), so a scrub never runs while a VM holds the GPU,
/// and a VM never gets a GPU between a scrub's start and its recorded outcome.
fn lock_path(state_dir: &Path, sbdf: &str) -> PathBuf {
    state_dir.join(format!("{sbdf}.lock"))
}

/// Create the state directory and the GPU's lock file if missing, readable by
/// every user: a rootless run cannot create a file in the root-owned directory,
/// and needs only to open it for reading to take a shared `flock`.
fn create_lock_file(state_dir: &Path, sbdf: &str) -> Result<std::fs::File> {
    use std::os::unix::fs::PermissionsExt;
    crate::paths::ensure_dir(state_dir)
        .with_context(|| format!("creating {}", state_dir.display()))?;
    // Root writes the records and rootless launches read them, whatever
    // root's umask.
    std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("making {} readable", state_dir.display()))?;
    let path = lock_path(state_dir, sbdf);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o644))
        .with_context(|| format!("making {} readable", path.display()))?;
    Ok(file)
}

/// Take the GPU's lock for a scrub, without waiting. A scrub holds it from
/// before it touches the GPU until its outcome is written. While a VM holds
/// the GPU's lease this fails with [`GpuBusy`].
fn lock_gpu(state_dir: &Path, sbdf: &str) -> Result<std::fs::File> {
    let lock = create_lock_file(state_dir, sbdf)?;
    let path = lock_path(state_dir, sbdf);
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => Err(GpuBusy(format!(
            "GPU {sbdf} is held by a VM, or another scrub of it is running ({} is locked); \
             nothing was done",
            path.display()
        ))
        .into()),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("locking {}", path.display()))
        }
    }
}

/// A VM's hold on a GPU: a shared `flock` on the GPU's lock file, taken before
/// the quarantine check and kept until the VM is gone. While it is held no scrub
/// can start, so the GPU the check passed is the GPU the VM gets. Each lease is
/// its own open file, so one process running several VMs holds one lease per
/// VM, and dropping one VM's lease leaves the others in place. The kernel
/// drops it when the process exits, SIGKILL included.
#[must_use = "the lease protects the GPU only while it is held"]
#[derive(Debug)]
pub struct GpuLease {
    _file: std::fs::File,
}

/// Take a VM's lease on a GPU, without waiting: a GPU being scrubbed is
/// refused. A run as root creates the lock file if it is missing; any other
/// run cannot create it in the root-owned state directory and is refused,
/// rather than run without the lease.
pub fn lease_gpu(state_dir: &Path, sbdf: &str) -> Result<GpuLease> {
    lease_gpu_as(state_dir, sbdf, nix::unistd::geteuid().is_root())
}

/// [`lease_gpu`] with whether the caller may create the lock file supplied.
pub fn lease_gpu_as(state_dir: &Path, sbdf: &str, may_create: bool) -> Result<GpuLease> {
    let path = lock_path(state_dir, sbdf);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && may_create => {
            create_lock_file(state_dir, sbdf)?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => bail!(
            "GPU {sbdf} has no lock file {}, and this run cannot create it in {}. \
             `sudo fcvm gpu scrub {sbdf}` creates it",
            path.display(),
            state_dir.display()
        ),
        Err(error) => {
            return Err(error).with_context(|| format!("opening {}", path.display()));
        }
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(GpuLease { _file: file }),
        Err(std::fs::TryLockError::WouldBlock) => bail!(
            "GPU {sbdf} is being scrubbed ({} is locked); try again when the scrub has finished",
            path.display()
        ),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("locking {} shared", path.display()))
        }
    }
}

/// Publish `record` atomically and durably: a synced temporary file renamed
/// over the old one, then the directory synced so the rename itself survives
/// a crash.
fn write_record(state_dir: &Path, record: &GpuRecord) -> Result<()> {
    let path = record_path(state_dir, &record.sbdf);
    let tmp = state_dir.join(format!(".{}.json.{}", record.sbdf, uuid::Uuid::new_v4()));
    let mut file =
        std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    file.write_all(serde_json::to_string_pretty(record)?.as_bytes())?;
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path).with_context(|| format!("publishing {}", path.display()))?;
    std::fs::File::open(state_dir)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("syncing {}", state_dir.display()))
}

/// Read, change and write a GPU's record. The caller holds its lock.
fn update_record(
    state_dir: &Path,
    sbdf: &str,
    change: impl FnOnce(&mut GpuRecord),
) -> Result<GpuRecord> {
    let mut record = read_record(state_dir, sbdf)?.unwrap_or_else(|| GpuRecord {
        sbdf: sbdf.to_string(),
        ..Default::default()
    });
    change(&mut record);
    record.updated = Some(jiff::Timestamp::now().to_string());
    write_record(state_dir, &record)?;
    Ok(record)
}

/// Apply a scrub's outcome to a record: a failure quarantines the GPU, a
/// success lifts the quarantine.
fn apply_outcome(record: &mut GpuRecord, outcome: &std::result::Result<ScrubTimings, String>) {
    match outcome {
        Ok(timings) => {
            record.scrubs += 1;
            record.quarantined = false;
            record.last_error = None;
            record.last_scrub = Some(timings.clone());
        }
        Err(error) => {
            record.failures += 1;
            record.quarantined = true;
            record.last_error = Some(error.clone());
            record.last_scrub = None;
        }
    }
}

/// Record a scrub's outcome under the GPU's lock and return the record.
pub fn record_outcome(
    state_dir: &Path,
    sbdf: &str,
    outcome: &std::result::Result<ScrubTimings, String>,
) -> Result<GpuRecord> {
    let _lock = lock_gpu(state_dir, sbdf)?;
    update_record(state_dir, sbdf, |record| apply_outcome(record, outcome))
}

/// What one `fcvm gpu scrub` did to one GPU.
#[derive(Debug, Serialize)]
pub struct ScrubReport {
    pub sbdf: String,
    /// `scrubbed`, `failed` (now quarantined) or `busy` (a VM holds the GPU,
    /// or another scrub of it is running; nothing was done and nothing recorded).
    pub outcome: &'static str,
    pub error: Option<String>,
    pub timings: Option<ScrubTimings>,
    /// The GPU's record after this scrub; absent when busy.
    pub record: Option<GpuRecord>,
}

/// Scrub one GPU and record the outcome under `state_dir`: the call the
/// fleet agent makes, and what `fcvm gpu scrub` runs for each GPU.
pub fn scrub_and_record(
    sysfs: &Path,
    dev: &Path,
    state_dir: &Path,
    sbdf: &str,
    timeout: Duration,
) -> ScrubReport {
    scrub_and_record_with(sysfs, dev, state_dir, sbdf, timeout, &sysfs_reset)
}

/// [`scrub_and_record`] with the reset supplied, for tests.
///
/// The GPU's lock is held from before the GPU is touched until the outcome is
/// written, and before the GPU is touched its record is marked quarantined
/// ("a scrub started and has not recorded its outcome"). So the record always
/// holds the latest scrub's outcome, and a scrub that dies, or cannot write its
/// outcome, leaves the GPU refused. A scrub that cannot write the mark does not
/// touch the GPU.
pub fn scrub_and_record_with(
    sysfs: &Path,
    dev: &Path,
    state_dir: &Path,
    sbdf: &str,
    timeout: Duration,
    reset: &dyn Fn(&Path) -> Result<()>,
) -> ScrubReport {
    let failed = |error: String| ScrubReport {
        sbdf: sbdf.to_string(),
        outcome: "failed",
        error: Some(error),
        timings: None,
        record: None,
    };
    let busy = |busy: &GpuBusy| ScrubReport {
        sbdf: sbdf.to_string(),
        outcome: "busy",
        error: Some(busy.to_string()),
        timings: None,
        record: None,
    };
    let _lock = match lock_gpu(state_dir, sbdf) {
        Ok(lock) => lock,
        Err(error) => match error.downcast_ref::<GpuBusy>() {
            Some(held) => return busy(held),
            None => return failed(format!("{error:#}; the GPU was not touched")),
        },
    };
    let mark = || {
        remove_clean_token(state_dir, sbdf)
            .context("removing the GPU's clean token; the GPU was not touched")?;
        update_record(state_dir, sbdf, |record| {
            record.quarantined = true;
            record.last_error = Some(format!(
                "a scrub started at {} and has not recorded its outcome",
                jiff::Timestamp::now()
            ));
        })
        .map(|_| ())
        .context("marking the GPU as being scrubbed; the GPU was not touched")
    };
    let result = scrub_device_marked(sysfs, dev, sbdf, timeout, reset, &mark);
    if let Err(error) = &result {
        if let Some(held) = error.downcast_ref::<GpuBusy>() {
            return busy(held);
        }
    }
    let outcome = result.map_err(|error| format!("{error:#}"));
    let recorded = update_record(state_dir, sbdf, |record| apply_outcome(record, &outcome));
    // The token follows the recorded success. A token that cannot be written leaves the GPU
    // usable, scrubbed by the next VM's guest as well.
    if recorded.is_ok() && outcome.is_ok() {
        if let Err(error) = write_token(state_dir, sbdf, Vouched::Cleared) {
            tracing::warn!(sbdf, error = %format!("{error:#}"), "could not write the GPU's clean token");
        }
    }
    match recorded {
        Ok(record) => ScrubReport {
            sbdf: sbdf.to_string(),
            outcome: if outcome.is_ok() {
                "scrubbed"
            } else {
                "failed"
            },
            error: outcome.as_ref().err().cloned(),
            timings: outcome.ok(),
            record: Some(record),
        },
        // The mark written before the GPU was touched still quarantines it.
        Err(record_error) => failed(format!(
            "{}recording the outcome failed: {record_error:#}",
            outcome.err().map(|e| format!("{e}; ")).unwrap_or_default()
        )),
    }
}

/// What a GPU's token says about it, for the one restore that takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vouched {
    /// No valid token: the GPU is reset and the guest scrubs it.
    Nothing,
    /// The last VM's restore marked the GPU before that VM opened it, so the GPU's registers
    /// can say whether it was reset when the VM let go ([`IdleGpu::is_clearing_after_a_reset`]).
    Marked,
    /// A host scrub reset the GPU and saw its memory cleared, and no VM has had it since.
    Cleared,
}

impl Vouched {
    /// What the token's text starts with.
    fn prefix(self) -> &'static str {
        match self {
            Vouched::Marked => "marked:",
            Vouched::Nothing | Vouched::Cleared => "",
        }
    }
}

/// The GPU's clean token, `<state_dir>/<sbdf>.clean`: present only between a successful host
/// scrub and the first VM given the GPU after it. A scrub removes it before it touches the GPU
/// and writes it, synced, once the outcome recording a success is written; a VM takes it by
/// unlinking it ([`take_clean_token`]), which succeeds for exactly one process. So the token
/// says the GPU's memory was cleared and no VM has had the GPU since, and anything that
/// interrupts either side (a failed or killed scrub, a VM killed after taking it) leaves no
/// token, which costs the next VM its in-guest scrub and never skips one that was needed.
///
/// A restore writes the same file, saying [`Vouched::Marked`], before its VM opens the GPU. Every
/// rule of the token holds for it: one restore takes it, a rootless one voids it, a scrub removes
/// it and it is valid in this boot only.
fn clean_token_path(state_dir: &Path, sbdf: &str) -> PathBuf {
    state_dir.join(format!("{sbdf}.clean"))
}

/// Remove the clean token, durably. Called under the scrub's lock before the GPU is touched.
pub(crate) fn remove_clean_token(state_dir: &Path, sbdf: &str) -> Result<()> {
    for path in [
        clean_token_path(state_dir, sbdf),
        clean_key_path(state_dir, sbdf),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("removing {}", path.display()))
            }
        }
    }
    std::fs::File::open(state_dir)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("syncing {}", state_dir.display()))
}

/// This boot's id. A token names the boot its scrub ran in, so a token that outlives the boot
/// (a host image baked with one, or a reboot) is not taken: the GPUs it would vouch for may be
/// other devices, or have been used before this fcvm saw them.
fn boot_id() -> Result<String> {
    Ok(std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .context("reading the boot id")?
        .trim()
        .to_string())
}

/// The key that makes a token valid, `<state_dir>/<sbdf>.clean-key`, readable by root only.
fn clean_key_path(state_dir: &Path, sbdf: &str) -> PathBuf {
    state_dir.join(format!("{sbdf}.clean-key"))
}

/// Write the GPU's token, durably. Called under the scrub's lock after a success is recorded, and
/// by a restore that holds the GPU's lease and handoff once it has marked the GPU.
/// The handoff lock file is created first, so wherever a token exists every restore can take
/// the GPU's handoff ([`begin_handoff`]). A token names this boot and a random nonce, and is
/// valid only while it matches the key, which holds the same and which only root can read.
/// The token is mode 0622: any user can empty it (a rootless restore does, which voids it),
/// and no one but root can read it, so no one but root can write a valid one.
pub(crate) fn write_token(state_dir: &Path, sbdf: &str, says: Vouched) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    create_handoff_file(state_dir, sbdf)?;
    let secret = format!(
        "{}{}:{}",
        says.prefix(),
        boot_id()?,
        uuid::Uuid::new_v4().simple()
    );
    // Each file is created new with mode 0600, so no other user can hold a descriptor that
    // reads the nonce; the token is opened up for emptying (`mode`) only once it is written.
    let write = |path: &Path, mode: u32| {
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("removing {}", path.display()))
            }
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .and_then(|mut file| {
                file.write_all(secret.as_bytes())?;
                file.sync_all()?;
                file.set_permissions(std::fs::Permissions::from_mode(mode))
            })
            .with_context(|| format!("writing {}", path.display()))
    };
    write(&clean_key_path(state_dir, sbdf), 0o600)?;
    write(&clean_token_path(state_dir, sbdf), 0o622)?;
    std::fs::File::open(state_dir)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("syncing {}", state_dir.display()))
}

/// The GPU's handoff lock, `<state_dir>/<sbdf>.handoff`. Every restore that attaches the GPU
/// holds it exclusively from its clean token step until its snapshot load has opened the GPU
/// ([`begin_handoff`]). Without it two restores of one GPU could interleave: one takes the
/// token and has not opened the GPU yet, the other opens it, runs a tenant and exits, and the
/// first then gets a used GPU it was told is clean. VFIO admits one opener at a time, so once
/// the holder's load has opened the GPU no other VM can have it until that VM is gone.
fn handoff_path(state_dir: &Path, sbdf: &str) -> PathBuf {
    state_dir.join(format!("{sbdf}.handoff"))
}

fn create_handoff_file(state_dir: &Path, sbdf: &str) -> Result<std::fs::File> {
    use std::os::unix::fs::PermissionsExt;
    let path = handoff_path(state_dir, sbdf);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o644))
        .with_context(|| format!("making {} readable", path.display()))?;
    Ok(file)
}

/// The handoff locks a restore holds until its load has opened its GPUs; dropping it releases
/// them, and so does the kernel when the process dies.
#[must_use = "the handoff orders restores only while it is held"]
#[derive(Debug)]
pub struct GpuHandoff {
    _locks: Vec<std::fs::File>,
}

/// Take the handoff lock of every GPU in `sbdfs`, exclusively and in address order (so two
/// restores of the same GPUs cannot deadlock), waiting for a restore that holds one. A root
/// run creates a missing lock file. A rootless run skips a missing one: lock files exist
/// wherever a token was ever written ([`write_token`]), so a GPU without one has
/// no token to race for.
pub fn begin_handoff(state_dir: &Path, sbdfs: &[String]) -> Result<GpuHandoff> {
    begin_handoff_as(state_dir, sbdfs, nix::unistd::geteuid().is_root())
}

/// [`begin_handoff`] with whether the caller may create the lock files supplied.
pub fn begin_handoff_as(
    state_dir: &Path,
    sbdfs: &[String],
    may_create: bool,
) -> Result<GpuHandoff> {
    let mut sorted: Vec<&String> = sbdfs.iter().collect();
    sorted.sort();
    sorted.dedup();
    let mut locks = Vec::with_capacity(sorted.len());
    for sbdf in sorted {
        let path = handoff_path(state_dir, sbdf);
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && may_create => {
                create_handoff_file(state_dir, sbdf)?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("opening {}", path.display())),
        };
        file.lock()
            .with_context(|| format!("locking {}", path.display()))?;
        locks.push(file);
    }
    Ok(GpuHandoff { _locks: locks })
}

/// Take the GPU's token, for a VM holding its lease and its handoff: [`Vouched::Cleared`] when a
/// host scrub cleared the GPU's memory and no VM has had the GPU since, and this caller is the
/// one VM that gets it that way. The guest's own scrub is then redundant. A root caller
/// unlinks the token, so two VMs cannot both see it clean; any other caller empties it, which
/// voids it for every later VM, since a rootless VM uses the GPU too. A token that exists and
/// can be neither unlinked nor emptied is an error: the VM must not get the GPU while a token
/// that still vouches for it remains.
pub fn take_clean_token(
    state_dir: &Path,
    sbdf: &str,
    _lease: &GpuLease,
    _handoff: &GpuHandoff,
) -> Result<Vouched> {
    take_clean_token_as(state_dir, sbdf, nix::unistd::geteuid().is_root())
}

/// [`take_clean_token`] with whether the caller can unlink the token supplied.
fn take_clean_token_as(state_dir: &Path, sbdf: &str, root: bool) -> Result<Vouched> {
    let path = clean_token_path(state_dir, sbdf);
    let gone = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    if !root {
        // Voids the token: an empty one matches no key.
        return match std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
        {
            Ok(_) => Ok(Vouched::Nothing),
            Err(error) if gone(&error) => Ok(Vouched::Nothing),
            Err(error) => Err(error).with_context(|| {
                format!(
                    "emptying {}, which would let a later VM skip its scrub of a GPU this VM used",
                    path.display()
                )
            }),
        };
    }
    // Only a scrub, which cannot run while the caller holds a lease, and a restore holding the
    // handoff write the token and the key; a rootless restore can empty the token only under
    // the handoff the caller holds. So the contents read here are the contents unlinked below.
    let key_path = clean_key_path(state_dir, sbdf);
    let written = std::fs::read_to_string(&path);
    let key = std::fs::read_to_string(&key_path).unwrap_or_default();
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if gone(&error) => return Ok(Vouched::Nothing),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "removing {}, which would let a later VM skip its scrub of a GPU this VM used",
                    path.display()
                )
            })
        }
    }
    let _ = std::fs::remove_file(&key_path);
    // Durable before the VM opens the GPU: a crash cannot bring the token back.
    let synced = std::fs::File::open(state_dir)
        .and_then(|dir| dir.sync_all())
        .is_ok();
    if !synced || key.is_empty() || !written.is_ok_and(|w| w == key) {
        return Ok(Vouched::Nothing);
    }
    let (says, rest) = match key.strip_prefix(Vouched::Marked.prefix()) {
        Some(rest) => (Vouched::Marked, rest),
        None => (Vouched::Cleared, key.as_str()),
    };
    let this_boot = boot_id().is_ok_and(|boot| rest.split(':').next() == Some(boot.as_str()));
    Ok(if this_boot { says } else { Vouched::Nothing })
}

/// Refuse a quarantined GPU. Called for every `--gpu` before the VM starts.
pub fn check_not_quarantined(state_dir: &Path, sbdf: &str) -> Result<()> {
    match read_record(state_dir, sbdf)? {
        Some(record) if record.quarantined => bail!(
            "GPU {sbdf} is quarantined: its last host scrub failed ({}) at {}. It is not \
             given to a VM until `sudo fcvm gpu scrub {sbdf}` succeeds",
            record.last_error.as_deref().unwrap_or("no error recorded"),
            record.updated.as_deref().unwrap_or("an unknown time")
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T4_BOOT0: u32 = 0x164000a1;

    /// A fake sysfs and /dev for one GPU: config space, a sparse BAR0 file
    /// with the given register values, and a VFIO group node.
    struct Fake {
        root: tempfile::TempDir,
    }

    impl Fake {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let device = root.path().join("sys/bus/pci/devices/0000:18:00.0");
            std::fs::create_dir_all(&device).unwrap();
            let driver = root.path().join("sys/bus/pci/drivers/vfio-pci");
            std::fs::create_dir_all(&driver).unwrap();
            std::os::unix::fs::symlink(&driver, device.join("driver")).unwrap();
            let group = root.path().join("sys/kernel/iommu_groups/81");
            std::fs::create_dir_all(&group).unwrap();
            std::os::unix::fs::symlink(&group, device.join("iommu_group")).unwrap();
            std::fs::create_dir_all(root.path().join("dev/vfio")).unwrap();
            std::fs::write(root.path().join("dev/vfio/81"), b"").unwrap();
            std::fs::write(device.join("vendor"), "0x10de\n").unwrap();
            std::fs::write(device.join("reset_method"), "bus\n").unwrap();
            std::fs::create_dir_all(device.join("power")).unwrap();
            std::fs::write(device.join("power/control"), "auto\n").unwrap();
            std::fs::write(device.join("reset"), "").unwrap();
            // Command register with memory decoding off, as vfio-pci leaves an
            // idle device.
            std::fs::write(device.join("config"), [0u8; 64]).unwrap();
            let bar = std::fs::File::create(device.join("resource0")).unwrap();
            bar.set_len(16 << 20).unwrap();
            let fake = Self { root };
            fake.set(PMC_BOOT_0, T4_BOOT0);
            fake.set(BOOT_COMPLETE, 0x3ff);
            fake.set(MEMORY_CLEAR_FINISHED, 1);
            fake
        }

        fn device(&self) -> PathBuf {
            self.root.path().join("sys/bus/pci/devices/0000:18:00.0")
        }

        fn set(&self, offset: u64, value: u32) {
            let bar = std::fs::OpenOptions::new()
                .write(true)
                .open(self.device().join("resource0"))
                .unwrap();
            bar.write_all_at(&value.to_le_bytes(), offset).unwrap();
        }

        /// Scrub with a reset that, like the hardware, clears the scratch
        /// register, unless `clears_scratch` is false.
        fn scrub_resetting(&self, clears_scratch: bool) -> Result<ScrubTimings> {
            scrub_device_with(
                &self.root.path().join("sys"),
                &self.root.path().join("dev"),
                "0000:18:00.0",
                Duration::from_millis(50),
                &|device: &Path| {
                    std::fs::write(device.join("reset"), "1")?;
                    if clears_scratch {
                        self.set(RESET_SCRATCH, 0);
                    }
                    Ok(())
                },
            )
        }

        fn scrub(&self) -> Result<ScrubTimings> {
            self.scrub_resetting(true)
        }
    }

    #[test]
    fn a_t4_that_reports_its_clear_is_scrubbed() {
        let fake = Fake::new();
        let timings = fake.scrub().unwrap();
        assert_eq!(timings.architecture, "turing");
        assert_eq!(
            std::fs::read_to_string(fake.device().join("reset")).unwrap(),
            "1",
            "the scrub must reset the GPU"
        );
        let config = std::fs::read(fake.device().join("config")).unwrap();
        assert_eq!(
            config[4] & PCI_COMMAND_MEMORY as u8,
            0,
            "the command register must be restored after the scrub"
        );
        assert_eq!(
            std::fs::read_to_string(fake.device().join("power/control")).unwrap(),
            "auto",
            "power control must be restored after the scrub"
        );
    }

    /// A reset that did not happen leaves the scratch register set, and the
    /// scrub must not then report the GPU's stale "cleared" bit as a clear.
    #[test]
    fn a_reset_that_did_not_happen_fails_the_scrub() {
        let fake = Fake::new();
        let error = format!("{:#}", fake.scrub_resetting(false).unwrap_err());
        assert!(error.contains("was not reset"), "{error}");
    }

    /// The scrub holds the GPU in D0 while it reads BAR0: in D3 every read is
    /// all ones.
    #[test]
    fn the_scrub_holds_the_gpu_in_d0() {
        let fake = Fake::new();
        let control = fake.device().join("power/control");
        let seen = std::cell::RefCell::new(String::new());
        scrub_device_with(
            &fake.root.path().join("sys"),
            &fake.root.path().join("dev"),
            "0000:18:00.0",
            Duration::from_millis(50),
            &|device: &Path| {
                *seen.borrow_mut() = std::fs::read_to_string(&control)?;
                std::fs::write(device.join("reset"), "1")?;
                fake.set(RESET_SCRATCH, 0);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*seen.borrow(), "on");
    }

    #[test]
    fn a_clear_that_never_finishes_fails_the_scrub() {
        let fake = Fake::new();
        fake.set(MEMORY_CLEAR_FINISHED, 0);
        let error = format!("{:#}", fake.scrub().unwrap_err());
        assert!(error.contains("memory clear finished"), "{error}");
    }

    #[test]
    fn a_gpu_that_never_boots_fails_the_scrub() {
        let fake = Fake::new();
        fake.set(BOOT_COMPLETE, 0x1ff);
        let error = format!("{:#}", fake.scrub().unwrap_err());
        assert!(error.contains("boot complete"), "{error}");
    }

    /// All ones is a GPU that does not answer, not a GPU that reports done.
    #[test]
    fn an_unanswered_read_does_not_count_as_done() {
        let fake = Fake::new();
        fake.set(BOOT_COMPLETE, 0xffff_ffff);
        assert!(fake.scrub().is_err());
        let fake = Fake::new();
        fake.set(MEMORY_CLEAR_FINISHED, 0xbadf_1001);
        assert!(fake.scrub().is_err());
        let fake = Fake::new();
        fake.set(PMC_BOOT_0, 0xffff_ffff);
        let error = format!("{:#}", fake.scrub().unwrap_err());
        assert!(error.contains("does not answer"), "{error}");
    }

    #[test]
    fn an_architecture_without_this_clear_is_refused() {
        let fake = Fake::new();
        fake.set(PMC_BOOT_0, 0x180000a1); // Hopper
        let error = format!("{:#}", fake.scrub().unwrap_err());
        assert!(error.contains("not Turing, Ampere or Ada"), "{error}");
    }

    /// is_clearing_after_a_reset requires a completed boot. Before boot the finished bit can
    /// read 0, so without the boot-complete poll a GPU that has not booted would be mistaken
    /// for one mid-clear and its reset wrongly taken over.
    #[test]
    fn is_clearing_needs_a_completed_boot() {
        let fake = Fake::new();
        fake.set(BOOT_COMPLETE, 0x1ff); // not booted
        fake.set(RESET_SCRATCH, 0);
        fake.set(MEMORY_CLEAR_FINISHED, 0);
        let gpu = IdleGpu::wake(&fake.device(), "0000:18:00.0").unwrap();
        assert!(
            !gpu.is_clearing_after_a_reset(Duration::from_millis(50)),
            "a GPU that has not booted was read as mid-clear"
        );
    }

    /// The marked-token takeover was only measured on Turing, so is_clearing_after_a_reset is
    /// false on any other architecture even when the registers would say a clear is running.
    #[test]
    fn is_clearing_is_turing_only() {
        let fake = Fake::new();
        fake.set(RESET_SCRATCH, 0);
        fake.set(MEMORY_CLEAR_FINISHED, 0); // booted, scratch clear, clearing
        let turing = IdleGpu::wake(&fake.device(), "0000:18:00.0").unwrap();
        assert!(turing.is_clearing_after_a_reset(Duration::from_millis(50)));
        drop(turing);
        fake.set(PMC_BOOT_0, 0x174000a1); // Ampere
        let ampere = IdleGpu::wake(&fake.device(), "0000:18:00.0").unwrap();
        assert!(
            !ampere.is_clearing_after_a_reset(Duration::from_millis(50)),
            "the takeover ran on a non-Turing GPU"
        );
    }

    #[test]
    fn a_gpu_without_a_bus_reset_is_refused() {
        let fake = Fake::new();
        std::fs::write(fake.device().join("reset_method"), "flr bus\n").unwrap();
        let error = format!("{:#}", fake.scrub().unwrap_err());
        assert!(error.contains("reset_method must be 'bus'"), "{error}");
        assert_eq!(
            std::fs::read_to_string(fake.device().join("reset")).unwrap(),
            "",
            "nothing may be reset when the checks fail"
        );
    }

    #[test]
    fn a_gpu_on_a_host_driver_is_refused() {
        let fake = Fake::new();
        std::fs::remove_file(fake.device().join("driver")).unwrap();
        let error = format!("{:#}", fake.scrub().unwrap_err());
        assert!(error.contains("not vfio-pci"), "{error}");
    }

    /// The scrub runs under the GPU's record lock from before the reset until
    /// its outcome is written, so a later scrub's outcome cannot be overwritten
    /// by an earlier one's; and from before the reset the record says the GPU
    /// is not clean, so a scrub that dies or cannot record leaves it refused.
    #[test]
    fn the_scrub_marks_the_gpu_and_holds_its_lock_until_the_outcome_is_recorded() {
        let fake = Fake::new();
        let state = fake.root.path().join("gpu-state");
        let sbdf = "0000:18:00.0";
        record_outcome(&state, sbdf, &Ok(ScrubTimings::default())).unwrap();
        let during = std::cell::RefCell::new(None);
        let report = scrub_and_record_with(
            &fake.root.path().join("sys"),
            &fake.root.path().join("dev"),
            &state,
            sbdf,
            Duration::from_millis(50),
            &|device: &Path| {
                let lock = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(state.join(format!("{sbdf}.lock")))?;
                let held = lock.try_lock().is_err();
                let marked = read_record(&state, sbdf)?.map(|r| r.quarantined);
                *during.borrow_mut() = Some((held, marked));
                std::fs::write(device.join("reset"), "1")?;
                fake.set(RESET_SCRATCH, 0);
                Ok(())
            },
        );
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
        assert_eq!(
            *during.borrow(),
            Some((true, Some(true))),
            "during the reset the lock must be held and the GPU marked unclean"
        );
        let after = read_record(&state, sbdf).unwrap().unwrap();
        assert!(!after.quarantined);
        assert_eq!((after.scrubs, after.failures), (2, 0));
    }

    /// A scrub that cannot record that it started does not touch the GPU.
    #[test]
    fn a_scrub_that_cannot_mark_the_gpu_does_not_reset_it() {
        let fake = Fake::new();
        let state = fake.root.path().join("not-a-directory");
        std::fs::write(&state, "").unwrap();
        let reset = std::cell::Cell::new(false);
        let report = scrub_and_record_with(
            &fake.root.path().join("sys"),
            &fake.root.path().join("dev"),
            &state,
            "0000:18:00.0",
            Duration::from_millis(50),
            &|_: &Path| {
                reset.set(true);
                Ok(())
            },
        );
        assert_eq!(report.outcome, "failed");
        assert!(
            !reset.get(),
            "the GPU was reset with no record saying a scrub had started"
        );
    }

    /// Scrub the fake GPU, recording the outcome, and say whether the reset ran.
    fn scrub_recorded(fake: &Fake, state: &Path, during: &dyn Fn()) -> (ScrubReport, bool) {
        let reset = std::cell::Cell::new(false);
        let report = scrub_and_record_with(
            &fake.root.path().join("sys"),
            &fake.root.path().join("dev"),
            state,
            "0000:18:00.0",
            Duration::from_millis(50),
            &|device: &Path| {
                reset.set(true);
                during();
                std::fs::write(device.join("reset"), "1")?;
                fake.set(RESET_SCRATCH, 0);
                Ok(())
            },
        );
        (report, reset.get())
    }

    /// A VM that passed its quarantine check holds the GPU's lease until it is
    /// gone, so a scrub that starts meanwhile is busy and touches nothing, and
    /// cannot leave a failed outcome behind for the VM's VMM to open the GPU on.
    #[test]
    fn a_scrub_is_busy_while_a_vm_holds_the_gpus_lease() {
        let fake = Fake::new();
        let state = fake.root.path().join("gpu-state");
        let sbdf = "0000:18:00.0";
        record_outcome(&state, sbdf, &Ok(ScrubTimings::default())).unwrap();
        let lease = lease_gpu_as(&state, sbdf, false).unwrap();
        let (report, reset) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "busy", "{:?}", report.error);
        assert!(!reset, "the GPU was reset under a VM's lease");
        let record = read_record(&state, sbdf).unwrap().unwrap();
        assert!(!record.quarantined, "a busy scrub changed the record");
        assert_eq!((record.scrubs, record.failures), (1, 0));
        drop(lease);
        let (report, reset) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
        assert!(reset);
    }

    /// A successful scrub leaves a clean token that exactly one VM takes; the token is gone
    /// while the GPU is being touched, and a failed scrub leaves none.
    #[test]
    fn the_clean_token_goes_to_one_vm_after_a_successful_scrub() {
        let fake = Fake::new();
        let state = fake.root.path().join("gpu-state");
        let sbdf = "0000:18:00.0";
        let token = clean_token_path(&state, sbdf);
        let (report, _) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
        assert!(token.exists(), "a successful scrub left no clean token");
        assert_eq!(
            take_clean_token_as(&state, sbdf, true).unwrap(),
            Vouched::Cleared
        );
        assert_eq!(
            take_clean_token_as(&state, sbdf, true).unwrap(),
            Vouched::Nothing,
            "a second VM was told the GPU is clean"
        );
        // A token left from an earlier scrub is gone before the next scrub touches the GPU.
        let (report, _) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
        let seen = std::cell::Cell::new(true);
        let (report, _) = scrub_recorded(&fake, &state, &|| seen.set(token.exists()));
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
        assert!(
            !seen.get(),
            "the clean token was present while the GPU was reset"
        );
        // A token from another boot is taken (so it cannot be taken again) but vouches for
        // nothing.
        std::fs::write(&token, "another-boot").unwrap();
        assert_eq!(
            take_clean_token_as(&state, sbdf, true).unwrap(),
            Vouched::Nothing,
            "a token from another boot was honoured"
        );
        assert!(!token.exists());
        // A rootless VM that gets the GPU voids the token for every VM after it.
        let (report, _) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
        assert_eq!(
            take_clean_token_as(&state, sbdf, false).unwrap(),
            Vouched::Nothing
        );
        assert_eq!(
            take_clean_token_as(&state, sbdf, true).unwrap(),
            Vouched::Nothing,
            "a token survived a rootless VM"
        );
        // A token anyone could write (this boot's id, readable by all) is not a valid one:
        // only the key, which only root can read, makes it valid.
        let (report, _) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
        assert_eq!(
            take_clean_token_as(&state, sbdf, false).unwrap(),
            Vouched::Nothing
        );
        std::fs::write(&token, boot_id().unwrap()).unwrap();
        assert_eq!(
            take_clean_token_as(&state, sbdf, true).unwrap(),
            Vouched::Nothing,
            "a token rewritten with the boot id was honoured"
        );
        // The key is root's alone and the token cannot be read back by others.
        use std::os::unix::fs::PermissionsExt;
        let (report, _) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&clean_key_path(&state, sbdf)), 0o600);
        assert_eq!(mode(&token), 0o622);
        assert_eq!(
            take_clean_token_as(&state, sbdf, true).unwrap(),
            Vouched::Cleared
        );
        // A scrub that fails after the reset leaves no token.
        let failed = scrub_and_record_with(
            &fake.root.path().join("sys"),
            &fake.root.path().join("dev"),
            &state,
            sbdf,
            Duration::from_millis(50),
            &|_device: &Path| anyhow::bail!("the reset failed"),
        );
        assert_eq!(failed.outcome, "failed");
        assert!(!token.exists(), "a failed scrub left a clean token");
    }

    /// A token that cannot be voided stops the restore instead of reading as not clean, which
    /// would leave it vouching for a GPU the VM is about to use.
    #[test]
    fn a_token_that_cannot_be_voided_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let fake = Fake::new();
        let state = fake.root.path().join("gpu-state");
        let sbdf = "0000:18:00.0";
        let (report, _) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
        let token = clean_token_path(&state, sbdf);
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o444)).unwrap();
        if nix::unistd::geteuid().is_root() {
            return; // root writes a read-only file anyway
        }
        assert!(
            take_clean_token_as(&state, sbdf, false).is_err(),
            "a token the restore could not empty read as not clean"
        );
    }

    /// A restore's token says the GPU was marked, never that it is clean; one restore takes it
    /// and a rootless one voids it.
    #[test]
    fn a_marked_token_never_says_the_gpu_is_clean() {
        let root = tempfile::tempdir().unwrap();
        let (state, sbdf) = (root.path(), "0000:18:00.0");
        write_token(state, sbdf, Vouched::Marked).unwrap();
        let written = std::fs::read_to_string(clean_token_path(state, sbdf)).unwrap();
        assert_ne!(
            written.split(':').next(),
            Some(boot_id().unwrap().as_str()),
            "an fcvm that knows only clean tokens would take this one as clean"
        );
        assert_eq!(
            take_clean_token_as(state, sbdf, true).unwrap(),
            Vouched::Marked
        );
        assert_eq!(
            take_clean_token_as(state, sbdf, true).unwrap(),
            Vouched::Nothing
        );
        write_token(state, sbdf, Vouched::Marked).unwrap();
        take_clean_token_as(state, sbdf, false).unwrap();
        assert_eq!(
            take_clean_token_as(state, sbdf, true).unwrap(),
            Vouched::Nothing,
            "a rootless restore did not void the mark"
        );
    }

    /// A `marked:` token from another boot vouches for nothing: without the this-boot check a
    /// token baked into the host image or left by a reboot would be taken as a mark, so the
    /// GPU it names, which may be a different device now, would skip its reset.
    #[test]
    fn a_marked_token_from_another_boot_is_not_taken() {
        let root = tempfile::tempdir().unwrap();
        let (state, sbdf) = (root.path(), "0000:18:00.0");
        create_handoff_file(state, sbdf).unwrap();
        // A valid token (its key matches) but naming a boot that is not this one.
        let other = "marked:00000000-0000-0000-0000-000000000000:deadbeef";
        std::fs::write(clean_key_path(state, sbdf), other).unwrap();
        std::fs::write(clean_token_path(state, sbdf), other).unwrap();
        assert_ne!(
            boot_id().unwrap(),
            "00000000-0000-0000-0000-000000000000",
            "the test's placeholder boot id collided with the real one"
        );
        assert_eq!(
            take_clean_token_as(state, sbdf, true).unwrap(),
            Vouched::Nothing,
            "a marked token from another boot was honoured"
        );
    }

    /// The token and its key are created new with mode 0600 and written before the token is
    /// opened up, so no other user can hold a descriptor that reads the nonce. A race on file
    /// modes has no runtime test; the source pins it.
    #[test]
    fn the_clean_token_is_created_private_before_it_is_written() {
        let source = include_str!("scrub.rs");
        let start = source.find("fn write_token(").expect("no write_token");
        let body = &source[start..start + source[start..].find("\n}\n").unwrap()];
        let at = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("no `{needle}`"));
        assert!(
            !body.contains("File::create("),
            "a file is created with the umask's mode"
        );
        assert!(at(".create_new(true)") < at(".mode(0o600)"));
        assert!(at(".mode(0o600)") < at("file.write_all(secret.as_bytes())"));
        assert!(
            at("file.write_all(secret.as_bytes())")
                < at("set_permissions(std::fs::Permissions::from_mode(mode))"),
            "the token is opened up before its nonce is written"
        );
    }

    /// A restore holding a GPU's handoff keeps every other restore of that GPU from starting
    /// its own until the first lets go, whatever order the GPUs were named in; a scrub creates
    /// the lock file a rootless restore needs.
    #[test]
    fn a_handoff_excludes_another_handoff_of_the_same_gpu() {
        let fake = Fake::new();
        let state = fake.root.path().join("gpu-state");
        let (report, _) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
        assert!(
            handoff_path(&state, "0000:18:00.0").exists(),
            "the scrub made no handoff lock"
        );
        let gpus = vec!["0000:19:00.0".to_string(), "0000:18:00.0".to_string()];
        let first = begin_handoff_as(&state, &gpus, true).unwrap();
        let probe = std::fs::File::open(handoff_path(&state, "0000:18:00.0")).unwrap();
        assert!(
            matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            "a second restore could take the handoff of a GPU being handed off"
        );
        let state2 = state.clone();
        let reversed: Vec<String> = gpus.iter().rev().cloned().collect();
        let waiter =
            std::thread::spawn(move || begin_handoff_as(&state2, &reversed, false).map(|_| ()));
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !waiter.is_finished(),
            "the second handoff did not wait for the first"
        );
        drop(first);
        waiter.join().unwrap().unwrap();
        // A rootless restore of a GPU no scrub ever touched has no lock file and nothing to
        // wait for.
        let empty = fake.root.path().join("no-scrub");
        std::fs::create_dir_all(&empty).unwrap();
        let _nothing_to_wait_for = begin_handoff_as(&empty, &gpus, false).unwrap();
    }

    /// The lease belongs to the VM, not the process: one process running two
    /// VMs on the GPU (`fcvm serve`) keeps it held until the last one is gone.
    #[test]
    fn each_vm_holds_its_own_lease() {
        let fake = Fake::new();
        let state = fake.root.path().join("gpu-state");
        let sbdf = "0000:18:00.0";
        record_outcome(&state, sbdf, &Ok(ScrubTimings::default())).unwrap();
        let first = lease_gpu_as(&state, sbdf, false).unwrap();
        let second = lease_gpu_as(&state, sbdf, false).unwrap();
        drop(first);
        let (report, reset) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "busy", "{:?}", report.error);
        assert!(!reset);
        drop(second);
        let (report, _) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
    }

    /// A launch that checks while a scrub runs is refused at once.
    #[test]
    fn a_launch_during_a_scrub_is_refused() {
        let fake = Fake::new();
        let state = fake.root.path().join("gpu-state");
        let sbdf = "0000:18:00.0";
        let leased = std::cell::RefCell::new(None);
        let (report, _) = scrub_recorded(&fake, &state, &|| {
            *leased.borrow_mut() =
                Some(lease_gpu_as(&state, sbdf, true).map_err(|e| format!("{e:#}")));
        });
        assert_eq!(report.outcome, "scrubbed", "{:?}", report.error);
        let leased = leased.into_inner().expect("the reset did not run");
        let error = leased.expect_err("a VM got the GPU's lease during a scrub");
        assert!(error.contains("is being scrubbed"), "{error}");
    }

    /// A run that cannot create the GPU's lock file (rootless, in the root-owned
    /// state directory) is refused rather than run without the lease; root
    /// creates it, readable by every user.
    #[test]
    fn a_run_that_cannot_create_the_lock_file_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("gpu");
        let sbdf = "0000:18:00.0";
        let error = format!("{:#}", lease_gpu_as(&state, sbdf, false).unwrap_err());
        assert!(
            error.contains("no lock file") && error.contains("sudo fcvm gpu scrub 0000:18:00.0"),
            "{error}"
        );
        // nextest runs each test in its own process, so the umask is ours.
        let old = unsafe { libc::umask(0o077) };
        let leased = lease_gpu_as(&state, sbdf, true);
        unsafe { libc::umask(old) };
        let lease = leased.unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&state.join(format!("{sbdf}.lock"))), 0o644);
        drop(lease);
        drop(lease_gpu_as(&state, sbdf, false).expect("a rootless run uses the file root created"));
    }

    /// The fleet host's boot creates each GPU's lock file without replacing one that
    /// exists: a launch may already hold its lease on that inode, and a new inode under
    /// the same name would let a scrub lock it while the launch's lease is held.
    #[test]
    fn the_host_boot_creates_lock_files_without_replacing_a_leased_one() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let script = include_str!("../../fleet/ami/host/bind-vfio.sh");
        let function = script
            .lines()
            .find(|line| line.starts_with("make_lock_file() {"))
            .expect("bind-vfio.sh has no make_lock_file");
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("gpu");
        let sbdf = "0000:18:00.0";
        let path = lock_path(&state, sbdf);
        let run = || {
            let status = std::process::Command::new("bash")
                .arg("-c")
                .arg(format!("set -eu\n{function}\nmake_lock_file \"$1\""))
                .arg("bash")
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success(), "make_lock_file failed: {status}");
        };
        std::fs::create_dir_all(&state).unwrap();
        run();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let lease = lease_gpu_as(&state, sbdf, false).unwrap();
        let leased_inode = std::fs::metadata(&path).unwrap().ino();
        run();
        assert_eq!(
            std::fs::metadata(&path).unwrap().ino(),
            leased_inode,
            "the boot replaced a lock file a VM holds its lease on"
        );
        let fake = Fake::new();
        let (report, reset) = scrub_recorded(&fake, &state, &|| {});
        assert_eq!(report.outcome, "busy", "{:?}", report.error);
        assert!(!reset);
        drop(lease);
    }

    /// Root writes the records and rootless launches read them, so a record
    /// and its directory are readable by everyone whatever root's umask.
    #[test]
    fn records_are_readable_by_rootless_launches_under_any_umask() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("gpu");
        // nextest runs each test in its own process, so the umask is ours.
        let old = unsafe { libc::umask(0o077) };
        let recorded = record_outcome(&state, "0000:18:00.0", &Ok(ScrubTimings::default()));
        unsafe { libc::umask(old) };
        recorded.unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&state), 0o755, "state directory");
        assert_eq!(mode(&state.join("0000:18:00.0.json")), 0o644, "record");
        assert_eq!(mode(&state.join("0000:18:00.0.lock")), 0o644, "lock file");
    }

    /// A record is published by rename, and the directory is synced after
    /// it, or a crash can bring back the record the rename replaced.
    #[test]
    fn a_published_record_is_synced_with_its_directory() {
        let code = include_str!("scrub.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let body = &code[code
            .find("fn write_record(")
            .expect("records are not written by write_record")..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let rename = body.find("std::fs::rename(").expect("no rename");
        let dir_sync = body[rename..]
            .find("File::open(state_dir)")
            .expect("the directory is not synced after the rename");
        assert!(body[rename + dir_sync..].contains(".sync_all()"));
    }

    #[test]
    fn a_failed_scrub_quarantines_the_gpu_until_one_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let sbdf = "0000:18:00.0";
        assert!(check_not_quarantined(dir.path(), sbdf).is_ok());

        let failed = record_outcome(dir.path(), sbdf, &Err("boot never completed".into())).unwrap();
        assert!(failed.quarantined);
        assert_eq!((failed.scrubs, failed.failures), (0, 1));
        let refused = format!("{:#}", check_not_quarantined(dir.path(), sbdf).unwrap_err());
        assert!(
            refused.contains("quarantined") && refused.contains("boot never completed"),
            "{refused}"
        );

        let ok = record_outcome(dir.path(), sbdf, &Ok(ScrubTimings::default())).unwrap();
        assert!(!ok.quarantined);
        assert_eq!((ok.scrubs, ok.failures), (1, 1));
        assert!(check_not_quarantined(dir.path(), sbdf).is_ok());
        assert_eq!(read_records(dir.path()).unwrap(), vec![ok]);
    }

    /// A record that cannot be read may hold a quarantine, so it refuses.
    #[test]
    fn an_unreadable_record_refuses_the_gpu() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("0000:18:00.0.json"), "{not json").unwrap();
        assert!(check_not_quarantined(dir.path(), "0000:18:00.0").is_err());
    }
}
