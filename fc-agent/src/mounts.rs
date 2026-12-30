use anyhow::{Context, Result};
use std::thread;

use crate::types::{ExtraDiskMount, NfsMount, PmemMount, VolumeMount};

/// Check if a path has an active FUSE mount by examining /proc/self/mountinfo.
fn is_fuse_mounted(path: &str) -> bool {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    // mountinfo format: 36 35 98:0 /mnt1 /mnt2 rw,... - type source options
    // Field 5 (0-indexed: 4) is the mount point. Match exactly to avoid
    // partial path matches (e.g., "/mnt/data" matching "/mnt/data2").
    mounts.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.get(4) == Some(&path) && (line.contains("fuse") || line.contains("FUSE"))
    })
}

/// Whether `inner` lies inside `outer`, compared path component by component.
fn is_inside(inner: &str, outer: &str) -> bool {
    let (inner, outer) = (std::path::Path::new(inner), std::path::Path::new(outer));
    inner != outer && inner.starts_with(outer)
}

/// The order to mount `volumes` in: groups of indexes into `volumes`, each
/// group mounted and ready before the next one starts.
///
/// A volume whose guest path lies inside another volume's comes in a later
/// group than that volume. Its mount point is a directory of the outer
/// volume, so the outer one has to be mounted first: mounted second, it would
/// cover the inner mount. Volumes in one group do not contain each other and
/// are mounted together.
fn mount_levels(volumes: &[VolumeMount]) -> Vec<Vec<usize>> {
    let mut levels: Vec<Vec<usize>> = Vec::new();
    for (index, volume) in volumes.iter().enumerate() {
        let depth = volumes
            .iter()
            .filter(|outer| is_inside(&volume.guest_path, &outer.guest_path))
            .count();
        if levels.len() <= depth {
            levels.resize_with(depth + 1, Vec::new);
        }
        levels[depth].push(index);
    }
    levels.retain(|level| !level.is_empty());
    levels
}

/// Mount FUSE volumes from host via vsock. Returns list of mounted paths.
///
/// Uses reconnectable mounts: when vsock connections die (e.g., after
/// snapshot), the multiplexer automatically reconnects and re-sends
/// pending requests. The kernel FUSE session stays alive — no remount needed.
///
/// A read-only volume is mounted read-only, so a mount point inside one cannot
/// be created here. fcvm refuses such a plan before it boots the VM unless the
/// mount point is already a directory of that volume
/// (checked_volume_mappings in src/commands/podman/types.rs).
///
/// Each volume goes into `record` once its mount is ready, which is after every volume
/// of its level has started, so a later volume of the same level can already cover it.
pub fn mount_fuse_volumes(
    volumes: &[VolumeMount],
    record: &mut MountRecord,
) -> Result<Vec<String>> {
    let threads = std::cell::RefCell::new(std::collections::HashMap::new());
    mount_in_levels(
        volumes,
        |volume| {
            let ended = start_fuse_mount(volume)?;
            threads
                .borrow_mut()
                .insert(volume.guest_path.clone(), ended);
            Ok(())
        },
        |volume| {
            let ended = threads
                .borrow_mut()
                .remove(&volume.guest_path)
                .expect("a volume is waited for after it was started");
            let path = std::path::Path::new(&volume.guest_path);
            // Both: the mount is FUSE (not the empty directory a failed mount leaves) and
            // it answers.
            wait_for_fuse_mount(volume, &ended, FUSE_MOUNT_PATIENCE, || {
                is_fuse_mounted(&volume.guest_path) && std::fs::read_dir(path).is_ok()
            })?;
            record.record("FUSE volume", &volume.guest_path)
        },
    )
}

/// How long a started mount may take to be usable.
const FUSE_MOUNT_PATIENCE: std::time::Duration = std::time::Duration::from_secs(30);

/// A started mount's thread, as its waiter sees it. A mount that is up says nothing; the
/// thread sends once, when it ends, why it ended.
type MountEnded = std::sync::mpsc::Receiver<String>;

/// Start the mounts of `volumes` one group of `mount_levels` at a time, and
/// wait for every mount of a group before the next group starts: the next
/// group creates its mount points inside this one's mounts. Returns the guest
/// paths in the order they were started.
fn mount_in_levels(
    volumes: &[VolumeMount],
    mut start: impl FnMut(&VolumeMount) -> Result<()>,
    mut wait_until_ready: impl FnMut(&VolumeMount) -> Result<()>,
) -> Result<Vec<String>> {
    let mut mounted_paths = Vec::new();
    for level in mount_levels(volumes) {
        for &index in &level {
            start(&volumes[index])?;
            mounted_paths.push(volumes[index].guest_path.clone());
        }
        for &index in &level {
            wait_until_ready(&volumes[index])?;
        }
    }
    Ok(mounted_paths)
}

/// Create the volume's mount point and start its mount on a thread of its own. The
/// thread's end is the returned receiver's one message.
fn start_fuse_mount(vol: &VolumeMount) -> Result<MountEnded> {
    eprintln!(
        "[fc-agent] mounting FUSE volume at {} via vsock port {}",
        vol.guest_path, vol.vsock_port
    );

    let mount_path = std::path::Path::new(&vol.guest_path);
    if mount_path.exists() {
        eprintln!("[fc-agent] mount point exists, attempting to unmount stale mount...");
        let _ = std::process::Command::new("umount")
            .arg("-l")
            .arg(&vol.guest_path)
            .output();
    }

    if let Err(e) = std::fs::create_dir_all(&vol.guest_path) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(e).with_context(|| format!("creating mount point: {}", vol.guest_path));
        }
    }

    let path = vol.guest_path.clone();
    let port = vol.vsock_port;
    let read_only = vol.read_only;

    let (ended_tx, ended) = std::sync::mpsc::channel();
    thread::spawn(move || {
        eprintln!("[fc-agent] fuse: starting reconnectable mount at {}", path);
        let why = match crate::fuse::mount_vsock_reconnectable(port, &path, read_only) {
            Ok(()) => "it was unmounted".to_string(),
            Err(e) => {
                // An `ERROR:` line: the host logs it as a warning, so a job log has the
                // cause and not only the waiter's report of it.
                eprintln!("[fc-agent] ERROR: FUSE mount at {} failed: {:#}", path, e);
                format!("{e:#}")
            }
        };
        eprintln!("[fc-agent] fuse: mount at {} exited", path);
        // The waiter may be gone: a mount that was up ends long after its wait.
        let _ = ended_tx.send(why);
    });
    Ok(ended)
}

/// Wait for a started mount to be usable (`usable`), for at most `patience`. The mount's
/// thread ending first is the mount's failure, reported at once with what the thread
/// said: nothing is mounting any more, so there is nothing to wait for.
fn wait_for_fuse_mount(
    vol: &VolumeMount,
    ended: &MountEnded,
    patience: std::time::Duration,
    mut usable: impl FnMut() -> bool,
) -> Result<()> {
    use std::sync::mpsc::RecvTimeoutError;
    let started = std::time::Instant::now();
    loop {
        if usable() {
            eprintln!(
                "[fc-agent] mount {} ready ({}ms)",
                vol.guest_path,
                started.elapsed().as_millis()
            );
            return Ok(());
        }
        // The wait between two looks at the mount is a wait for the thread's end.
        match ended.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(why) => anyhow::bail!(
                "mount {} (vsock port {}) failed after {}ms: {}",
                vol.guest_path,
                vol.vsock_port,
                started.elapsed().as_millis(),
                why
            ),
            Err(RecvTimeoutError::Disconnected) => anyhow::bail!(
                "mount {} (vsock port {}): its mount thread ended without saying why",
                vol.guest_path,
                vol.vsock_port
            ),
            Err(RecvTimeoutError::Timeout) => {}
        }
        anyhow::ensure!(
            started.elapsed() < patience,
            "mount {} (vsock port {}) not usable after {:?}; its mount thread is still running",
            vol.guest_path,
            vol.vsock_port,
            patience
        );
    }
}

