//! How the guest gets its image disk: as a virtio-blk drive, or as a read-only
//! virtio-pmem device it mounts with DAX.
//!
//! The overlay storage image is one read-only ext4 file that every VM of the image
//! attaches. As a drive, each guest reads it into a page cache of its own. As
//! virtio-pmem mounted `dax=always`, its files' pages map from the host's page cache.

use std::fmt;
use std::os::unix::fs::FileExt;
use std::path::Path;

use anyhow::{Context, Result};

use crate::storage::pmem::PMEM_ALIGNMENT;

/// The block size a DAX mount needs: the guest's page size.
const DAX_BLOCK_SIZE: u64 = 4096;

/// The longest file attached as virtio-pmem, as a multiple of the VM's memory. The guest keeps
/// a `struct page` for each 4 KiB of the device in its own memory for as long as it runs: an
/// 8 GiB image took 150 MiB of a 512 MiB VM. At this limit it is 1/16 of the memory or a
/// little more.
const MAX_LEN_PER_GUEST_MEMORY: u64 = 4;

/// What decides how one image disk is attached.
#[derive(Debug, Clone)]
pub(crate) struct ImageDiskFacts {
    /// The VMM is Firecracker.
    pub firecracker: bool,
    /// `--image-mode overlay`: the guest mounts the file and never writes it.
    pub overlay: bool,
    /// The guest boots the kernel fcvm's own config names, which has virtio-pmem and DAX.
    pub fcvm_kernel: bool,
    /// The kernel profile attaches the NVIDIA driver image, so a snapshot of the VM can be
    /// given a GPU at restore.
    pub gpu_profile: bool,
    /// Why `--pmem` refuses the filesystem the file is on, when it does.
    pub filesystem_refusal: Option<&'static str>,
    /// The file's length.
    pub len: u64,
    /// The VM's memory in bytes.
    pub guest_memory: u64,
    /// The file is an ext4 filesystem that mounts with DAX ([`dax_capable_ext4`]).
    pub dax_ext4: bool,
}

impl ImageDiskFacts {
    /// The facts about the image disk at `path`, for a VM of which the rest is given.
    pub(crate) fn of(
        path: &Path,
        firecracker: bool,
        overlay: bool,
        fcvm_kernel: bool,
        gpu_profile: bool,
        guest_memory: u64,
    ) -> Result<Self> {
        let len = std::fs::metadata(path)
            .with_context(|| format!("reading the length of {}", path.display()))?
            .len();
        Ok(Self {
            firecracker,
            overlay,
            fcvm_kernel,
            gpu_profile,
            filesystem_refusal: filesystem_refusal(path)?,
            len,
            guest_memory,
            dax_ext4: dax_capable_ext4(path)?,
        })
    }
}

/// Why the image disk is a drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriveReason {
    NotFirecracker,
    NotOverlay,
    NotFcvmKernel,
    GpuProfile,
    Filesystem(&'static str),
    Unaligned,
    TooLargeForMemory,
    NotDaxExt4,
}

impl fmt::Display for DriveReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFirecracker => f.write_str("the hypervisor is not Firecracker"),
            Self::NotOverlay => f.write_str("the image mode is not overlay"),
            Self::NotFcvmKernel => f.write_str("the guest kernel is not fcvm's own"),
            Self::GpuProfile => f.write_str("a restore of this kernel profile can take a GPU"),
            Self::Filesystem(name) => {
                write!(f, "the image cache is on {name}, which --pmem refuses")
            }
            Self::Unaligned => f.write_str("the file's length is not a multiple of 2 MiB"),
            Self::TooLargeForMemory => write!(
                f,
                "the file is more than {MAX_LEN_PER_GUEST_MEMORY} times the VM's memory"
            ),
            Self::NotDaxExt4 => f.write_str("the file is not an ext4 that mounts with DAX"),
        }
    }
}

/// Why the image disk has to be a drive, or None when it is attached as virtio-pmem.
pub(crate) fn drive_reason(facts: &ImageDiskFacts) -> Option<DriveReason> {
    if !facts.firecracker {
        Some(DriveReason::NotFirecracker)
    } else if !facts.overlay {
        Some(DriveReason::NotOverlay)
    } else if !facts.fcvm_kernel {
        Some(DriveReason::NotFcvmKernel)
    } else if facts.gpu_profile {
        Some(DriveReason::GpuProfile)
    } else if let Some(name) = facts.filesystem_refusal {
        Some(DriveReason::Filesystem(name))
    } else if facts.len == 0 || !facts.len.is_multiple_of(PMEM_ALIGNMENT) {
        Some(DriveReason::Unaligned)
    } else if facts.len > facts.guest_memory.saturating_mul(MAX_LEN_PER_GUEST_MEMORY) {
        Some(DriveReason::TooLargeForMemory)
    } else if !facts.dax_ext4 {
        Some(DriveReason::NotDaxExt4)
    } else {
        None
    }
}

/// The guest device of the image disk. The user's devices keep their names: as virtio-pmem
/// the image comes after the `--pmem` images, as a drive after the `--disk` and `--disk-dir`
/// drives (`/dev/vda` is the root disk).
pub(crate) fn image_device_path(
    pmem: bool,
    disks: usize,
    disk_dirs: usize,
    pmem_images: usize,
) -> String {
    if pmem {
        format!("/dev/pmem{pmem_images}")
    } else {
        format!("/dev/vd{}", (b'b' + (disks + disk_dirs) as u8) as char)
    }
}

