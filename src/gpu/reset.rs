//! When a restore's GPUs are reset, so the T4's own memory clear overlaps the restore.
//!
//! vfio-pci resets a GPU when a VMM opens it (`vfio_pci_core_enable`: `pci_try_reset_function`),
//! and the Firecracker fork resets it again through `VFIO_DEVICE_RESET`. A Turing to Ada GPU
//! then clears its memory, about 0.9 s, and the guest's nvidia-persistenced waits for it
//! (DESIGN.md, "GPU guest memory: prefilled hugepages"). The open comes late in the restore,
//! after the memory prefill and most of the snapshot load, so most of the clear lands on the
//! guest's GPU phase.
//!
//! A root restore therefore takes the reset out of the open ([`prepare_open`]): it resets each
//! GPU itself through sysfs as soon as it holds the GPU's handoff, unless the GPU has been reset
//! since its last VM, and then writes an empty `reset_method` so neither the open nor
//! `VFIO_DEVICE_RESET` resets it again. The guard it returns writes `bus` back once the load has
//! opened the GPU, and the next restore or scrub repairs a `reset_method` a killed restore left
//! empty.
//!
//! Two things say a GPU has been reset since its last VM. One is a host scrub's clean token. The
//! other is the reset vfio-pci does when the last VM's VMM lets the GPU go, however it ended.
//! The kernel does not report whether that reset happened, so each root restore marks the GPU
//! (a register a bus reset sets to 0) before its VM opens it, and records the mark in the GPU's
//! token. The next restore keeps the release's reset when the token says the GPU was marked, the
//! mark is gone and the GPU is still clearing its memory, which only a reset starts. Anything
//! else is reset here, and the mark says whether that reset happened.
//!
//! Why every VM still gets a GPU reset since its last tenant: the restore holds the GPU's lease
//! (no scrub runs) and its handoff (no other restore takes or opens the GPU) from before this
//! reset, or before taking the token that stands for an earlier one, until its load has
//! opened the GPU, after which VFIO keeps the GPU to this VM. A rootless restore cannot write
//! sysfs and keeps the reset at the open. The memory property also holds without any reset: the
//! guest scrubs unless the token says the host did (src/gpu/scrub.rs), or the restore confirmed
//! every GPU's reset ([`OpenWithoutReset::reset_confirmed`]) and the guest then reads from each
//! GPU that its clear has finished (fc-agent `bring_up`).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::{info, warn};

use super::scrub::{IdleGpu, Vouched};

/// How long a GPU may take to boot after a reset (measured: 0.11 s on a T4).
const BOOT_TIMEOUT: Duration = Duration::from_secs(2);

/// What the open must leave alone, and what to put back.
#[must_use = "dropping the guard puts the GPUs' reset method back"]
#[derive(Debug)]
pub struct OpenWithoutReset {
    devices: Vec<PathBuf>,
    /// Every GPU was seen to have been reset since its last VM and to have booted, so the
    /// register that says its memory clear has finished speaks of that reset.
    pub reset_confirmed: bool,
}

impl Drop for OpenWithoutReset {
    fn drop(&mut self) {
        for device in &self.devices {
            if let Err(error) = write_reset_method(device, "bus") {
                warn!(device = %device.display(), error = %format!("{error:#}"),
                    "could not restore the GPU's reset method; the next restore or scrub repairs it");
            }
        }
    }
}

fn write_reset_method(device: &Path, method: &str) -> Result<()> {
    let path = device.join("reset_method");
    std::fs::write(&path, method)
        .with_context(|| format!("writing {method:?} to {}", path.display()))
}

/// Read a GPU's reset method and put `bus` back where a killed restore left none. The scrub
/// and every root restore call this before they rely on the method.
pub fn repair_reset_method(device: &Path) -> Result<String> {
    let path = device.join("reset_method");
    let method = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?
        .trim()
        .to_string();
    if method.is_empty() {
        warn!(device = %device.display(), "a GPU's reset method was left empty; restoring bus");
        write_reset_method(device, "bus")?;
        return Ok("bus".to_string());
    }
    Ok(method)
}