/// Wait about 5 s (10 checks, 500 ms apart) for a device node to appear.
pub(crate) fn wait_for_device(device: &str) -> Result<()> {
    let device_path = std::path::Path::new(device);
    for attempt in 1..=10 {
        if device_path.exists() {
            return Ok(());
        }
        if attempt == 10 {
            break;
        }
        eprintln!(
            "[fc-agent] waiting for device {} (attempt {}/10)",
            device, attempt
        );
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    anyhow::bail!("Device {} not found after 10 attempts", device)
}

/// Mount options for a pmem device. `noload` keeps ext4 from replaying a journal
/// on a device the host mapped read-only: on aarch64 a guest write to it stops the
/// VM. `dax=always` maps file data straight from the device, so it never enters the
/// guest page cache.
pub(crate) const PMEM_MOUNT_OPTIONS: &str = "ro,noload,dax=always";

/// Arguments to `mount` for one pmem device.
fn pmem_mount_args(pmem: &PmemMount) -> Vec<String> {
    vec![
        "-t".to_string(),
        "ext4".to_string(),
        "-o".to_string(),
        PMEM_MOUNT_OPTIONS.to_string(),
        pmem.device.clone(),
        pmem.mount_path.clone(),
    ]
}

/// Undo the octal escapes /proc/mounts uses for space, tab, newline and backslash.
fn unescape_mount_field(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = (bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b)))
        .then(|| {
            u8::try_from(
                bytes[i + 1..i + 4]
                    .iter()
                    .fold(0u32, |value, digit| value * 8 + u32::from(digit - b'0')),
            )
            .ok()
        })
        .flatten();
        if let Some(byte) = octal {
            out.push(byte);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Fail unless the mount at `mount_path` in a /proc/mounts listing has DAX on.
/// Without DAX, file pages land in guest RAM and the memory snapshot, which is
/// what --pmem exists to avoid, so a mount that does not show it is an error
/// whatever the reason. The last entry for the path is the one in effect.
pub(crate) fn check_dax_mount(proc_mounts: &str, mount_path: &str) -> Result<()> {
    // /proc/mounts records the target with symlinks resolved, so compare the resolved
    // path; a path that does not resolve is compared as given.
    let resolved =
        std::fs::canonicalize(mount_path).unwrap_or_else(|_| std::path::PathBuf::from(mount_path));
    let wanted = resolved.as_path();
    let options = proc_mounts
        .lines()
        .rev()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let _source = fields.next()?;
            let target = unescape_mount_field(fields.next()?);
            let _fstype = fields.next()?;
            let options = fields.next()?;
            (std::path::Path::new(&target) == wanted).then(|| options.to_string())
        })
        .with_context(|| format!("{mount_path} is not in /proc/mounts"))?;
    anyhow::ensure!(
        options.split(',').any(|o| o == "dax" || o == "dax=always"),
        "pmem mount {mount_path} does not have DAX on (options: {options}); the image \
         must be ext4 with 4 KiB blocks (mkfs.ext4 -b 4096)"
    );
    Ok(())
}

/// The mounts fc-agent makes before the container starts, each with the mount its path
/// reaches when it is recorded. A FUSE volume is recorded once its mount is ready, after
/// every volume of its level has started; every other mount is recorded right after it
/// is made. `check_none_covered` runs after the last one and consumes the record.
#[derive(Debug, Default)]
pub struct MountRecord {
    mounts: Vec<RecordedMount>,
}

/// One mount fc-agent made.
#[derive(Debug)]
struct RecordedMount {
    /// What was mounted, as an error names it, such as "pmem /dev/pmem0".
    what: String,
    path: String,
    /// The ID of the mount `path` reached when it was recorded, which is the first
    /// field of that mount's line in /proc/self/mountinfo.
    mount_id: u64,
    /// The O_PATH descriptor `mount_id` was read from. It holds the mount, so the kernel
    /// cannot give its ID to another mount before the check, and a plain umount of it
    /// fails with EBUSY until the check drops the record.
    _pin: std::fs::File,
}

impl MountRecord {
    /// Record the mount fc-agent made at `path`. `what` names it in an error.
    pub fn record(&mut self, what: impl Into<String>, path: &str) -> Result<()> {
        let pinned = open_path(path).and_then(|file| file_mount_id(&file).map(|id| (file, id)));
        let (pin, mount_id) =
            pinned.with_context(|| format!("reading which mount {path} reaches"))?;
        self.mounts.push(RecordedMount {
            what: what.into(),
            path: path.to_string(),
            mount_id,
            _pin: pin,
        });
        Ok(())
    }

    /// Fail if a mount fc-agent made is covered or gone. A symlink in the guest, such as
    /// Ubuntu's /var/run -> /run, lets two guest paths that differ as text name one
    /// directory, which the host's check of the guest paths cannot see. Consuming the
    /// record closes the descriptors that hold its mounts, so the plain umount of the
    /// extra disks at shutdown does not fail with EBUSY.
    pub fn check_none_covered(self) -> Result<()> {
        mounts_visible(&self.mounts, path_mount_id, || {
            std::fs::read_to_string("/proc/self/mountinfo")
        })
    }
}

/// The ID of the mount `path` reaches. It follows symlinks, as the mount and the
/// container's bind mount of the path do. A mount ID names one mount, while st_dev names
/// a filesystem, which several mounts can show. It is read from the mnt_id line of
/// /proc/self/fdinfo for an O_PATH descriptor, because the libc crate does not expose
/// statx to the musl build.
fn path_mount_id(path: &str) -> std::io::Result<u64> {
    file_mount_id(&open_path(path)?)
}

/// An O_PATH descriptor for `path`, following symlinks. While it is open it holds the
/// mount it reaches.
fn open_path(path: &str) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)
}

/// The ID of the mount `file` is on, from the mnt_id line of its /proc/self/fdinfo entry.
fn file_mount_id(file: &std::fs::File) -> std::io::Result<u64> {
    use std::os::fd::AsRawFd;
    let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "fdinfo has no mnt_id line")
        })
}

/// Fail if two records reached one mount when they were recorded, or a recorded path no
/// longer reaches the mount it reached then, or can no longer be read. `mount_of` reads
/// the ID of the mount a path reaches, and `mountinfo` reads /proc/self/mountinfo, which
/// names a mount by its ID.
fn mounts_visible(
    mounts: &[RecordedMount],
    mount_of: impl Fn(&str) -> std::io::Result<u64>,
    mountinfo: impl Fn() -> std::io::Result<String>,
) -> Result<()> {
    // Mount `id` as an error names it.
    let describe = |id: u64| match mountinfo() {
        Ok(listing) => mountinfo_entry(&listing, id)
            .unwrap_or_else(|| format!("mount {id}, which /proc/self/mountinfo does not list")),
        Err(error) => format!("mount {id} (/proc/self/mountinfo cannot be read: {error})"),
    };
    // Each mount fc-agent makes is a new mount, so two records on one mount mean that one
    // of them is covered or was never mounted.
    for (at, first) in mounts.iter().enumerate() {
        if let Some(second) = mounts[at + 1..]
            .iter()
            .find(|later| later.mount_id == first.mount_id)
        {
            anyhow::bail!(
                "{} at {} and {} at {} both reached {} when fc-agent recorded them, so one \
                 of them is covered or was never mounted. Two mounts at one guest path, or \
                 at two paths a symlink in the guest joins, cannot both be reached. Mount \
                 one of them somewhere else.",
                first.what,
                first.path,
                second.what,
                second.path,
                describe(first.mount_id)
            );
        }
    }
    for mount in mounts {
        let now = match mount_of(&mount.path) {
            Ok(id) if id == mount.mount_id => continue,
            Ok(id) => id,
            Err(error) => anyhow::bail!(
                "{} at {} cannot be read after fc-agent's last mount: {error}. A mount made \
                 after it may cover a directory on the way to it, possibly through a symlink \
                 in the guest such as Ubuntu's /var/run -> /run.",
                mount.what,
                mount.path
            ),
        };
        let reached = describe(now);
        let gone =
            mountinfo().is_ok_and(|listing| mountinfo_entry(&listing, mount.mount_id).is_none());
        if gone {
            anyhow::bail!(
                "{} at {} is no longer mounted: /proc/self/mountinfo no longer lists mount \
                 {}, and the path now reaches {reached}.",
                mount.what,
                mount.path,
                mount.mount_id
            );
        }
        anyhow::bail!(
            "{} at {}: a later mount now covers it: the path reaches {reached}. A mount \
             made after this one is at or above this path, possibly through a symlink in \
             the guest such as Ubuntu's /var/run -> /run. Mount one of them somewhere else.",
            mount.what,
            mount.path
        );
    }
    Ok(())
}