/// Whether the file at `path` is an ext4 filesystem a DAX mount takes: blocks of the guest's
/// page size, and no inline data. A `podman-store:` file is the user's, made with whatever
/// options the user chose.
pub(crate) fn dax_capable_ext4(path: &Path) -> Result<bool> {
    const SUPERBLOCK_AT: u64 = 1024;
    const MAGIC: u16 = 0xEF53;
    const INCOMPAT_INLINE_DATA: u32 = 0x8000;
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut superblock = [0u8; 100];
    match file.read_exact_at(&mut superblock, SUPERBLOCK_AT) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    }
    let word = |at: usize| u32::from_le_bytes(superblock[at..at + 4].try_into().expect("4 bytes"));
    let magic = u16::from_le_bytes([superblock[56], superblock[57]]);
    let block_size = 1024u64.checked_shl(word(24));
    Ok(
        magic == MAGIC
            && block_size == Some(DAX_BLOCK_SIZE)
            && word(96) & INCOMPAT_INLINE_DATA == 0,
    )
}

/// Why `--pmem` refuses the filesystem that holds the file at `path`, when it does.
pub(crate) fn filesystem_refusal(path: &Path) -> Result<Option<&'static str>> {
    let found = nix::sys::statfs::statfs(path)
        .with_context(|| format!("finding the filesystem of {}", path.display()))?;
    Ok(
        crate::storage::pmem_store::unverifiable_filesystem(found.filesystem_type())
            .map(|(name, _)| name),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Facts under which the image is virtio-pmem.
    fn pmem() -> ImageDiskFacts {
        ImageDiskFacts {
            firecracker: true,
            overlay: true,
            fcvm_kernel: true,
            gpu_profile: false,
            filesystem_refusal: None,
            len: 3 * PMEM_ALIGNMENT,
            guest_memory: 512 << 20,
            dax_ext4: true,
        }
    }

    #[test]
    fn an_overlay_image_on_fcvms_kernel_is_virtio_pmem() {
        assert_eq!(drive_reason(&pmem()), None);
    }

    fn reason_when(change: impl FnOnce(&mut ImageDiskFacts)) -> Option<DriveReason> {
        let mut facts = pmem();
        change(&mut facts);
        drive_reason(&facts)
    }

    #[test]
    fn another_hypervisor_gets_a_drive() {
        let reason = reason_when(|facts| facts.firecracker = false);
        assert_eq!(reason, Some(DriveReason::NotFirecracker));
    }

    #[test]
    fn another_image_mode_gets_a_drive() {
        let reason = reason_when(|facts| facts.overlay = false);
        assert_eq!(reason, Some(DriveReason::NotOverlay));
    }

    #[test]
    fn a_kernel_fcvm_does_not_name_gets_a_drive() {
        let reason = reason_when(|facts| facts.fcvm_kernel = false);
        assert_eq!(reason, Some(DriveReason::NotFcvmKernel));
    }

    #[test]
    fn a_gpu_profile_gets_a_drive() {
        let reason = reason_when(|facts| facts.gpu_profile = true);
        assert_eq!(reason, Some(DriveReason::GpuProfile));
    }

    #[test]
    fn a_filesystem_that_pmem_refuses_gets_a_drive() {
        let reason = reason_when(|facts| facts.filesystem_refusal = Some("FUSE"));
        assert_eq!(reason, Some(DriveReason::Filesystem("FUSE")));
    }

    #[test]
    fn a_length_that_is_no_multiple_of_2_mib_gets_a_drive() {
        for len in [0, PMEM_ALIGNMENT + 4096] {
            let reason = reason_when(|facts| facts.len = len);
            assert_eq!(reason, Some(DriveReason::Unaligned), "{len} bytes");
        }
    }

    #[test]
    fn an_image_of_more_than_4_times_the_memory_gets_a_drive() {
        let of_len = |len| reason_when(|facts| facts.len = len);
        assert_eq!(of_len(2 << 30), None);
        let larger = (2 << 30) + PMEM_ALIGNMENT;
        assert_eq!(of_len(larger), Some(DriveReason::TooLargeForMemory));
    }

    #[test]
    fn a_filesystem_that_dax_does_not_take_gets_a_drive() {
        let reason = reason_when(|facts| facts.dax_ext4 = false);
        assert_eq!(reason, Some(DriveReason::NotDaxExt4));
    }

    #[test]
    fn the_image_comes_after_the_users_devices() {
        // One --pmem image keeps /dev/pmem0, whatever drives there are.
        assert_eq!(image_device_path(true, 2, 1, 1), "/dev/pmem1");
        assert_eq!(image_device_path(true, 0, 0, 0), "/dev/pmem0");
        assert_eq!(image_device_path(false, 2, 1, 1), "/dev/vde");
    }

    fn ext4(dir: &Path, name: &str, options: &[&str]) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::File::create(&path)
            .unwrap()
            .set_len(8 << 20)
            .unwrap();
        let made = crate::utils::sbin_command("mkfs.ext4")
            .args(["-q", "-F"])
            .args(options)
            .arg(&path)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        path
    }

    #[test]
    fn dax_takes_4_kib_blocks_without_inline_data() {
        let dir = tempfile::tempdir().unwrap();
        let taken = ext4(dir.path(), "4k", &["-b", "4096"]);
        assert!(dax_capable_ext4(&taken).unwrap());
        let small = ext4(dir.path(), "1k", &["-b", "1024"]);
        assert!(!dax_capable_ext4(&small).unwrap());
        let inline = ext4(dir.path(), "inline", &["-b", "4096", "-O", "inline_data"]);
        assert!(!dax_capable_ext4(&inline).unwrap());
        let other = dir.path().join("zeros");
        std::fs::write(&other, vec![0u8; 8192]).unwrap();
        assert!(!dax_capable_ext4(&other).unwrap());
        std::fs::write(&other, "short").unwrap();
        assert!(!dax_capable_ext4(&other).unwrap());
    }
}