/// For a restore holding the leases and the handoff of `gpus`, each with what its token said:
/// reset each GPU now unless it has been reset since its last VM, mark it for the next restore,
/// then keep the open from resetting it again. Only a GPU whose reset method is `bus` is
/// handled; any other is left to the open. `reset` stands in for the sysfs write in tests.
pub fn prepare_open(
    sysfs: &Path,
    dev: &Path,
    state_dir: &Path,
    gpus: &[(String, Vouched)],
    reset: &dyn Fn(&Path) -> Result<()>,
) -> Result<OpenWithoutReset> {
    let mut guard = OpenWithoutReset {
        devices: Vec::with_capacity(gpus.len()),
        reset_confirmed: true,
    };
    for (sbdf, vouched) in gpus {
        let device = sysfs.join("bus/pci/devices").join(sbdf);
        if repair_reset_method(&device)? != "bus" {
            guard.reset_confirmed = false;
            continue;
        }
        // The handoff orders fcvm's restores, not a VM that already runs: a second restore of
        // a GPU in use must not reset it under that VM. Holding the group refuses a GPU a VM
        // has open (as the load's own open would) and keeps any VM from opening it meanwhile.
        let _group = crate::gpu::scrub::hold_vfio_group(&device, dev, sbdf)?;
        guard.reset_confirmed &= reset_since_last_vm(&device, state_dir, sbdf, *vouched, reset)?;
        // From here the guard owns the method: a failure below still puts `bus` back.
        guard.devices.push(device.clone());
        // A newline, not nothing: a write of zero bytes never reaches the attribute's store,
        // and the store reads "\n" as the empty list that turns every reset method off.
        write_reset_method(&device, "\n")?;
    }
    Ok(guard)
}

/// Leave the GPU, whose VFIO group the caller holds, reset since its last VM and marked for the
/// next restore. Returns whether that reset was confirmed; without a confirmation the GPU was
/// reset as far as the kernel says, and the guest scrubs.
fn reset_since_last_vm(
    device: &Path,
    state_dir: &Path,
    sbdf: &str,
    vouched: Vouched,
    reset: &dyn Fn(&Path) -> Result<()>,
) -> Result<bool> {
    let started = Instant::now();
    let gpu = IdleGpu::wake(device, sbdf)
        .inspect_err(|error| {
            info!(sbdf, reason = %format!("{error:#}"), "the GPU's reset cannot be confirmed")
        })
        .ok();
    let stands = match vouched {
        Vouched::Cleared => true,
        Vouched::Marked => gpu
            .as_ref()
            .is_some_and(|gpu| gpu.is_clearing_after_a_reset(BOOT_TIMEOUT)),
        Vouched::Nothing => false,
    };
    let mut confirmed = stands;
    if !stands {
        let marked = gpu.as_ref().filter(|gpu| gpu.mark(BOOT_TIMEOUT).is_ok());
        reset(device).with_context(|| format!("resetting GPU {sbdf}"))?;
        if let Some(gpu) = marked {
            gpu.confirm_reset(BOOT_TIMEOUT)?;
            confirmed = true;
        }
    }
    // The mark comes first: a token without a mark would let the next restore keep a reset
    // from before this VM opened the GPU. (A warm snapshot of that VM closes the GPU, whose
    // reset removes the mark under the token; what the next restore then goes by is the clear.)
    // Marking also waits for the boot, before which the clear's register says nothing.
    if let Some(gpu) = &gpu {
        let recorded = gpu.mark(BOOT_TIMEOUT).and_then(|()| {
            super::scrub::write_token(state_dir, sbdf, Vouched::Marked).inspect_err(|_| {
                let _ = super::scrub::remove_clean_token(state_dir, sbdf);
            })
        });
        if let Err(error) = recorded {
            warn!(sbdf, error = %format!("{error:#}"),
                "could not mark the GPU; the next restore resets it");
            confirmed = false;
        }
    }
    info!(
        sbdf,
        ms = started.elapsed().as_millis() as u64,
        reset = !stands,
        confirmed,
        "the GPU is reset since its last VM, before the restore opens it"
    );
    Ok(confirmed)
}