/// The filesystem type, source and mount point of mount `id` in a /proc/self/mountinfo
/// listing, as "ext4 /dev/pmem1 at /run/cache".
fn mountinfo_entry(mountinfo: &str, id: u64) -> Option<String> {
    mountinfo.lines().find_map(|line| {
        // The mount ID, parent ID, major:minor, root, mount point, options and optional
        // fields, then "-", the filesystem type, the source and the superblock options.
        let (mount, filesystem) = line.split_once(" - ")?;
        let mut fields = mount.split_whitespace();
        if fields.next()?.parse::<u64>().ok()? != id {
            return None;
        }
        let mount_point = unescape_mount_field(fields.nth(3)?);
        let mut filesystem = filesystem.split_whitespace();
        let fstype = filesystem.next()?;
        let source = unescape_mount_field(filesystem.next()?);
        Some(format!("{fstype} {source} at {mount_point}"))
    })
}

/// The mount point of each block-device filesystem in a /proc/self/mountinfo listing, one
/// per device (the first mount of it listed). A block-device filesystem is one whose
/// source is a /dev node: the root disk, the extra disks and the pmem mounts. FUSE, NFS,
/// overlay, tmpfs and the other filesystems without a /dev source are left out.
pub fn block_filesystem_mount_points(mountinfo: &str) -> Vec<String> {
    let mut devices = Vec::new();
    let mut points = Vec::new();
    for line in mountinfo.lines() {
        let Some((mount, filesystem)) = line.split_once(" - ") else {
            continue;
        };
        let mut fields = mount.split_whitespace();
        let (Some(device), Some(point)) = (fields.nth(2), fields.nth(1)) else {
            continue;
        };
        let Some(source) = filesystem.split_whitespace().nth(1) else {
            continue;
        };
        if !source.starts_with("/dev/") || devices.contains(&device) {
            continue;
        }
        devices.push(device);
        points.push(unescape_mount_field(point));
    }
    points
}

/// The filesystem type and mount point of mount `id` in `mountinfo`.
fn mountinfo_type_and_point(mountinfo: &str, id: u64) -> Option<(String, String)> {
    mountinfo.lines().find_map(|line| {
        let (mount, filesystem) = line.split_once(" - ")?;
        let mut fields = mount.split_whitespace();
        if fields.next()?.parse::<u64>().ok()? != id {
            return None;
        }
        let mount_point = unescape_mount_field(fields.nth(3)?);
        let fstype = filesystem.split_whitespace().next()?.to_string();
        Some((fstype, mount_point))
    })
}

/// An NFS share as fc-agent mounted it at boot: the share, and the ID of the mount its
/// guest path reached right after the mount.
#[derive(Debug, Clone)]
pub struct MountedNfsShare {
    pub share: NfsMount,
    pub mount_id: u64,
}

/// The NFS shares fc-agent mounted, with their mount IDs: set by the boot, replaced by each
/// restore that remounts them.
pub type NfsMountRecords = std::sync::Arc<std::sync::Mutex<Option<Vec<MountedNfsShare>>>>;

/// Record which mount each share's guest path reaches, right after `mount_nfs_shares`
/// mounted them. The restore remounts that mount where it is, not whatever the guest path
/// reaches by then (#1086).
pub fn record_nfs_mounts(shares: &[NfsMount]) -> Result<Vec<MountedNfsShare>> {
    shares
        .iter()
        .map(|share| {
            let mount_id = path_mount_id(&share.mount_path).with_context(|| {
                format!("reading which mount NFS share {} reaches", share.mount_path)
            })?;
            Ok(MountedNfsShare {
                share: share.clone(),
                mount_id,
            })
        })
        .collect()
}

/// Where the restore remounts `mounted`: the mount point of the NFS mount it made at boot,
/// read from `mountinfo` by that mount's ID.
///
/// The share's guest path is not resolved again. A process in the guest that retargeted a
/// symlink on that path between the boot and the snapshot would otherwise make the restore
/// lazily unmount whatever the path reaches now (an extra disk, a FUSE volume, a pmem
/// mount) and mount the share over it, leaving the dead pre-snapshot NFS mount where it
/// was (#1086). A recorded mount that is gone, or is no longer NFS, fails the restore.
pub fn nfs_remount_point(mountinfo: &str, mounted: &MountedNfsShare) -> Result<String> {
    let (fstype, point) =
        mountinfo_type_and_point(mountinfo, mounted.mount_id).with_context(|| {
            format!(
                "NFS share {}:{} mounted at {} at boot (mount {}) is no longer mounted",
                mounted.share.host_ip,
                mounted.share.host_path,
                mounted.share.mount_path,
                mounted.mount_id
            )
        })?;
    anyhow::ensure!(
        fstype.starts_with("nfs"),
        "mount {} where NFS share {}:{} was mounted at boot is now {fstype} at {point}",
        mounted.mount_id,
        mounted.share.host_ip,
        mounted.share.host_path
    );
    Ok(point)
}

/// Mount read-only pmem devices with DAX and check /proc/mounts shows it. Returns
/// the mounted paths. Each device goes into `record` once it is mounted.
pub fn mount_pmem_devices(devices: &[PmemMount], record: &mut MountRecord) -> Result<Vec<String>> {
    let mut mounted_paths = Vec::new();
    for pmem in devices {
        if let Err(error) = mount_pmem_device(pmem, &mut mounted_paths, record) {
            // The boot fails; leave none of the devices mounted so far behind.
            unmount_paths(&mounted_paths, "pmem device");
            return Err(error);
        }
    }
    Ok(mounted_paths)
}

/// Mount one pmem device with DAX and check /proc/mounts shows it. The path is
/// recorded as soon as the device is mounted, so a failed check unmounts it too.
fn mount_pmem_device(
    pmem: &PmemMount,
    mounted_paths: &mut Vec<String>,
    record: &mut MountRecord,
) -> Result<()> {
    eprintln!(
        "[fc-agent] mounting pmem {} at {} ({PMEM_MOUNT_OPTIONS})",
        pmem.device, pmem.mount_path
    );
    std::fs::create_dir_all(&pmem.mount_path)
        .with_context(|| format!("creating mount point: {}", pmem.mount_path))?;
    wait_for_device(&pmem.device)?;
    let output = std::process::Command::new("mount")
        .args(pmem_mount_args(pmem))
        .output()
        .with_context(|| format!("mounting {} at {}", pmem.device, pmem.mount_path))?;
    if !output.status.success() {
        anyhow::bail!(
            "Failed to mount {} at {}: {}",
            pmem.device,
            pmem.mount_path,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    mounted_paths.push(pmem.mount_path.clone());
    let proc_mounts = std::fs::read_to_string("/proc/mounts").context("reading /proc/mounts")?;
    check_dax_mount(&proc_mounts, &pmem.mount_path)?;
    record.record(format!("pmem {}", pmem.device), &pmem.mount_path)?;
    eprintln!(
        "[fc-agent] pmem {} mounted at {} with DAX",
        pmem.device, pmem.mount_path
    );
    Ok(())
}

/// Mount extra block devices. Returns list of mounted paths. Each disk goes into
/// `record` once it is mounted.
pub fn mount_extra_disks(
    disks: &[ExtraDiskMount],
    record: &mut MountRecord,
) -> Result<Vec<String>> {
    let mut mounted_paths = Vec::new();

    for disk in disks {
        eprintln!(
            "[fc-agent] mounting extra disk {} at {} ({})",
            disk.device,
            disk.mount_path,
            if disk.read_only { "ro" } else { "rw" }
        );

        if let Err(e) = std::fs::create_dir_all(&disk.mount_path) {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e)
                    .with_context(|| format!("creating mount point: {}", disk.mount_path));
            }
        }

        wait_for_device(&disk.device)?;

        let mut mount_cmd = std::process::Command::new("mount");
        if disk.read_only {
            mount_cmd.arg("-o").arg("ro");
        }
        mount_cmd.arg(&disk.device).arg(&disk.mount_path);

        let output = mount_cmd
            .output()
            .with_context(|| format!("mounting {} at {}", disk.device, disk.mount_path))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "Failed to mount {} at {}: {}",
                disk.device,
                disk.mount_path,
                stderr
            );
        }

        eprintln!(
            "[fc-agent] extra disk {} mounted at {}",
            disk.device, disk.mount_path
        );
        mounted_paths.push(disk.mount_path.clone());
        record.record(format!("extra disk {}", disk.device), &disk.mount_path)?;
    }

    Ok(mounted_paths)
}

/// Where the guest kernel takes the request to give every NFSv4 client a new identity
/// (kernel/patches-arm64/0006-nfs-give-restored-clients-identities-of-their-own.vm.patch).
const NFS_RENEW_IDENTITIES: &str = "/sys/fs/nfs/net/nfs_client/renew_identities";

/// Give every NFSv4.0 client this guest holds (the version fc-agent mounts) a new identity and
/// have it set up its opens and locks again under it (#1737).
///
/// A restored guest's clients carry the snapshot's identity, and with it the client ID, opens
/// and locks the server gave the snapshot's VM. A second clone of the same snapshot carries the
/// same, and the server keeps one copy of that state: when one clone closed a file it held
/// across the snapshot, the other clone's open of it was gone and its next write failed with
/// EIO. The kernel appends `salt` (and the next values, one per client) to each client's owner
/// identifier, takes a new client ID and re-opens each held file, so every clone holds its own
/// opens. The salt comes from the host, since twin clones resume with the same random state.
pub fn renew_nfs_client_identities(salt: u32) -> Result<()> {
    std::fs::write(NFS_RENEW_IDENTITIES, format!("{salt:08x}"))
        .with_context(|| format!("writing {NFS_RENEW_IDENTITIES}"))
}

/// A salt for [`renew_nfs_client_identities`] from a restore epoch, the UUID the host gives
/// each restore: its first eight hex digits, never 0.
pub fn nfs_owner_salt(restore_epoch: &str) -> u32 {
    let hex: String = restore_epoch
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(8)
        .collect();
    u32::from_str_radix(&hex, 16).unwrap_or(0).max(1)
}

/// Set this guest's NFSv4 client identity (the uniquifier in its co_ownerid) to `identity`, for
/// the NFS clients created after it. A restore passes its epoch, which the host makes for each
/// restore: twin clones resume with the same random state, so the guest cannot make its own.
pub fn fresh_nfs_client_identity(identity: &str) -> Result<()> {
    std::fs::write("/sys/fs/nfs/net/nfs_client/identifier", identity)
        .context("writing /sys/fs/nfs/net/nfs_client/identifier")?;
    Ok(())
}

/// Mount NFS shares from host. Returns list of mounted paths. On a boot each share goes
/// into `record` once it is mounted. A restore remounts the shares with no record: it
/// reproduces the mounts the boot's check passed.
pub fn mount_nfs_shares(
    shares: &[NfsMount],
    mut record: Option<&mut MountRecord>,
) -> Result<Vec<String>> {
    let mut mounted_paths = Vec::new();

    for share in shares {
        let nfs_source = format!("{}:{}", share.host_ip, share.host_path);
        eprintln!(
            "[fc-agent] mounting NFS {} at {} ({})",
            nfs_source,
            share.mount_path,
            if share.read_only { "ro" } else { "rw" }
        );

        if let Err(e) = std::fs::create_dir_all(&share.mount_path) {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e)
                    .with_context(|| format!("creating NFS mount point: {}", share.mount_path));
            }
        }

        let mut mount_cmd = std::process::Command::new("mount");
        mount_cmd.arg("-t").arg("nfs");

        // NFSv4.0, not 4.1 or 4.2: a 4.1 session does not survive a restore. Requests in
        // flight at the snapshot hold slots of the snapshot's session, and the client's
        // recovery on the restored connection (BIND_CONN_TO_SESSION) waits for every slot
        // to drain, so a file held open across the snapshot stayed in D state for good
        // (gym_pairs_21, gym_pairs_25: the state manager stuck in nfs4_drain_slot_tbl).
        // 4.0 has no sessions; the same holds recover within seconds of the restore.
        let mut opts = if share.read_only {
            "ro,nfsvers=4.0,nolock".to_string()
        } else {
            "rw,nfsvers=4.0,nolock".to_string()
        };
        if let Some(port) = share.port {
            opts.push_str(&format!(",port={port}"));
        }
        mount_cmd.arg("-o").arg(opts);
        mount_cmd.arg(&nfs_source).arg(&share.mount_path);

        let output = mount_cmd
            .output()
            .with_context(|| format!("mounting NFS {} at {}", nfs_source, share.mount_path))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "Failed to mount NFS {} at {}: {}",
                nfs_source,
                share.mount_path,
                stderr
            );
        }

        eprintln!(
            "[fc-agent] NFS {} mounted at {}",
            nfs_source, share.mount_path
        );
        mounted_paths.push(share.mount_path.clone());
        if let Some(record) = record.as_deref_mut() {
            record.record(format!("NFS share {nfs_source}"), &share.mount_path)?;
        }
    }

    Ok(mounted_paths)
}

/// The mount namespaces other than fc-agent's own that hold an NFS mount at one of
/// `paths`, each as its namespace (opened while a process in it was found, so the
/// namespace outlives that process) and the paths to rebind there. The container's
/// namespace is one: podman bound each share into it when the container started. A
/// path under another of `paths` is left out, because the rebind of the outer share
/// copies the mounts under it ([`rebind_into_namespace`]), when that namespace has the
/// outer share at all. Reads each process's
/// mountinfo, which names mounts without touching the filesystems in them.
pub fn nfs_mounts_in_other_namespaces(
    paths: &[String],
) -> Result<Vec<(std::fs::File, Vec<String>)>> {
    use std::os::unix::fs::MetadataExt;
    let own = std::fs::metadata("/proc/self/ns/mnt")
        .context("reading fc-agent's mount namespace")?
        .ino();
    let mut seen = std::collections::HashSet::new();
    seen.insert(own);
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").context("listing /proc")? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        // The namespace this descriptor holds is the one whose mounts are read only if
        // the process was in it before and after the read: a process that exits or
        // changes namespace in between is skipped, and its namespace stays unseen, so
        // another process in it can still be found.
        let ns_now = || {
            std::fs::metadata(format!("/proc/{pid}/ns/mnt"))
                .ok()
                .map(|m| m.ino())
        };
        let Ok(ns) = std::fs::File::open(format!("/proc/{pid}/ns/mnt")) else {
            continue;
        };
        let Ok(ns_ino) = ns.metadata().map(|m| m.ino()) else {
            continue;
        };
        if seen.contains(&ns_ino) || ns_now() != Some(ns_ino) {
            continue;
        }
        let Ok(mountinfo) = std::fs::read_to_string(format!("/proc/{pid}/mountinfo")) else {
            continue;
        };
        if ns_now() != Some(ns_ino) {
            continue;
        }
        seen.insert(ns_ino);
        let here = outermost_nfs_mounts(&mountinfo, paths);
        if !here.is_empty() {
            found.push((ns, here));
        }
    }
    Ok(found)
}