/// [`prepare_open`] running on a thread of its own, beside the restore's prefill. Dropping it,
/// on any way out of the restore, waits for the thread: the reset and the reset method are
/// changed only while the restore still holds the GPUs' leases and handoff, which it releases
/// after this (they are declared before it, so they are dropped after it).
#[derive(Debug)]
pub struct EarlyReset(Option<std::thread::JoinHandle<Result<OpenWithoutReset>>>);

impl EarlyReset {
    /// Start [`prepare_open`] for `gpus` with the sysfs reset.
    pub fn start(gpus: Vec<(String, Vouched)>) -> Result<Self> {
        Self::start_with(move || {
            prepare_open(
                Path::new("/sys"),
                Path::new("/dev"),
                &super::scrub::state_dir(),
                &gpus,
                &sysfs_reset,
            )
        })
    }

    fn start_with(
        work: impl FnOnce() -> Result<OpenWithoutReset> + Send + 'static,
    ) -> Result<Self> {
        let thread = std::thread::Builder::new()
            .name("fcvm-gpu-reset".into())
            .spawn(work)
            .context("starting the GPU reset thread")?;
        Ok(Self(Some(thread)))
    }

    /// Wait for the reset and take the guard that keeps the open from resetting again.
    pub fn finish(mut self) -> Result<OpenWithoutReset> {
        let thread = self.0.take().expect("finished once");
        thread
            .join()
            .map_err(|_| anyhow::anyhow!("the GPU reset thread panicked"))?
    }
}

impl Drop for EarlyReset {
    fn drop(&mut self) {
        // The guard in the result, if any, puts the reset method back as it drops.
        if let Some(thread) = self.0.take() {
            let _ = thread.join();
        }
    }
}