/// The `paths` with an NFS mount in `mountinfo`, less those under another of them that
/// has one there too (the rebind of the outer one copies them).
fn outermost_nfs_mounts(mountinfo: &str, paths: &[String]) -> Vec<String> {
    let mounted: Vec<&String> = paths
        .iter()
        .filter(|path| nfs_mounted_at(mountinfo, path))
        .collect();
    mounted
        .iter()
        .filter(|path| !mounted.iter().any(|outer| is_under(path, outer)))
        .map(|path| path.to_string())
        .collect()
}

/// Whether `path` is strictly below `parent`.
fn is_under(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent)
        .is_some_and(|rest| rest.starts_with('/') || parent.ends_with('/') && !rest.is_empty())
}

/// Whether `mountinfo` (proc_pid_mountinfo(5)) has an NFS mount at `path`. The mount
/// point field escapes spaces, tabs, newlines and backslashes as octal.
fn nfs_mounted_at(mountinfo: &str, path: &str) -> bool {
    mountinfo.lines().any(|line| {
        let mut fields = line.split(' ');
        let mount_point = fields.nth(4).map(unescape_mount_field);
        let fstype = line
            .split(" - ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next());
        mount_point.as_deref() == Some(path) && matches!(fstype, Some("nfs" | "nfs4"))
    })
}

/// Replace the copy of the NFS mount at `path` that the mount namespace of `pid` holds
/// with a copy of fc-agent's own mount there. A restore remounts its shares under a
/// new NFS client (`restore::nfs_remounts`), but the container bound the snapshot's
/// mounts when it started, and those still use the snapshot's client, under the
/// identity every twin clone shares. The copy is cloned from fc-agent's mount
/// (open_tree) and attached beneath the old one at the same path (move_mount with
/// MOVE_MOUNT_BENEATH), and then the old one is detached, so a process in the
/// container resolving the path always finds a share there: detaching first left the
/// bare directory for a moment, and a program run from the share in that moment
/// failed with ENOENT. It runs on a thread of its own that enters that namespace and
/// ends with it.
pub fn rebind_into_namespace(ns: &std::fs::File, path: &str) -> Result<()> {
    const OPEN_TREE_CLONE: libc::c_uint = 1;
    const AT_RECURSIVE: libc::c_uint = 0x8000;
    const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 4;
    const MOVE_MOUNT_BENEATH: libc::c_uint = 0x200;
    let c_path = std::ffi::CString::new(path).context("NFS share path")?;
    // SAFETY: c_path is a valid NUL-terminated string; the syscall returns a new fd or -1.
    let tree = unsafe {
        libc::syscall(
            libc::SYS_open_tree,
            libc::AT_FDCWD,
            c_path.as_ptr(),
            // Recursive: the shares mounted under this one come with it.
            (OPEN_TREE_CLONE | AT_RECURSIVE | libc::O_CLOEXEC as libc::c_uint) as libc::c_ulong,
        )
    };
    if tree < 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("open_tree {path}"));
    }
    // SAFETY: the syscall returned a new descriptor this function now owns.
    let tree =
        unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(tree as i32) };
    let ns = ns
        .try_clone()
        .context("duplicating the mount namespace descriptor")?;
    let path = path.to_string();
    thread::spawn(move || -> Result<()> {
        use std::os::fd::AsRawFd;
        // A thread that shares fc-agent's filesystem context cannot enter another
        // mount namespace (setns(2)), so it takes its own first.
        // SAFETY: plain syscalls on this thread's own context and on owned descriptors.
        unsafe {
            if libc::unshare(libc::CLONE_FS) != 0 {
                return Err(std::io::Error::last_os_error()).context("unshare(CLONE_FS)");
            }
            if libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNS) != 0 {
                return Err(std::io::Error::last_os_error())
                    .context("entering the container's mount namespace");
            }
        }
        let c_path = std::ffi::CString::new(path.as_str()).context("NFS share path")?;
        let empty = c"";
        // SAFETY: tree is an open_tree descriptor; both strings are NUL-terminated.
        let moved = unsafe {
            libc::syscall(
                libc::SYS_move_mount,
                tree.as_raw_fd(),
                empty.as_ptr(),
                libc::AT_FDCWD,
                c_path.as_ptr(),
                (MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_BENEATH) as libc::c_ulong,
            )
        };
        if moved != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!("attaching the remounted share at {path} in the container's namespace")
            });
        }
        // The old copy may be held open; detaching it leaves those holders their files.
        // SAFETY: c_path is a valid NUL-terminated string.
        if unsafe { libc::umount2(c_path.as_ptr(), libc::MNT_DETACH) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!("detaching the snapshot's mount at {path} in the container's namespace")
            });
        }
        Ok(())
    })
    .join()
    .map_err(|_| anyhow::anyhow!("the thread that rebinds the NFS share panicked"))?
}