/// The sysfs reset (`<device>/reset`), the one the host scrub uses.
pub fn sysfs_reset(device: &Path) -> Result<()> {
    let path = device.join("reset");
    std::fs::write(&path, "1").with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_gpu(root: &Path, sbdf: &str, method: &str) -> PathBuf {
        let device = root.join("bus/pci/devices").join(sbdf);
        std::fs::create_dir_all(&device).unwrap();
        std::fs::write(device.join("reset_method"), method).unwrap();
        let group = root.join("kernel/iommu_groups").join(sbdf);
        std::fs::create_dir_all(&group).unwrap();
        std::os::unix::fs::symlink(&group, device.join("iommu_group")).unwrap();
        std::fs::create_dir_all(root.join("dev/vfio")).unwrap();
        std::fs::write(root.join("dev/vfio").join(sbdf), b"").unwrap();
        device
    }

    fn method(device: &Path) -> String {
        std::fs::read_to_string(device.join("reset_method")).unwrap()
    }

    /// What the guard writes to turn the open's reset off must reach the store: a zero-byte
    /// write never does, and the kernel reads a newline as the empty list.
    #[test]
    fn the_open_reset_is_turned_off_with_a_newline() {
        let root = tempfile::tempdir().unwrap();
        let device = fake_gpu(root.path(), "0000:18:00.0", "bus\n");
        let guard = prepare_open(
            root.path(),
            &root.path().join("dev"),
            root.path(),
            &[("0000:18:00.0".into(), Vouched::Cleared)],
            &|_| Ok(()),
        )
        .unwrap();
        assert_eq!(method(&device), "\n");
        drop(guard);
    }

    /// Without the token the GPU is reset before the open, the open is told not to reset it,
    /// and dropping the guard puts the method back.
    #[test]
    fn a_gpu_without_a_token_is_reset_early_and_not_at_the_open() {
        let root = tempfile::tempdir().unwrap();
        let device = fake_gpu(root.path(), "0000:18:00.0", "bus\n");
        let resets = std::cell::Cell::new(0);
        let guard = prepare_open(
            root.path(),
            &root.path().join("dev"),
            root.path(),
            &[("0000:18:00.0".into(), Vouched::Nothing)],
            &|_| {
                resets.set(resets.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(resets.get(), 1, "the GPU was not reset before the open");
        assert_eq!(
            method(&device).trim(),
            "",
            "the open would reset the GPU again"
        );
        drop(guard);
        assert_eq!(method(&device), "bus");
    }

    /// With the token the host scrub's reset stands: no reset here and none at the open.
    #[test]
    fn a_host_scrubbed_gpu_is_not_reset_again() {
        let root = tempfile::tempdir().unwrap();
        let device = fake_gpu(root.path(), "0000:18:00.0", "bus\n");
        let guard = prepare_open(
            root.path(),
            &root.path().join("dev"),
            root.path(),
            &[("0000:18:00.0".into(), Vouched::Cleared)],
            &|_| panic!("a host-scrubbed GPU was reset again"),
        )
        .unwrap();
        assert_eq!(method(&device).trim(), "");
        drop(guard);
        assert_eq!(method(&device), "bus");
    }

    /// A method a killed restore left empty is repaired, and that GPU is reset like any other;
    /// a GPU on another method is left to the open.
    #[test]
    fn an_empty_method_is_repaired_and_another_method_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let left = fake_gpu(root.path(), "0000:18:00.0", "\n");
        let other = fake_gpu(root.path(), "0000:19:00.0", "flr\n");
        let resets = std::cell::Cell::new(0);
        let guard = prepare_open(
            root.path(),
            &root.path().join("dev"),
            root.path(),
            &[
                ("0000:18:00.0".into(), Vouched::Nothing),
                ("0000:19:00.0".into(), Vouched::Nothing),
            ],
            &|_| {
                resets.set(resets.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(resets.get(), 1);
        assert_eq!(method(&left).trim(), "");
        assert_eq!(
            method(&other),
            "flr\n",
            "a GPU on another reset method was changed"
        );
        drop(guard);
        assert_eq!(method(&left), "bus");
    }

    /// A restore that leaves before it collects the reset waits for it, and the method is back
    /// to `bus` when it has left, so nothing changes the GPU after its locks are released.
    #[test]
    fn dropping_an_early_reset_waits_for_it_and_restores_the_method() {
        let root = tempfile::tempdir().unwrap();
        let device = fake_gpu(root.path(), "0000:18:00.0", "bus\n");
        let sysfs = root.path().to_path_buf();
        let task = EarlyReset::start_with(move || {
            prepare_open(
                &sysfs,
                &sysfs.join("dev"),
                &sysfs,
                &[("0000:18:00.0".into(), Vouched::Nothing)],
                &|_| {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    Ok(())
                },
            )
        })
        .unwrap();
        drop(task);
        assert_eq!(
            method(&device),
            "bus",
            "the reset was still running after the drop"
        );
    }

    /// A GPU whose VFIO group cannot be held is never reset: the group is held before the
    /// reset, as the host scrub holds it, so a GPU a running VM has open is refused (EBUSY on
    /// hardware; here the group node is missing).
    #[test]
    fn a_gpu_whose_group_cannot_be_held_is_not_reset() {
        let root = tempfile::tempdir().unwrap();
        fake_gpu(root.path(), "0000:18:00.0", "bus\n");
        std::fs::remove_file(root.path().join("dev/vfio/0000:18:00.0")).unwrap();
        let error = prepare_open(
            root.path(),
            &root.path().join("dev"),
            root.path(),
            &[("0000:18:00.0".into(), Vouched::Nothing)],
            &|_| panic!("reset a GPU whose group was not held"),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("opening"), "{error:#}");
        let source = include_str!("reset.rs");
        let body = &source[source.find("pub fn prepare_open(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(
            body.find("hold_vfio_group(").unwrap() < body.find("reset_since_last_vm(").unwrap(),
            "the reset runs before the group is held"
        );
    }

    /// A reset that fails leaves the method as it was and fails the restore.
    #[test]
    fn a_failed_reset_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let device = fake_gpu(root.path(), "0000:18:00.0", "bus\n");
        let error = prepare_open(
            root.path(),
            &root.path().join("dev"),
            root.path(),
            &[("0000:18:00.0".into(), Vouched::Nothing)],
            &|_| anyhow::bail!("no"),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("resetting GPU"));
        assert_eq!(method(&device), "bus\n");
    }

    const SBDF: &str = "0000:18:00.0";
    const SCRATCH: u64 = 0x1458;
    const BOOTED: u64 = 0x118234;
    const CLEARED: u64 = 0x100b20;

    /// A [`fake_gpu`] whose registers can be read: a booted T4 that is not clearing.
    fn readable_gpu(root: &Path) -> PathBuf {
        readable_gpu_at(root, SBDF)
    }

    /// [`readable_gpu`] at a chosen address, so a test can place more than one GPU.
    fn readable_gpu_at(root: &Path, sbdf: &str) -> PathBuf {
        let device = fake_gpu(root, sbdf, "bus\n");
        std::fs::create_dir_all(device.join("power")).unwrap();
        std::fs::write(device.join("power/control"), "auto\n").unwrap();
        std::fs::write(device.join("config"), [0u8; 64]).unwrap();
        let bar = std::fs::File::create(device.join("resource0")).unwrap();
        bar.set_len(16 << 20).unwrap();
        set(&device, 0, 0x164000a1);
        set(&device, BOOTED, 0x3ff);
        set(&device, CLEARED, 1);
        device
    }

    fn set(device: &Path, register: u64, value: u32) {
        use std::os::unix::fs::FileExt;
        std::fs::OpenOptions::new()
            .write(true)
            .open(device.join("resource0"))
            .unwrap()
            .write_all_at(&value.to_le_bytes(), register)
            .unwrap();
    }

    fn get(device: &Path, register: u64) -> u32 {
        use std::os::unix::fs::FileExt;
        let mut value = [0; 4];
        std::fs::File::open(device.join("resource0"))
            .unwrap()
            .read_exact_at(&mut value, register)
            .unwrap();
        u32::from_le_bytes(value)
    }

    /// What a bus reset does to the registers.
    fn bus_reset(device: &Path) -> Result<()> {
        set(device, SCRATCH, 0);
        set(device, CLEARED, 0);
        Ok(())
    }

    /// One root restore's reset step with what its token said: how often it reset the GPU, and
    /// whether the guest is told the reset is confirmed.
    fn restore(root: &Path, says: Vouched, reset: &dyn Fn(&Path) -> Result<()>) -> (u32, bool) {
        let resets = std::cell::Cell::new(0);
        let open = prepare_open(
            root,
            &root.join("dev"),
            root,
            &[(SBDF.into(), says)],
            &|device| {
                resets.set(resets.get() + 1);
                reset(device)
            },
        )
        .unwrap();
        (resets.get(), open.reset_confirmed)
    }

    /// The reset at the last VM's release stands only with every part of its evidence: the
    /// token says that VM's restore marked the GPU, the mark is gone, the GPU has booted and it
    /// is still clearing its memory. Without any one of them the GPU is reset here.
    #[test]
    fn the_releases_reset_stands_only_with_all_its_evidence() {
        let root = tempfile::tempdir().unwrap();
        let device = readable_gpu(root.path());
        let case = |says, scratch, cleared| {
            set(&device, SCRATCH, scratch);
            set(&device, CLEARED, cleared);
            restore(root.path(), says, &bus_reset)
        };
        assert_eq!(case(Vouched::Marked, 0, 0), (0, true), "not taken over");
        assert_eq!(case(Vouched::Nothing, 0, 0), (1, true), "no mark recorded");
        assert_eq!(case(Vouched::Marked, 1, 0), (1, true), "the mark is there");
        assert_eq!(case(Vouched::Marked, 0, 1), (1, true), "no clear running");
        assert_eq!(
            case(Vouched::Marked, 0, u32::MAX),
            (1, true),
            "the clear is unreadable"
        );
        assert_eq!(
            case(Vouched::Cleared, 1, 1),
            (0, true),
            "a host scrub's reset"
        );
    }

    /// Every root restore leaves the GPU marked, and its token saying so, for the next one.
    #[test]
    fn a_restore_marks_the_gpu_before_its_vm_opens_it() {
        let root = tempfile::tempdir().unwrap();
        let device = readable_gpu(root.path());
        restore(root.path(), Vouched::Nothing, &bus_reset);
        assert_eq!(get(&device, SCRATCH), 1);
        let token = std::fs::read_to_string(root.path().join(format!("{SBDF}.clean"))).unwrap();
        assert!(token.starts_with("marked:"), "{token}");
        // Killed before its VM opened the GPU: nothing reset it, so the next restore does.
        assert_eq!(restore(root.path(), Vouched::Marked, &bus_reset), (1, true));
    }

    /// A reset the kernel reported but the GPU did not have fails the restore.
    #[test]
    fn a_reset_that_did_not_happen_fails_the_restore() {
        let root = tempfile::tempdir().unwrap();
        readable_gpu(root.path());
        let error = prepare_open(
            root.path(),
            &root.path().join("dev"),
            root.path(),
            &[(SBDF.into(), Vouched::Nothing)],
            &|_| Ok(()),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("was not reset"), "{error:#}");
    }

    /// A GPU whose registers cannot be read, or whose mark cannot be recorded, is reset and its
    /// guest scrubs.
    #[test]
    fn without_a_mark_the_reset_is_not_confirmed() {
        let root = tempfile::tempdir().unwrap();
        let device = readable_gpu(root.path());
        set(&device, 0, u32::MAX);
        assert_eq!(
            restore(root.path(), Vouched::Marked, &bus_reset),
            (1, false)
        );
        set(&device, 0, 0x164000a1);
        std::fs::create_dir(root.path().join(format!("{SBDF}.clean"))).unwrap();
        assert_eq!(
            restore(root.path(), Vouched::Nothing, &bus_reset),
            (1, false),
            "confirmed without a record of the mark"
        );
    }

    /// A GPU left to the open because its reset method is not `bus` is never reported as a
    /// confirmed reset, even beside a readable `bus` GPU that was reset and confirmed here.
    /// Without that, a restore would tell the guest a GPU was reset when the open had not yet
    /// reset it.
    #[test]
    fn a_gpu_left_to_the_open_is_not_confirmed() {
        let root = tempfile::tempdir().unwrap();
        let _bus = readable_gpu_at(root.path(), SBDF);
        let flr = fake_gpu(root.path(), "0000:19:00.0", "flr\n");
        let resets = std::cell::Cell::new(0);
        let open = prepare_open(
            root.path(),
            &root.path().join("dev"),
            root.path(),
            &[
                (SBDF.into(), Vouched::Nothing),
                ("0000:19:00.0".into(), Vouched::Nothing),
            ],
            &|device| {
                resets.set(resets.get() + 1);
                bus_reset(device)
            },
        )
        .unwrap();
        assert!(
            !open.reset_confirmed,
            "a GPU left to the open was reported as a confirmed reset"
        );
        assert_eq!(resets.get(), 1, "only the bus GPU is reset here");
        assert_eq!(
            method(&flr),
            "flr\n",
            "the flr GPU, left to the open, was changed"
        );
        drop(open);
    }

    /// Keeping the release's reset and confirming one are Turing only. An Ampere GPU in the state
    /// a Turing GPU is taken over in is reset, its guest is not told so, and it leaves no token.
    #[test]
    fn only_a_turing_reset_is_kept_or_confirmed() {
        let root = tempfile::tempdir().unwrap();
        let device = readable_gpu(root.path());
        set(&device, SCRATCH, 0);
        set(&device, CLEARED, 0); // booted, scratch clear, clearing
        assert_eq!(
            restore(root.path(), Vouched::Marked, &bus_reset),
            (0, true),
            "a Turing GPU mid-clear was not taken over"
        );
        set(&device, SCRATCH, 0);
        set(&device, CLEARED, 0);
        set(&device, 0, 0x174000a1); // Ampere
        assert_eq!(
            restore(root.path(), Vouched::Marked, &bus_reset),
            (1, false),
            "an Ampere GPU was taken over, or its guest was told not to scrub"
        );
    }

    /// The recording step marks the GPU before it writes the token. A token written first
    /// would let the next restore keep a reset from before this VM. No runtime test separates
    /// the two writes; the source pins their order.
    #[test]
    fn the_recording_marks_before_it_writes_the_token() {
        let source = include_str!("reset.rs");
        let body = &source[source.find("fn reset_since_last_vm(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let record = &body[body.find("if let Some(gpu) = &gpu {").unwrap()..];
        assert!(
            record.find("gpu.mark(").unwrap() < record.find("write_token(").unwrap(),
            "the token is written before the GPU is marked"
        );
    }
}