/// Unmount a list of paths with lazy unmount.
pub fn unmount_paths(paths: &[String], label: &str) {
    if paths.is_empty() {
        return;
    }
    eprintln!(
        "[fc-agent] unmounting {} {}(s) before shutdown",
        paths.len(),
        label
    );
    for path in paths {
        eprintln!("[fc-agent] unmounting {} at {}", label, path);
        match std::process::Command::new("umount")
            .arg("-l")
            .arg(path)
            .output()
        {
            Ok(output) => {
                if output.status.success() {
                    eprintln!("[fc-agent] unmounted {}", path);
                } else {
                    eprintln!(
                        "[fc-agent] umount {} failed: {}",
                        path,
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
            Err(e) => {
                eprintln!("[fc-agent] umount {} error: {}", path, e);
            }
        }
    }
}

/// Unmount disk paths (non-lazy).
pub fn unmount_disks(paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    eprintln!(
        "[fc-agent] unmounting {} extra disk(s) before shutdown",
        paths.len()
    );
    for path in paths {
        eprintln!("[fc-agent] unmounting extra disk at {}", path);
        match std::process::Command::new("umount").arg(path).output() {
            Ok(output) => {
                if output.status.success() {
                    eprintln!("[fc-agent] unmounted {}", path);
                } else {
                    eprintln!(
                        "[fc-agent] umount {} failed: {}",
                        path,
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
            Err(e) => {
                eprintln!("[fc-agent] umount {} error: {}", path, e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The root disk, an extra disk and a pmem mount are listed once each, by their first
    /// mount; a bind mount of the root disk, FUSE, NFS, overlay and tmpfs are not.
    #[test]
    fn block_filesystems_are_listed_once_per_device() {
        let mountinfo = "\
22 1 254:0 / / rw,relatime shared:1 - ext4 /dev/vda rw
23 22 0:21 / /proc rw,nosuid - proc proc rw
24 22 0:5 / /dev rw,nosuid - devtmpfs udev rw
25 22 0:24 / /run rw,nosuid - tmpfs tmpfs rw
40 22 254:16 / /mnt/data\\040disk rw,relatime - ext4 /dev/vdb rw
41 22 259:1 / /run/cache rw,relatime - ext4 /dev/pmem1 rw,dax=always
42 22 254:0 /var/lib/x /srv/x rw,relatime - ext4 /dev/vda rw
43 22 0:40 / /mnt/vol rw,relatime - fuse fuse-pipe rw,user_id=0
44 22 0:41 / /mnt/nfs rw,relatime - nfs4 10.0.2.2:/srv rw
45 22 0:42 / /var/lib/containers/storage/overlay/abc/merged rw - overlay overlay rw
";
        assert_eq!(
            block_filesystem_mount_points(mountinfo),
            ["/", "/mnt/data disk", "/run/cache"]
        );
        assert!(block_filesystem_mount_points("").is_empty());
        assert!(block_filesystem_mount_points("garbage without a separator\n").is_empty());
    }

    /// #1009: the container's copy of a share is found by its mount point and NFS type,
    /// and nothing else at that path or of that type matches.
    #[test]
    fn an_nfs_mount_is_found_by_its_mount_point_and_type() {
        let mountinfo = "\
612 590 0:58 / /mydata rw,relatime shared:1 - nfs4 10.0.0.1:/srv rw,vers=4.2
613 590 0:59 / /mydatum rw,relatime - nfs4 10.0.0.1:/srv rw,vers=4.2
614 590 0:60 / /other rw,relatime - ext4 /dev/vdb rw
615 590 0:61 / /plain rw,relatime - tmpfs tmpfs rw
";
        assert!(nfs_mounted_at(mountinfo, "/mydata"));
        assert!(!nfs_mounted_at(mountinfo, "/myda"));
        assert!(!nfs_mounted_at(mountinfo, "/other"));
        assert!(!nfs_mounted_at(mountinfo, "/plain"));
        assert!(!nfs_mounted_at("", "/mydata"));
        // The mount point field escapes a space as \040.
        let spaced = "620 590 0:62 / /data\\040files rw - nfs4 10.0.0.1:/srv rw\n";
        assert!(nfs_mounted_at(spaced, "/data files"));
        assert!(!nfs_mounted_at(spaced, "/data\\040files"));
    }

    /// A share under another share is rebound with it (open_tree is recursive), so only
    /// the outer one is listed for a namespace.
    #[test]
    fn a_nested_share_is_left_to_its_outer_share() {
        assert!(is_under("/data/inner", "/data"));
        assert!(is_under("/data/inner", "/data/"));
        assert!(!is_under("/database", "/data"));
        assert!(!is_under("/data", "/data"));
        let paths = vec!["/data".to_string(), "/data/inner".to_string()];
        let both = "1 0 0:1 / /data rw - nfs4 h:/a rw\n2 1 0:2 / /data/inner rw - nfs4 h:/b rw\n";
        assert_eq!(
            outermost_nfs_mounts(both, &paths),
            vec!["/data".to_string()]
        );
        // A namespace that has only the inner share still gets it rebound.
        let inner = "2 1 0:2 / /data/inner rw - nfs4 h:/b rw\n";
        assert_eq!(
            outermost_nfs_mounts(inner, &paths),
            vec!["/data/inner".to_string()]
        );
    }

    /// fc-agent has one block-device wait, so a change to it (a longer timeout, say) reaches
    /// every device it waits for: the overlay image, pmem and the extra disks (#1087).
    #[test]
    fn there_is_one_block_device_wait() {
        let definition = concat!("fn wait_for", "_device(");
        let definitions: usize = [include_str!("container.rs"), include_str!("mounts.rs")]
            .iter()
            .map(|source| source.matches(definition).count())
            .sum();
        assert_eq!(definitions, 1);
    }

    fn share(mount_path: &str) -> MountedNfsShare {
        MountedNfsShare {
            share: NfsMount {
                host_ip: "10.0.2.2".to_string(),
                host_path: "/export".to_string(),
                mount_path: mount_path.to_string(),
                read_only: false,
                port: None,
            },
            mount_id: 77,
        }
    }

    /// #1086: the share was mounted through `/data`, a symlink to /srv/a. Before the snapshot
    /// a process retargeted `/data` to /srv/b, where an extra disk is mounted. The restore
    /// remounts the share at the mount point of the mount the boot made (77, at /srv/a), and
    /// never touches what `/data` reaches now.
    #[test]
    fn the_restore_remounts_an_nfs_share_where_the_boot_mounted_it() {
        let mountinfo = "\
            30 1 254:0 / / rw,relatime - ext4 /dev/vda rw\n\
            77 30 0:55 / /srv/a rw,relatime - nfs4 10.0.2.2:/export rw,vers=4.2\n\
            78 30 254:16 / /srv/b rw,relatime - ext4 /dev/vdb rw\n";
        assert_eq!(
            nfs_remount_point(mountinfo, &share("/data")).unwrap(),
            "/srv/a"
        );
    }

    /// A recorded mount that is gone, or that is no longer NFS, fails the restore instead of
    /// mounting the share over another mount.
    #[test]
    fn a_recorded_nfs_mount_that_is_gone_or_not_nfs_fails_the_remount() {
        let gone = "30 1 254:0 / / rw - ext4 /dev/vda rw\n";
        let error = nfs_remount_point(gone, &share("/data")).unwrap_err();
        assert!(
            format!("{error:#}").contains("no longer mounted"),
            "{error:#}"
        );
        let reused =
            "30 1 254:0 / / rw - ext4 /dev/vda rw\n77 30 254:16 / /srv/b rw - ext4 /dev/vdb rw\n";
        let error = nfs_remount_point(reused, &share("/data")).unwrap_err();
        assert!(
            format!("{error:#}").contains("is now ext4 at /srv/b"),
            "{error:#}"
        );
    }

    /// A mount point with a space is escaped in mountinfo and comes back unescaped.
    #[test]
    fn an_escaped_nfs_mount_point_is_unescaped() {
        let mountinfo = "77 30 0:55 / /srv/my\\040share rw - nfs 10.0.2.2:/export rw\n";
        assert_eq!(
            nfs_remount_point(mountinfo, &share("/data")).unwrap(),
            "/srv/my share"
        );
    }

    /// What the boot records is the ID of the mount the share's path reached right after the
    /// mount, through any symlink on the way, which is what the restore looks up.
    #[test]
    fn the_boot_records_the_mount_a_share_reaches() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("data");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let recorded = record_nfs_mounts(&[share(link.to_str().unwrap()).share]).unwrap();
        assert_eq!(
            recorded[0].mount_id,
            path_mount_id(target.to_str().unwrap()).unwrap()
        );
    }

    #[test]
    fn pmem_mount_args_are_read_only_ext4_with_dax() {
        let args = pmem_mount_args(&PmemMount {
            device: "/dev/pmem1".to_string(),
            mount_path: "/mnt/cache".to_string(),
        });
        assert_eq!(
            args,
            [
                "-t",
                "ext4",
                "-o",
                "ro,noload,dax=always",
                "/dev/pmem1",
                "/mnt/cache"
            ]
        );
    }

    /// /proc/mounts records a mount target with symlinks resolved, so a mount path through
    /// a symlinked directory (Ubuntu's /var/run is /run) has to match its resolved form.
    #[test]
    fn pmem_dax_check_follows_a_symlinked_mount_path() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mounts = format!(
            "/dev/pmem0 {} ext4 ro,relatime,dax=always 0 0\n",
            real.canonicalize().unwrap().display()
        );
        check_dax_mount(&mounts, link.to_str().unwrap()).unwrap();
    }

    /// Lines from a guest's /proc/mounts: the DAX pmem mount, the same image
    /// mounted without DAX, and a mount point with a space in it.
    #[test]
    fn pmem_dax_check_reads_the_mount_options() {
        let mounts = "\
/dev/vda / ext4 rw,relatime 0 0
/dev/pmem0 /mnt/cache ext4 ro,relatime,norecovery,dax=always 0 0
/dev/pmem1 /mnt/plain ext4 ro,relatime,norecovery 0 0
/dev/pmem2 /mnt/never ext4 ro,relatime,dax=never 0 0
/dev/pmem3 /mnt/with\\040space ext4 ro,relatime,dax=always 0 0
";
        check_dax_mount(mounts, "/mnt/cache").unwrap();
        check_dax_mount(mounts, "/mnt/cache/").unwrap();
        check_dax_mount(mounts, "/mnt/with space").unwrap();
        for path in ["/mnt/plain", "/mnt/never"] {
            let error = format!("{:#}", check_dax_mount(mounts, path).unwrap_err());
            assert!(error.contains("does not have DAX on"), "{path}: {error}");
        }
        let error = format!("{:#}", check_dax_mount(mounts, "/mnt/absent").unwrap_err());
        assert!(error.contains("not in /proc/mounts"), "{error}");

        // A later mount over the same path is the one in effect.
        let covered = format!("{mounts}tmpfs /mnt/cache tmpfs rw 0 0\n");
        assert!(check_dax_mount(&covered, "/mnt/cache").is_err());
    }

    fn recorded(what: &str, path: &str, mount_id: u64) -> RecordedMount {
        RecordedMount {
            what: what.to_string(),
            path: path.to_string(),
            mount_id,
            // Any descriptor: these records are checked against made-up mount IDs.
            _pin: std::fs::File::open("/").unwrap(),
        }
    }

    /// The mounts the tests below name, as /proc/self/mountinfo lists them.
    const MOUNTINFO: &str = "\
1 0 254:0 / / rw,relatime shared:1 - ext4 /dev/vda rw
30 1 254:16 / /run/data ro,relatime shared:5 - ext4 /dev/vdb ro
31 30 259:0 / /run/data ro,relatime shared:6 - ext4 /dev/pmem0 ro,dax=always
32 1 259:1 / /mnt/tools ro,relatime shared:7 - ext4 /dev/pmem1 ro,dax=always
40 1 0:45 / /run/cache rw,relatime - nfs4 10.0.2.2:/srv/my\\040share rw
50 1 0:52 / /data rw,nosuid,nodev,relatime - fuse fuse-pipe rw,user_id=0,group_id=0
";

    /// Run the check with each recorded path reaching the mount `now` gives it, or its
    /// recorded mount when `now` does not name the path: `Some(id)` reaches mount `id`,
    /// `None` cannot be read.
    fn check_with(mounts: &[RecordedMount], now: &[(&str, Option<u64>)]) -> Result<()> {
        mounts_visible(
            mounts,
            |path| match now.iter().find(|(changed, _)| *changed == path) {
                Some((_, Some(id))) => Ok(*id),
                Some((_, None)) => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
                None => Ok(mounts
                    .iter()
                    .find(|mount| mount.path == path)
                    .expect("the check reads only recorded paths")
                    .mount_id),
            },
            || Ok(MOUNTINFO.to_string()),
        )
    }

    fn assert_names(error: &str, wanted: &[&str]) {
        for wanted in wanted {
            assert!(
                error.contains(wanted),
                "{wanted:?} is missing from: {error}"
            );
        }
    }

    /// A recorded path that reaches another mount after fc-agent's last mount is covered
    /// by a later one. The error names what was covered, its path, and the filesystem
    /// type, source and mount point that cover it. A path that cannot be read is reported
    /// as that, and a recorded mount that /proc/self/mountinfo no longer lists as gone,
    /// not as covered.
    #[test]
    fn a_mount_covered_by_a_later_mount_fails_the_boot() {
        let mounted = [
            recorded("pmem /dev/pmem0", "/var/run/cache", 31),
            recorded("pmem /dev/pmem1", "/mnt/tools", 32),
        ];
        check_with(&mounted, &[]).expect("no later mount covers either device");

        // An NFS share mounted at /run/cache reaches /var/run/cache through Ubuntu's
        // /var/run -> /run symlink and covers the pmem device there.
        let error = format!(
            "{:#}",
            check_with(&mounted, &[("/var/run/cache", Some(40))]).unwrap_err()
        );
        assert_names(
            &error,
            &[
                "pmem /dev/pmem0 at /var/run/cache: a later mount now covers it",
                "nfs4 10.0.2.2:/srv/my share at /run/cache",
            ],
        );

        let error = format!(
            "{:#}",
            check_with(&mounted, &[("/mnt/tools", Some(99))]).unwrap_err()
        );
        assert_names(
            &error,
            &[
                "pmem /dev/pmem1 at /mnt/tools: a later mount now covers it",
                "mount 99, which /proc/self/mountinfo does not list",
            ],
        );

        let error = format!(
            "{:#}",
            check_with(&mounted, &[("/mnt/tools", None)]).unwrap_err()
        );
        assert_names(&error, &["pmem /dev/pmem1 at /mnt/tools cannot be read"]);
        assert!(!error.contains("now covers it"), "{error}");

        // Mount 35 is unmounted and the path falls through to the root filesystem.
        let gone = [recorded("extra disk /dev/vdc", "/srv/scratch", 35)];
        let error = format!(
            "{:#}",
            check_with(&gone, &[("/srv/scratch", Some(1))]).unwrap_err()
        );
        assert_names(
            &error,
            &[
                "extra disk /dev/vdc at /srv/scratch is no longer mounted",
                "no longer lists mount 35",
                "the path now reaches ext4 /dev/vda at /",
            ],
        );
        assert!(!error.contains("covers it"), "{error}");

        mounts_visible(
            &[],
            |path| panic!("read {path} with nothing mounted"),
            || panic!("read /proc/self/mountinfo with nothing mounted"),
        )
        .expect("with nothing mounted there is nothing to check");
    }

    /// fc-agent mounts extra disks before pmem devices, so a pmem device at /var/run/data
    /// covers a disk at /run/data through the symlink, while /var/run/data itself still
    /// reaches the pmem device. Only the disk's own path shows it.
    #[test]
    fn an_earlier_disk_covered_by_a_later_pmem_device_fails_the_boot() {
        let mounted = [
            recorded("extra disk /dev/vdb", "/run/data", 30),
            recorded("pmem /dev/pmem0", "/var/run/data", 31),
        ];
        let error = format!(
            "{:#}",
            check_with(&mounted, &[("/run/data", Some(31))]).unwrap_err()
        );
        assert_names(
            &error,
            &[
                "extra disk /dev/vdb at /run/data: a later mount now covers it",
                "ext4 /dev/pmem0 at /run/data",
            ],
        );
    }

    /// A mount inside an earlier one covers nothing: with a disk at /data and a pmem
    /// device at /data/cache, /data still reaches the disk, and the boot goes on.
    #[test]
    fn a_mount_inside_an_earlier_one_still_boots() {
        let mounted = [
            recorded("extra disk /dev/vdb", "/data", 30),
            recorded("pmem /dev/pmem0", "/data/cache", 31),
        ];
        check_with(&mounted, &[]).expect("a pmem device inside a disk covers nothing");
    }

    /// Two mounts fc-agent made never reach one mount. Two FUSE volumes at /data start in
    /// one level and are recorded once both have started, so both can record the second
    /// one's mount while the first is covered or detached, and every path still reaches
    /// what it recorded.
    #[test]
    fn two_records_on_one_mount_fail_the_boot() {
        let mounted = [
            recorded("FUSE volume", "/data", 50),
            recorded("FUSE volume", "/data", 50),
        ];
        let error = format!("{:#}", check_with(&mounted, &[]).unwrap_err());
        assert_names(
            &error,
            &["FUSE volume at /data and FUSE volume at /data both reached fuse fuse-pipe at /data"],
        );
    }

    /// The check reads a recorded path through its symlinks, as the container's bind
    /// mount does, so a path whose symlink now leads to another mount is covered, and
    /// the error names that mount from the real /proc/self/mountinfo.
    #[test]
    fn the_check_reads_a_recorded_path_through_its_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let link = link.to_str().unwrap();
        assert_ne!(
            path_mount_id("/proc").unwrap(),
            path_mount_id(real.to_str().unwrap()).unwrap(),
            "the test needs /proc on another mount than the temporary directory"
        );

        let mut record = MountRecord::default();
        record.record("pmem /dev/pmem0", link).unwrap();
        record
            .check_none_covered()
            .expect("the path still reaches the same mount");

        let mut record = MountRecord::default();
        record.record("pmem /dev/pmem0", link).unwrap();
        std::fs::remove_file(link).unwrap();
        std::os::unix::fs::symlink("/proc", link).unwrap();
        let error = format!("{:#}", record.check_none_covered().unwrap_err());
        assert_names(
            &error,
            &[
                "a later mount now covers it",
                "the path reaches proc proc at /proc",
            ],
        );
    }

    fn volumes(guest_paths: &[&str]) -> Vec<VolumeMount> {
        guest_paths
            .iter()
            .enumerate()
            .map(|(index, guest_path)| VolumeMount {
                guest_path: guest_path.to_string(),
                vsock_port: 5000 + index as u32,
                read_only: false,
            })
            .collect()
    }

    /// The outer volume is mounted, and ready, before a volume inside it,
    /// whatever order the plan lists them in.
    ///
    /// RED BEFORE THE FIX: every volume was started at once in plan order.
    /// Which of two nested mounts landed first was a race between their
    /// threads, and when the outer one landed second it covered the inner one.
    #[test]
    fn a_volume_inside_another_is_mounted_after_it() {
        let cases: Vec<(Vec<&str>, Vec<Vec<usize>>)> = vec![
            (vec!["/a", "/b"], vec![vec![0, 1]]),
            (vec!["/a", "/a/b"], vec![vec![0], vec![1]]),
            (vec!["/a/b", "/a"], vec![vec![1], vec![0]]),
            (
                vec!["/a/b/c", "/x", "/a/b", "/a"],
                vec![vec![1, 3], vec![2], vec![0]],
            ),
            // Compared by path component: /ab is not inside /a, and a trailing
            // slash changes nothing.
            (vec!["/a", "/ab"], vec![vec![0, 1]]),
            (vec!["/a/b/", "/a/"], vec![vec![1], vec![0]]),
        ];
        for (guest_paths, want) in cases {
            assert_eq!(
                mount_levels(&volumes(&guest_paths)),
                want,
                "the groups {guest_paths:?} are mounted in"
            );
        }
    }

    fn volume_at(guest_path: &str) -> VolumeMount {
        volumes(&[guest_path]).remove(0)
    }

    /// The workspace's shared hang guard for a test's waits, kept under the test runner's
    /// own kill (tests/common/hang_guard.rs, included by source).
    #[allow(dead_code)]
    mod hang_guard {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../tests/common/hang_guard.rs"
        ));
    }

    /// `wait_for_fuse_mount` on a thread of its own, and how often it looked at the mount.
    fn wait_within_the_hang_guard(
        ended: MountEnded,
        patience: std::time::Duration,
        usable_at_look: usize,
    ) -> (Result<()>, usize) {
        let looks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = looks.clone();
        let (done_tx, done) = std::sync::mpsc::channel();
        let guard = hang_guard::HangGuard::start();
        std::thread::spawn(move || {
            let result = wait_for_fuse_mount(&volume_at("/mnt/volume"), &ended, patience, || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == usable_at_look
            });
            let _ = done_tx.send(result);
        });
        let result = guard.recv(&done, "wait_for_fuse_mount to return or give up");
        (result, looks.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// A mount whose thread has ended is not waited for. In L3 a volume's first vsock
    /// connect timed out after 2 s, the mount thread printed that and exited, and the
    /// waiter polled for 30 s and reported "not accessible after 30s" (#2281). The wait
    /// must end on the thread's message and carry its cause.
    ///
    /// RED BEFORE THE WAIT FOLLOWED THE THREAD: it waited out the patience (2 s here) and
    /// its error said only that the mount was not usable.
    #[test]
    fn a_mount_whose_thread_ended_fails_at_once_with_what_the_thread_said() {
        let (ended_tx, ended) = std::sync::mpsc::channel();
        ended_tx
            .send("connecting: Operation timed out (os error 110)".to_string())
            .unwrap();
        let (result, looks) =
            wait_within_the_hang_guard(ended, std::time::Duration::from_secs(2), usize::MAX);
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("/mnt/volume") && error.contains("Operation timed out (os error 110)"),
            "the wait's error does not carry the mount thread's cause: {error}"
        );
        assert!(!error.contains("not usable after"), "{error}");
        assert_eq!(
            looks, 1,
            "the mount was looked at again after its thread ended"
        );
    }

    /// A mount is ready when it is usable, and its thread says nothing while it is up.
    #[test]
    fn a_mount_is_ready_when_it_is_usable() {
        let (_ended_tx, ended) = std::sync::mpsc::channel::<String>();
        let (result, looks) =
            wait_within_the_hang_guard(ended, std::time::Duration::from_secs(30), 3);
        result.unwrap();
        assert_eq!(looks, 3);
    }

    /// A mount that is neither usable nor ended within the patience fails, and the error
    /// says its thread is still running. The patience is a parameter, so this passes none.
    #[test]
    fn a_mount_still_starting_at_the_end_of_the_patience_says_so() {
        let (_ended_tx, ended) = std::sync::mpsc::channel::<String>();
        let (result, _) = wait_within_the_hang_guard(ended, std::time::Duration::ZERO, usize::MAX);
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("not usable after") && error.contains("still running"),
            "{error}"
        );
    }

    /// What `mount_in_levels` did with `guest_paths`: every start and every
    /// wait, in order, and what it returned.
    fn events_of(
        guest_paths: &[&str],
        failing_start: Option<&str>,
    ) -> (Vec<String>, Result<Vec<String>>) {
        let events = std::cell::RefCell::new(Vec::new());
        let result = mount_in_levels(
            &volumes(guest_paths),
            |volume| {
                events
                    .borrow_mut()
                    .push(format!("start {}", volume.guest_path));
                anyhow::ensure!(
                    failing_start != Some(volume.guest_path.as_str()),
                    "cannot start {}",
                    volume.guest_path
                );
                Ok(())
            },
            |volume| {
                events
                    .borrow_mut()
                    .push(format!("ready {}", volume.guest_path));
                Ok(())
            },
        );
        (events.into_inner(), result)
    }

    /// The outer volume is started and ready before the volume inside it is
    /// started, whatever order the plan lists them in. Volumes that do not
    /// contain each other are started together and then waited for. A start
    /// that fails stops everything after it.
    ///
    /// RED BEFORE THE SPLIT: that a group is ready before the next one starts
    /// was pinned only by a VM test whose red depended on which mount thread
    /// won. With every volume started before any wait, the first case reads
    /// start /a, start /a/b, ready /a, ready /a/b.
    #[test]
    fn a_group_of_volumes_is_ready_before_the_next_group_starts() {
        let (events, result) = events_of(&["/a/b", "/a"], None);
        assert_eq!(events, ["start /a", "ready /a", "start /a/b", "ready /a/b"]);
        assert_eq!(result.unwrap(), ["/a", "/a/b"]);

        let (events, result) = events_of(&["/a", "/b"], None);
        assert_eq!(events, ["start /a", "start /b", "ready /a", "ready /b"]);
        assert_eq!(result.unwrap(), ["/a", "/b"]);

        let (events, result) = events_of(&["/a/b", "/a", "/c"], Some("/c"));
        assert_eq!(events, ["start /a", "start /c"]);
        assert_eq!(result.unwrap_err().to_string(), "cannot start /c");
    }
}
