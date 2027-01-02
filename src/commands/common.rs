//! Common utilities for VM lifecycle management
//!
//! This module contains shared functions used by both baseline VM creation (podman.rs)
//! and clone VM creation (snapshot.rs) to ensure consistent behavior.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use anyhow::{bail, Context, Result};
use nix::unistd::{lseek, Whence};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use std::path::PathBuf;

use crate::uffd::GRANULE;
use crate::{
    firecracker::VmManager,
    hypervisor::{firecracker::FirecrackerBackend, Hypervisor},
    network::{BridgedNetwork, NetworkConfig, NetworkManager, PastaNetwork},
    paths,
    state::{StateManager, VmState, VmStatus},
};

/// Runtime configuration from kernel profile, passed explicitly instead of env vars.
///
/// This replaces the pattern of writing config to process-global env vars (which races
/// when multiple VMs with different profiles run concurrently in an async server).
#[derive(Default, Clone, Debug)]
pub struct RuntimeConfig {
    /// Custom Firecracker binary path (from kernel profile)
    pub firecracker_bin: Option<PathBuf>,
    /// Extra Firecracker CLI arguments (e.g., "--enable-nv2")
    pub firecracker_args: Option<String>,
    /// Extra kernel boot arguments (e.g., "arm64.nv2")
    pub boot_args: Option<String>,
    /// FUSE reader thread count override
    pub fuse_readers: Option<u32>,
    /// The profile's NVIDIA driver image (src/setup/nvidia.rs), attached read-only to
    /// every cold boot on the profile so its snapshots carry the mounted driver and a
    /// restore can attach a GPU. None for a profile without one.
    pub gpu_driver_image: Option<GpuDriverImage>,
}

/// A profile's NVIDIA driver image and the build identity (`utils::image_disk_digest`)
/// it had when resolved. The identity keys the snapshot cache: a rebuild at the same
/// path is a different filesystem, which a snapshot holding the guest's mount of the
/// old one must not be restored against, while a copy of the same bytes (a store
/// restored from an archive) keeps its snapshots.
#[derive(Clone, Debug)]
pub struct GpuDriverImage {
    pub path: PathBuf,
    pub identity: String,
}

impl GpuDriverImage {
    pub fn at(path: PathBuf) -> anyhow::Result<Self> {
        let identity = crate::utils::image_disk_digest(&path)
            .with_context(|| format!("hash NVIDIA driver image {}", path.display()))?;
        Ok(Self { path, identity })
    }
}

impl RuntimeConfig {
    /// The extra arguments a Firecracker spawned from this config receives: the
    /// configured ones and `FCVM_FIRECRACKER_ARGS`.
    pub fn effective_firecracker_args(&self) -> Option<String> {
        let own = std::env::var("FCVM_FIRECRACKER_ARGS").ok();
        joined_firecracker_args(self.firecracker_args.as_deref(), own.as_deref())
    }
}

/// `configured`, then the options of `own` that it does not set. Firecracker refuses an option
/// given twice, so one that both set keeps the configured value.
fn joined_firecracker_args(configured: Option<&str>, own: Option<&str>) -> Option<String> {
    let mut all: Vec<&str> = configured.unwrap_or("").split_whitespace().collect();
    let set = all.clone();
    let mut repeated = false;
    for arg in own.unwrap_or("").split_whitespace() {
        if arg.starts_with("--") {
            repeated = set.contains(&arg);
        }
        // A repeated option's value goes with it.
        if !repeated {
            all.push(arg);
        }
    }
    (!all.is_empty()).then(|| all.join(" "))
}

/// Vsock base port for volume servers (used by both podman and snapshot commands)
pub const VSOCK_VOLUME_PORT_BASE: u32 = 5000;

/// Vsock port for status channel (fc-agent notifies when container starts)
pub const VSOCK_STATUS_PORT: u32 = 4999;

/// Vsock port for container output streaming (bidirectional, line-based)
pub const VSOCK_OUTPUT_PORT: u32 = 4997;

/// Vsock port for TTY container I/O (binary exec_proto)
pub const VSOCK_TTY_PORT: u32 = 4996;

/// Vsock port the host serves the boot plan on, for VMMs without a metadata service
/// (Cloud Hypervisor — #632 P0.5). fc-agent fetches its plan here when the kernel
/// boot args contain `fcvm_bootplan=vsock`; Firecracker uses MMDS instead. Must match
/// `fc-agent::bootplan::BOOTPLAN_VSOCK_PORT`.
pub const VSOCK_BOOTPLAN_PORT: u32 = 4995;

/// Vsock port for the restored guest's exact restore-generation completion ACK.
/// The host binds this before VMM resume and does not publish lifecycle readiness
/// until fc-agent confirms the same UUID after all restore phases have succeeded.
/// Must match `fc-agent::vsock::RESTORE_COMPLETE_PORT`.
pub const VSOCK_RESTORE_COMPLETE_PORT: u32 = 4994;

/// Vsock port the guest agent listens on for the host's nudge after a Cloud Hypervisor
/// restore. Its vsock device raises no transport reset, so a connection to this port is
/// the event that tells the agent to read its restore document (#2191). Must match
/// `fc-agent::vsock::RESTORE_NUDGE_PORT`.
pub const VSOCK_RESTORE_NUDGE_PORT: u32 = 4993;

/// Connect to the restored guest's nudge port through the VMM's vsock socket and close
/// again. The guest listener is a kernel socket that the snapshot carries, so the connect
/// is answered as soon as the guest runs. An error is not fatal: the agent polls as a
/// backstop, and a restore the nudge did not reach is acknowledged late, not wrongly.
pub(crate) fn nudge_restored_guest(vsock_socket: &Path) -> Result<()> {
    use std::io::{Read, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(vsock_socket)
        .with_context(|| format!("connecting to {}", vsock_socket.display()))?;
    let timeout = Some(std::time::Duration::from_secs(1));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    stream.write_all(format!("CONNECT {VSOCK_RESTORE_NUDGE_PORT}\n").as_bytes())?;
    let mut answer = [0u8; 32];
    let n = stream.read(&mut answer)?;
    let answer = String::from_utf8_lossy(&answer[..n]);
    anyhow::ensure!(
        answer.starts_with("OK "),
        "the guest refused the restore nudge: {}",
        answer.trim()
    );
    Ok(())
}

/// Minimum required Firecracker version. 1.14.0 is the first whose balloon has
/// free page reporting: its `PUT /balloon` takes the switch, and its
/// `GET /vm/config` reply says whether a device has it, which every snapshot and
/// restore of a VM with a balloon reads. Snapshot cloning's network overrides
/// need 1.13.1, which this covers.
const MIN_FIRECRACKER_VERSION: (u32, u32, u32) = (1, 14, 0);

/// Timeout for namespace holder creation retries
pub const HOLDER_RETRY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Retry interval between holder creation attempts (only used when holder dies)
pub const HOLDER_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// First host id of the subordinate range the extended mapping gives namespace ids
/// 1-65535; /etc/subuid and /etc/subgid must grant it to the caller.
const SUBORDINATE_HOST_FIRST: u32 = 100000;
/// Number of namespace ids, from 1, the extended mapping gives the subordinate range.
const SUBORDINATE_COUNT: u32 = 65535;
/// Namespace id of the first user a root run maps beside itself (the sudo invoker, else the
/// store's owner), the next one above it: past both layouts (0 alone, or 0 and 1-65535), so
/// they collide with neither.
const INVOKER_NAMESPACE_ID: u32 = 65536;

/// One line of a uid_map or gid_map: namespace id, host id, count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IdMapLine {
    inside: u32,
    outside: u32,
    count: u32,
}

/// The lines of one id map of a holder namespace: `own` (the caller's uid or gid) at 0,
/// the subordinate range at 1-65535 when `extended`, and each of `others` at 65536 and up,
/// unless a line already maps it.
///
/// `others` are the uids or gids a root run maps beside itself ([`namespace_users`]). The pmem store hands its
/// entries to that user with mode 0400, and Firecracker runs inside this namespace,
/// where the capability that overrides file permissions applies only to a file whose
/// owner and group are both mapped. Without the line Firecracker gets EACCES opening an
/// entry, and so does a root run opening one a rootless run of the same user published.
fn holder_id_map(own: u32, extended: bool, others: &[u32]) -> Vec<IdMapLine> {
    let mut lines = vec![IdMapLine {
        inside: 0,
        outside: own,
        count: 1,
    }];
    if extended {
        lines.push(IdMapLine {
            inside: 1,
            outside: SUBORDINATE_HOST_FIRST,
            count: SUBORDINATE_COUNT,
        });
    }
    for (inside, &other) in (INVOKER_NAMESPACE_ID..).zip(others) {
        let mapped = lines
            .iter()
            .any(|line| (line.outside..line.outside + line.count).contains(&other));
        if !mapped {
            lines.push(IdMapLine {
                inside,
                outside: other,
                count: 1,
            });
        }
    }
    lines
}

/// Whether the holder namespace of a run whose real uid or gid is `own`, with the uids or
/// gids `others` it maps beside itself ([`namespace_users`]), maps the host id `id`, read
/// from the single layout of
/// `holder_id_map`. The extended layout maps every id the single one does, so this holds for
/// every holder. The pmem store asks it which entries Firecracker can open there
/// (`storage::pmem_store::entry_owner_is_mapped`).
pub(crate) fn holder_maps_id(own: u32, others: &[u32], id: u32) -> bool {
    holder_id_map(own, false, others).iter().any(|line| {
        id.checked_sub(line.outside)
            .is_some_and(|offset| offset < line.count)
    })
}

/// `lines` as newuidmap and newgidmap take them after the pid.
fn id_map_args(lines: &[IdMapLine]) -> Vec<String> {
    lines
        .iter()
        .flat_map(|line| [line.inside, line.outside, line.count])
        .map(|id| id.to_string())
        .collect()
}

/// `lines` as /proc/<pid>/uid_map and gid_map take them, in one write.
fn id_map_text(lines: &[IdMapLine]) -> String {
    lines
        .iter()
        .map(|line| format!("{} {} {}\n", line.inside, line.outside, line.count))
        .collect()
}

/// Whether `text`, the contents of /etc/subuid or /etc/subgid, grants root the whole host
/// range the extended layout maps, [SUBORDINATE_HOST_FIRST, SUBORDINATE_HOST_FIRST +
/// SUBORDINATE_COUNT), in one `owner:start:count` entry whose owner is `root` or `0`.
///
/// Stricter than newuidmap and newgidmap (shadow 4.9), which also accept the owner as
/// another user name with uid 0, a range that several entries cover together, numbers in
/// octal or hex, and a `subid` source in nsswitch.conf in place of the files. Where the
/// two disagree, a root run gets the single layout. Numbers here are decimal with no
/// leading zero, so an entry shadow reads as octal is never read here as decimal.
fn subordinate_range_granted_to_root(text: &str) -> bool {
    let first = u64::from(SUBORDINATE_HOST_FIRST);
    let end = first + u64::from(SUBORDINATE_COUNT);
    let decimal = |field: &str| {
        let digits = !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit());
        let leading_zero = field.len() > 1 && field.starts_with('0');
        if digits && !leading_zero {
            field.parse::<u64>().ok()
        } else {
            None
        }
    };
    // Lines end at '\n' alone, as shadow reads them: a trailing '\r' spoils the count.
    text.split('\n').any(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        let [owner, start, count] = fields[..] else {
            return false;
        };
        let (Some(start), Some(count)) = (decimal(start), decimal(count)) else {
            return false;
        };
        matches!(owner, "root" | "0") && start <= first && start.saturating_add(count) >= end
    })
}

/// What decides the id maps of a holder this process would start, as text: its own uid and
/// gid, the users a root run maps beside itself (`namespace_users`: the sudo invoker, and
/// the data directory's owner), and the subordinate id files, which
/// decide between the extended and the single layout (`setup_namespace_mappings`: a root
/// run reads them itself, any other run through newuidmap and newgidmap). Two processes
/// with the same text start holders whose user namespaces map the same ids. The files are
/// read at each call: a pool lives for days, and a clone that starts after an edit to
/// either file would build a namespace the pool's are not.
pub(crate) fn holder_id_inputs() -> String {
    let uid = nix::unistd::getuid().as_raw();
    holder_id_inputs_of(
        uid,
        nix::unistd::getgid().as_raw(),
        &mapped_users(uid),
        std::fs::read("/etc/subuid").as_deref().ok(),
        std::fs::read("/etc/subgid").as_deref().ok(),
    )
}

/// The users a process of `uid` maps beside itself in a holder's namespace
/// ([`namespace_users`] of this process's sudo invoker and its data directory's owner).
/// The holder's namespace, the pool key that names it and the pmem store's owner rule
/// (`storage::pmem_store::RunIds`) all read it here.
pub(crate) fn mapped_users(uid: u32) -> Vec<(u32, u32)> {
    // Only root maps anyone beside itself; any other run reads nothing more.
    if uid != 0 {
        return Vec::new();
    }
    namespace_users(
        uid,
        crate::setup::sudo_invoker().map(|user| (user.uid.as_raw(), user.gid.as_raw())),
        crate::runtime_dir::store_owner(&crate::paths::data_dir()).ok(),
    )
}

/// [`holder_id_inputs`] of the ids, the user mapped beside them, and the two files'
/// contents (`None`: unreadable).
fn holder_id_inputs_of(
    uid: u32,
    gid: u32,
    users: &[(u32, u32)],
    subuid: Option<&[u8]>,
    subgid: Option<&[u8]>,
) -> String {
    use sha2::Digest;
    let invoker = if users.is_empty() {
        "none".to_string()
    } else {
        users
            .iter()
            .map(|(uid, gid)| format!("{uid}:{gid}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let digest = |file: Option<&[u8]>| match file {
        Some(text) => hex::encode(&sha2::Sha256::digest(text)[..8]),
        None => "unreadable".to_string(),
    };
    format!(
        "uid={uid} gid={gid} invoker={invoker} subuid={} subgid={}",
        digest(subuid),
        digest(subgid)
    )
}

/// The layout `write_id_map_with_invoker` wrote, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InvokerIdMap {
    /// The extended layout, which the subordinate id file grants root.
    Extended,
    /// The single layout: the subordinate id file does not grant root the range, or it
    /// could not be read.
    NotGranted,
    /// The single layout: the file grants root the range, and the kernel refused the
    /// extended layout with EPERM.
    Refused,
}

impl InvokerIdMap {
    /// The log line's description of this outcome for the map that `file` authorizes.
    fn describe(self, file: &str) -> String {
        let first = SUBORDINATE_HOST_FIRST;
        let last = SUBORDINATE_HOST_FIRST + SUBORDINATE_COUNT - 1;
        match self {
            Self::Extended => format!("extended layout ({file} grants root {first}-{last})"),
            Self::NotGranted => format!(
                "single layout, extended layout not written ({file} does not grant root \
                 {first}-{last})"
            ),
            Self::Refused => {
                "single layout, extended layout refused by the kernel (EPERM)".to_string()
            }
        }
    }
}

/// Write one id map of a root run's holder namespace with the sudo invoker in it, through
/// `write`. `subordinate_file` is the text of /etc/subuid for uid_map or /etc/subgid for
/// gid_map, or `None` when it could not be read. Unless that file grants root the extended
/// layout's host range (`subordinate_range_granted_to_root`), the single layout is the
/// first and only write. When it does, the extended layout is written, and if the kernel
/// refuses it with EPERM because the parent namespace does not map the range (as inside a
/// rootless container), the single layout follows: a refused write leaves the map unset,
/// so the second write is allowed.
fn write_id_map_with_invoker(
    own: u32,
    others: &[u32],
    subordinate_file: Option<&str>,
    mut write: impl FnMut(&str) -> std::io::Result<()>,
) -> std::io::Result<InvokerIdMap> {
    let single = id_map_text(&holder_id_map(own, false, others));
    if !subordinate_file.is_some_and(subordinate_range_granted_to_root) {
        write(&single)?;
        return Ok(InvokerIdMap::NotGranted);
    }
    match write(&id_map_text(&holder_id_map(own, true, others))) {
        Ok(()) => Ok(InvokerIdMap::Extended),
        Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
            write(&single)?;
            Ok(InvokerIdMap::Refused)
        }
        Err(error) => Err(error),
    }
}

/// The users a root run maps beside itself, from 65536: the sudo invoker, and the data
/// directory's owner when that is not root and not the invoker. A non-root caller maps
/// nobody beside itself.
///
/// The owner's VM runtime directories are under its tmpfs base, `/run/fcvm-<uid>`, mode 0700
/// (`crate::runtime_dir`), and the VMM binds its sockets there from inside this namespace,
/// where root's capability to override file permissions applies only to a file whose owner
/// and group are mapped. Root launching a VM of another user's store without sudo (a service,
/// `su -`) mapped only itself and its subordinate range, and the VMM's bind failed with
/// EACCES. So did one started with sudo by a user other than the owner, which mapped only
/// the invoker.
fn namespace_users(
    uid: u32,
    sudo_invoker: Option<(u32, u32)>,
    store_owner: Option<(u32, u32)>,
) -> Vec<(u32, u32)> {
    if uid != 0 {
        return Vec::new();
    }
    let mut users: Vec<(u32, u32)> = sudo_invoker.into_iter().collect();
    if let Some(owner) = store_owner.filter(|(owner, _)| *owner != 0) {
        if !users.contains(&owner) {
            users.push(owner);
        }
    }
    users
}

/// Set up UID/GID mappings for a process in a new user namespace.
///
/// Tries extended mappings (UIDs 0-65535) via newuidmap/newgidmap first, which
/// enables OCI runtimes (crun) to mount devpts inside containers (needed by fc-mock).
/// Falls back to single-UID mapping (like --map-root-user) when the helpers aren't
/// available or lack permissions (e.g., inside containers).
///
/// A root run started with sudo writes both maps itself, with the invoking user's uid and
/// gid at 65536 (`holder_id_map`, `write_id_map_with_invoker`): newuidmap has no exception
/// for root, so it would refuse the invoker's line. Writing the maps directly skips the
/// check newuidmap and newgidmap make against /etc/subuid and /etc/subgid, so the run makes
/// it: each map gets the extended layout only when its file grants root host ids
/// 100000-165534 (`subordinate_range_granted_to_root`), and the single layout otherwise.
/// Without that check, a file the container creates as one of its ids 1-65535 would be
/// owned on the host by whichever user those files give 100000-165534.
async fn setup_namespace_mappings(pid: u32) -> anyhow::Result<()> {
    let uid = nix::unistd::getuid().as_raw();
    let gid = nix::unistd::getgid().as_raw();
    let pid_s = pid.to_string();

    // Only a root run maps users beside itself: the sudo invoker and the data directory's
    // owner (`namespace_users`). The pool key reads the same list (`holder_id_inputs`).
    let users = mapped_users(uid);
    if uid == 0 && !users.is_empty() {
        let uids: Vec<u32> = users.iter().map(|(uid, _)| *uid).collect();
        let gids: Vec<u32> = users.iter().map(|(_, gid)| *gid).collect();
        let read = |path: &str| match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(error) => {
                debug!(path, %error, "cannot read the subordinate id file; it grants root nothing");
                None
            }
        };
        let uid_map =
            write_id_map_with_invoker(uid, &uids, read("/etc/subuid").as_deref(), |text| {
                std::fs::write(format!("/proc/{pid}/uid_map"), text)
            })
            .context("writing uid_map")?;
        let gid_map =
            write_id_map_with_invoker(gid, &gids, read("/etc/subgid").as_deref(), |text| {
                std::fs::write(format!("/proc/{pid}/gid_map"), text)
            })
            .context("writing gid_map")?;
        info!(
            pid,
            ?users,
            "UID/GID mappings written by root with the sudo invoker and the store's owner from \
             65536: uid_map {}, gid_map {}",
            uid_map.describe("/etc/subuid"),
            gid_map.describe("/etc/subgid"),
        );
        return Ok(());
    }

    // Try extended mappings (0-65535) via newuidmap/newgidmap (setuid helpers).
    // These read /etc/subuid and /etc/subgid to authorize the mapping range.
    let uid_ok = tokio::process::Command::new("newuidmap")
        .arg(&pid_s)
        .args(id_map_args(&holder_id_map(uid, true, &[])))
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);
    let gid_ok = uid_ok
        && tokio::process::Command::new("newgidmap")
            .arg(&pid_s)
            .args(id_map_args(&holder_id_map(gid, true, &[])))
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);

    if uid_ok && gid_ok {
        info!(pid, "extended UID/GID mappings (0-65535)");
        return Ok(());
    }

    // Fallback: write mappings directly (equivalent to --map-root-user).
    // Must deny setgroups before writing gid_map as unprivileged user.
    // Root (uid 0) can write gid_map directly and doesn't need (or can't) deny setgroups.
    if uid != 0 {
        std::fs::write(format!("/proc/{pid}/setgroups"), "deny").context("denying setgroups")?;
    }
    if !uid_ok {
        std::fs::write(
            format!("/proc/{pid}/uid_map"),
            id_map_text(&holder_id_map(uid, false, &[])),
        )
        .context("writing uid_map")?;
    }
    std::fs::write(
        format!("/proc/{pid}/gid_map"),
        id_map_text(&holder_id_map(gid, false, &[])),
    )
    .context("writing gid_map")?;
    info!(pid, "single UID/GID mapping (fallback)");

    Ok(())
}

/// What a namespace holder's start is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HolderStep {
    /// The agent to exec, unshare its user and network namespaces and say so.
    Unsharing,
    /// This process to write the agent's UID and GID maps.
    Mapping,
    /// The agent to see its maps and say it is ready.
    Confirming,
}

/// What is known of a holder whose start missed its deadline: the step it was in, the
/// host's load, and the holder process's own state, read before it is killed. A deadline
/// miss says only that the answer did not arrive; this is what says where it was.
///
/// `stack` is readable by root alone and `wchan` by a process allowed to trace the holder,
/// which after its unshare is in a user namespace of its own; a field that cannot be read
/// says so.
fn holder_wait_diagnosis(holder_pid: u32, step: HolderStep, waited: std::time::Duration) -> String {
    let waiting_for = match step {
        HolderStep::Unsharing => {
            "the agent to exec and unshare (it has not said `unshared`: it is before or \
             inside unshare(CLONE_NEWUSER | CLONE_NEWNET))"
        }
        HolderStep::Mapping => "its UID and GID maps to be written (the agent has unshared)",
        HolderStep::Confirming => {
            "the agent to confirm its maps (it has unshared and the maps are written)"
        }
    };
    let read = |path: String| {
        std::fs::read_to_string(&path)
            .map(|text| text.trim().to_string())
            .unwrap_or_else(|error| format!("unreadable ({})", error.kind()))
    };
    let stat = read(format!("/proc/{holder_pid}/stat"));
    // Fields after the last ')': the state letter, then from field 14 the CPU times in
    // clock ticks.
    // A holder that is gone has no stat: the text then is why it could not be read.
    let (state, cpu_ticks) = match stat.rsplit_once(')') {
        Some((_, rest)) if !stat.starts_with("unreadable") => {
            let fields: Vec<&str> = rest.split_whitespace().collect();
            (
                fields.first().copied().unwrap_or("?").to_string(),
                format!(
                    "utime={} stime={}",
                    fields.get(11).copied().unwrap_or("?"),
                    fields.get(12).copied().unwrap_or("?")
                ),
            )
        }
        _ => (stat.clone(), "?".to_string()),
    };
    let stack = read(format!("/proc/{holder_pid}/stack"));
    let stack = stack.lines().take(8).collect::<Vec<_>>().join(" < ");
    format!(
        "holder PID {holder_pid}, {} ms after its spawn, waiting for {waiting_for}; \
         loadavg [{}]; holder state {state} ({cpu_ticks} ticks), wchan [{}], stack [{stack}]",
        waited.as_millis(),
        read("/proc/loadavg".to_string()),
        read(format!("/proc/{holder_pid}/wchan")),
    )
}

/// How the attempts of one holder start that fail are logged. The error the start returns
/// carries the last attempt's either way, and beside one cut short by the deadline the last
/// that ended by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailedAttempts {
    /// Each one as a warning: a VM's own start, which makes one holder.
    Warn,
    /// Each one at debug: the namespace pool, whose slots go on trying for as long as builds
    /// fail, and which reports that itself, once a minute (#2943).
    Debug,
}

/// Why one attempt at a namespace holder failed.
#[derive(Debug)]
enum AttemptFailure {
    /// The attempt failed before the deadline: its error says what is wrong.
    Ended(anyhow::Error),
    /// The deadline ran out while the holder was still starting. An attempt that began late
    /// has had no time to fail for a reason of its own.
    CutShort(anyhow::Error),
}

impl AttemptFailure {
    fn error(&self) -> &anyhow::Error {
        match self {
            Self::Ended(error) | Self::CutShort(error) => error,
        }
    }
}

impl From<anyhow::Error> for AttemptFailure {
    fn from(error: anyhow::Error) -> Self {
        Self::Ended(error)
    }
}

/// One attempt at a namespace holder: the agent process, its PID, and this process's end of
/// its channel once the agent has said it is ready. `within` is the whole start's budget,
/// which `deadline` ends.
async fn start_namespace_agent(
    executable: &Path,
    deadline: tokio::time::Instant,
    within: std::time::Duration,
    attempt: u32,
    failed_attempts: FailedAttempts,
) -> Result<(tokio::process::Child, u32), AttemptFailure> {
    use crate::network::netns_agent;
    use std::os::fd::AsRawFd;

    let (owner_end, agent_end) = netns_agent::channel().context("creating the agent channel")?;
    let agent_fd = agent_end.as_raw_fd();
    let mut cmd = tokio::process::Command::new(executable);
    cmd.arg(netns_agent::SUBCOMMAND)
        .arg(agent_fd.to_string())
        .arg(std::process::id().to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    // Out of fcvm's process group, so a terminal's Ctrl+C reaches only fcvm.
    crate::utils::own_process_group(&mut cmd);
    // The agent's end of the channel stays open across the exec, in the child alone: the
    // flag is cleared after the fork, so no other child this process starts inherits it.
    // The agent arms its own parent-death signal once it has unshared (`netns_agent::run`).
    // SAFETY: fcntl is async-signal-safe and the closure captures one integer.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(agent_fd, libc::F_SETFD, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning the namespace agent (attempt {attempt})"))?;
    // Only the agent holds its end now, so its exit reads as end-of-file on ours.
    drop(agent_end);
    let holder_pid = child.id().context("getting holder process PID")?;
    // Its stderr from the first instant: a holder that dies later is
    // reported with what it printed (#852). What it prints once it is ready is a warning
    // whoever started it.
    let ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let is_ready = ready.clone();
    crate::companion::register(&mut child, move |line| {
        if failed_attempts == FailedAttempts::Warn
            || is_ready.load(std::sync::atomic::Ordering::Relaxed)
        {
            tracing::warn!(target: "fcvm::holder", "{}", line)
        } else {
            tracing::debug!(target: "fcvm::holder", "{}", line)
        }
    });
    if attempt > 1 {
        info!(holder_pid, attempt, "namespace holder started (retry)");
    } else {
        info!(holder_pid, "namespace holder started");
    }

    // Which step the start has reached, and when each ended: a start that misses its
    // deadline says where it was, and one that makes it logs how long each step took.
    let spawned = std::time::Instant::now();
    let step = std::cell::Cell::new(HolderStep::Unsharing);
    let (unshared_ms, mapped_ms) = (std::cell::Cell::new(0u64), std::cell::Cell::new(0u64));
    let start = async {
        let client =
            netns_agent::Client::new(owner_end).context("registering the agent channel")?;
        client.unshared().await?;
        unshared_ms.set(spawned.elapsed().as_millis() as u64);
        step.set(HolderStep::Mapping);
        // The agent is in its new user namespace and waits: the maps can be written.
        setup_namespace_mappings(holder_pid)
            .await
            .context("setting up namespace mappings")?;
        mapped_ms.set(spawned.elapsed().as_millis() as u64);
        step.set(HolderStep::Confirming);
        client.mapped().await?;
        Ok::<_, anyhow::Error>(client)
    };
    let failure = match tokio::time::timeout_at(deadline, start).await {
        Ok(Ok(client)) => {
            ready.store(true, std::sync::atomic::Ordering::Relaxed);
            netns_agent::register(holder_pid, std::sync::Arc::new(client));
            info!(
                holder_pid,
                holder_ready_ms = spawned.elapsed().as_millis() as u64,
                unshared_ms = unshared_ms.get(),
                mapped_ms = mapped_ms.get(),
                "namespace holder ready"
            );
            return Ok((child, holder_pid));
        }
        Ok(Err(error)) => AttemptFailure::Ended(error),
        // Before the kill below, which would leave nothing of the holder to read.
        Err(_) => AttemptFailure::CutShort(anyhow::anyhow!(
            "namespace not ready within {within:?}: {}",
            holder_wait_diagnosis(holder_pid, step.get(), spawned.elapsed())
        )),
    };
    // The channel is closed by now (`start` owned it), which is the agent's order to exit;
    // the kill covers an agent that is not reading it.
    let _ = child.start_kill();
    let status = child.wait().await;
    let report =
        crate::companion::describe_registered("namespace holder", Some(holder_pid), status).await;
    Err(match failure {
        AttemptFailure::Ended(error) => AttemptFailure::Ended(error.context(report)),
        AttemptFailure::CutShort(error) => AttemptFailure::CutShort(error.context(report)),
    })
}

/// Spawn a namespace holder process and wait for it to be ready.
///
/// The holder is `fcvm __netns-agent` ([`crate::network::netns_agent`]): it unshares its
/// user and network namespaces and says so, this process writes the UID/GID mappings
/// (extended if possible, single otherwise), and the agent confirms it is ready. Nothing is
/// polled. This process's end of the agent's channel is registered under the holder's PID
/// (`netns_agent::client`).
///
/// A holder that fails before it is ready is replaced, every [`HOLDER_RETRY_INTERVAL`],
/// until [`HOLDER_RETRY_TIMEOUT`] has passed since the first attempt ([`retry_holder`]).
pub async fn spawn_namespace_holder() -> anyhow::Result<(tokio::process::Child, u32)> {
    let executable = crate::network::netns_agent::executable()?;
    start_holder_within(&executable, HOLDER_RETRY_TIMEOUT, FailedAttempts::Warn).await
}

/// [`spawn_namespace_holder`] for the namespace pool: attempts that fail are logged at debug.
pub(crate) async fn spawn_pooled_namespace_holder() -> anyhow::Result<(tokio::process::Child, u32)>
{
    let executable = crate::network::netns_agent::executable()?;
    start_holder_within(&executable, HOLDER_RETRY_TIMEOUT, FailedAttempts::Debug).await
}

async fn start_holder_within(
    executable: &Path,
    within: std::time::Duration,
    failed_attempts: FailedAttempts,
) -> anyhow::Result<(tokio::process::Child, u32)> {
    retry_holder(within, failed_attempts, |attempt, deadline| {
        start_namespace_agent(executable, deadline, within, attempt, failed_attempts)
    })
    .await
}

/// Make attempts until one succeeds or `within` has passed since the first. `start` is given
/// the attempt's number, from 1, and the deadline.
async fn retry_holder<T, F, Fut>(
    within: std::time::Duration,
    failed_attempts: FailedAttempts,
    mut start: F,
) -> anyhow::Result<T>
where
    F: FnMut(u32, tokio::time::Instant) -> Fut,
    Fut: std::future::Future<Output = Result<T, AttemptFailure>>,
{
    let deadline = tokio::time::Instant::now() + within;
    let mut attempt = 0u32;
    // Why the last attempt that ended by itself failed.
    let mut ended: Option<anyhow::Error> = None;
    loop {
        attempt += 1;
        let failed = match start(attempt, deadline).await {
            Ok(holder) => return Ok(holder),
            Err(failed) => failed,
        };
        if tokio::time::Instant::now() + HOLDER_RETRY_INTERVAL >= deadline {
            let max_user_ns = std::fs::read_to_string("/proc/sys/user/max_user_namespaces")
                .unwrap_or_else(|_| "unknown".to_string());
            let summary = format!(
                "no namespace holder after {attempt} attempt(s) \
                 (max_user_namespaces={})",
                max_user_ns.trim()
            );
            return Err(match (failed, ended) {
                // The reason is in the earlier attempt; what the last one had reached by the
                // deadline is kept beside it.
                (AttemptFailure::CutShort(cut), Some(reason)) => reason.context(format!(
                    "{summary}; the last attempt was cut short by the {within:?} deadline \
                     ({cut:#}); an earlier attempt's error"
                )),
                (AttemptFailure::Ended(error) | AttemptFailure::CutShort(error), _) => {
                    error.context(summary)
                }
            });
        }
        let failure = format!("{:#}", failed.error());
        match failed_attempts {
            FailedAttempts::Warn => {
                warn!(attempt, error = %failure, "namespace holder failed to start, retrying")
            }
            FailedAttempts::Debug => {
                debug!(attempt, error = %failure, "namespace holder failed to start, retrying")
            }
        }
        if let AttemptFailure::Ended(error) = failed {
            ended = Some(error);
        }
        tokio::time::sleep(HOLDER_RETRY_INTERVAL).await;
    }
}

/// What one merge did: the data found in the diff, in how many runs, the pieces that put it on the base, and the
/// diff's runs of all-zero pages that the base gets as holes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MergeStats {
    pub diff_bytes: u64,
    pub runs: u64,
    /// Pieces of the diff's runs, each read once. A piece reaches the base in one write for each stretch of data and
    /// one punch for each hole (`piece_runs`), so it can take several system calls.
    pub writes: u64,
    /// Holes punched, one fallocate call each.
    pub punches: u64,
    /// Bytes the punches covered: runs of all-zero granules at least `MERGE_MIN_PUNCH` long. They are holes on a
    /// filesystem of 4 KiB blocks, as on the btrfs fcvm keeps snapshots on. A filesystem of larger blocks zeroes in
    /// place the part of a block a punch does not cover whole, so there some of these bytes stay allocated.
    pub zero_bytes: u64,
    /// Bytes of zero runs long enough to punch that were written as zeros, because the filesystem refused the punch.
    pub unpunched_zero_bytes: u64,
    /// Workers the writes were made with.
    pub workers: u64,
}

impl MergeStats {
    /// Add what another worker counted. `workers` describes the whole pass and is set once.
    fn add(&mut self, other: &MergeStats) {
        self.diff_bytes += other.diff_bytes;
        self.runs += other.runs;
        self.writes += other.writes;
        self.punches += other.punches;
        self.zero_bytes += other.zero_bytes;
        self.unpunched_zero_bytes += other.unpunched_zero_bytes;
    }
}

/// The stretch of the file a worker takes at a time, and the most one write holds. A run that crosses a multiple
/// of it is written in pieces, so the writes of a merge do not depend on which worker makes them. It is a multiple
/// of [`GRANULE`], so each granule lies in one window and one worker alone writes or punches it.
const MERGE_WINDOW: u64 = 8 * 1024 * 1024;

/// The most workers one merge runs. One worker waits for one read at a time. Measured on a 128 GiB guest whose
/// diff held 38.1 GiB in 2,328,992 runs, half of them single pages, on btrfs with compress-force=zstd and a cold
/// page cache: one worker took 1,646 s, at about 2,400 reads a second, and 16 workers took 323 s.
const MERGE_WORKERS: u64 = 16;

/// One worker for each this many bytes a merge writes, up to `MERGE_WORKERS`.
const MERGE_BYTES_PER_WORKER: u64 = 256 * 1024 * 1024;

/// One worker for each this many pieces a merge writes (`MergeStats::writes`), up to `MERGE_WORKERS`: a merge of
/// many single pages is slow by its pieces, not by its bytes.
const MERGE_WRITES_PER_WORKER: u64 = 4096;

/// The shortest run of all-zero granules a merge punches as a hole, measured within the run's merge window
/// (`piece_runs`). A shorter run is written with the data beside it. Measured on btrfs with compress-force=zstd,
/// merging 1 GiB of a diff with 4 workers: alternating 4 KiB pages of data and zeros took 4.3 s with every zero page
/// punched, 1.3 s with each zero page written by its own call, and 0.80 s with the zeros written in one call with the
/// data beside them, as this minimum does. Runs of 2 MiB took 0.48 s punched and 0.76 s written in one call per piece.
/// The holes never took more disk than written zeros.
pub(crate) const MERGE_MIN_PUNCH: u64 = 128 * 1024;

/// The numbers a merge is cut by. fcvm merges with `MERGE_TUNING`; tests pass smaller ones.
#[derive(Debug, Clone, Copy)]
struct MergeTuning {
    window: u64,
    workers: u64,
    bytes_per_worker: u64,
    writes_per_worker: u64,
    min_punch: u64,
}

const MERGE_TUNING: MergeTuning = MergeTuning {
    window: MERGE_WINDOW,
    workers: MERGE_WORKERS,
    bytes_per_worker: MERGE_BYTES_PER_WORKER,
    writes_per_worker: MERGE_WRITES_PER_WORKER,
    min_punch: MERGE_MIN_PUNCH,
};

/// How a merge reaches the base: what makes one write, and what flushes the file when the last is made. fcvm
/// merges with `MERGE_IO`; tests pass stand-ins that count or fail.
#[derive(Clone, Copy)]
struct MergeIo<'a> {
    write: MergeWriter<'a>,
    flush: MergeFlusher<'a>,
}

/// What makes one write of a merge: the write, the base, the diff, what the merge's workers share, and a buffer the
/// worker keeps between writes. It returns what it adds to the merge's counts: its punches and the zero runs it
/// punched or wrote.
type MergeWriter<'a> = &'a (dyn Fn(
    &MergeWrite,
    &std::fs::File,
    &std::fs::File,
    &MergeShared,
    &mut Vec<u8>,
) -> Result<MergeStats>
         + Sync);

/// What punches a hole of `len` bytes at `offset` of the base: the file, the offset and the length.
type MergePuncher<'a> = &'a dyn Fn(&std::fs::File, u64, u64) -> nix::Result<()>;

/// What the workers of one merge share.
struct MergeShared {
    /// The shortest zero run the merge punches.
    min_punch: u64,
    /// Raised by a worker that fails. Every worker reads it before each piece and before each run of a piece.
    stop: std::sync::atomic::AtomicBool,
    /// Raised when the filesystem refuses a punch with EOPNOTSUPP. Every later zero run of the merge is then written
    /// without asking.
    cannot_punch: std::sync::atomic::AtomicBool,
}

impl MergeShared {
    fn new(min_punch: u64) -> Self {
        Self {
            min_punch,
            stop: std::sync::atomic::AtomicBool::new(false),
            cannot_punch: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

/// What flushes the merged base.
type MergeFlusher<'a> = &'a (dyn Fn(&std::fs::File) -> std::io::Result<()> + Sync);

const MERGE_IO: MergeIo<'static> = MergeIo {
    write: &MergeWrite::apply,
    flush: &std::fs::File::sync_all,
};

/// Merge a diff snapshot onto a base memory file.
///
/// Diff snapshots are sparse files where:
/// - Holes = unchanged memory (skip)
/// - Data blocks = dirty pages (copy to base at same offset, except long runs of all-zero pages, which become holes)
///
/// A run of the diff's all-zero pages, whole [`GRANULE`]s at multiples of it, at least `MERGE_MIN_PUNCH` long, is
/// punched as a hole in the base instead of written, so it costs the merged file nothing. A page the guest gave back
/// reads as zeros, so memory a guest gave back in runs that long becomes holes. A shorter zero run is written with
/// the data beside it, and a filesystem that cannot punch holes gets the zeros written.
///
/// Uses SEEK_DATA/SEEK_HOLE to find the data without reading the whole file. Each data run is copied to the base
/// at its own offset, by up to `MERGE_WORKERS` workers that each take the next `MERGE_WINDOW` of the file nobody
/// has taken. A first walk writes nothing and counts the runs, which sets the number of workers. The merged file
/// is flushed before this returns.
///
/// # Arguments
/// * `base_path` - Path to the full memory snapshot (will be modified in place)
/// * `diff_path` - Path to the diff snapshot (sparse file)
pub fn merge_diff_snapshot(base_path: &Path, diff_path: &Path) -> Result<MergeStats> {
    merge_with(base_path, diff_path, &MERGE_TUNING, MERGE_IO)
}

/// The bytes of `file` that are data, summed over its SEEK_DATA and SEEK_HOLE
/// runs. A hole reads as zeros and stores nothing.
///
/// This is the file's layout, not its disk use. st_blocks is no disk measure
/// either: on btrfs it counts uncompressed bytes (16 MiB of zstd-compressible
/// data showed 16 MiB of st_blocks and 512 KiB on disk in compsize), so a claim
/// about disk space has to come from compsize.
pub fn data_run_bytes(file: &std::fs::File) -> Result<u64> {
    let len = file.metadata().context("reading the file's length")?.len();
    let mut total = 0;
    crate::uffd::for_each_data_run(file, len, |start, end| total += end - start)?;
    Ok(total)
}

/// One write of a merge: the piece `[start, end)` of one of the diff's runs.
struct MergeWrite {
    start: u64,
    end: u64,
}

impl MergeWrite {
    fn bytes(&self) -> u64 {
        self.end - self.start
    }

    /// Copy the piece from the diff to the same offset of the base.
    fn apply(
        &self,
        base: &std::fs::File,
        diff: &std::fs::File,
        shared: &MergeShared,
        buffer: &mut Vec<u8>,
    ) -> Result<MergeStats> {
        self.apply_with(base, diff, shared, buffer, &punch_hole)
    }

    /// Copy the piece from the diff to the same offset of the base, except its runs of all-zero granules at least
    /// `shared.min_punch` long, which `punch` makes holes of. The piece is read once, and its runs are told apart in
    /// the buffer (`piece_runs`).
    ///
    /// A granule the piece holds only part of, at an edge that is not a multiple of [`GRANULE`], is written: the
    /// rest of it is another piece's or keeps the base's bytes. No run is written or punched once a worker has
    /// raised `shared.stop`. Where the filesystem refuses a punch with EOPNOTSUPP, the zeros are written instead and
    /// counted apart, and `shared.cannot_punch` has every later zero run of the merge written without asking. Any
    /// other refusal fails the write.
    fn apply_with(
        &self,
        base: &std::fs::File,
        diff: &std::fs::File,
        shared: &MergeShared,
        buffer: &mut Vec<u8>,
        punch: MergePuncher<'_>,
    ) -> Result<MergeStats> {
        use std::os::unix::fs::FileExt;
        use std::sync::atomic::Ordering;

        let len = self.bytes() as usize;
        if buffer.len() < len {
            buffer.resize(len, 0);
        }
        let buffer = &mut buffer[..len];
        diff.read_exact_at(buffer, self.start)
            .with_context(|| format!("reading from diff at offset {}", self.start))?;
        let buffer = &buffer[..];
        let mut stats = MergeStats::default();
        for (run, hole) in piece_runs(self.start, buffer, shared.min_punch) {
            if shared.stop.load(Ordering::SeqCst) {
                break;
            }
            let offset = self.start + run.start as u64;
            let bytes = &buffer[run];
            let run_len = bytes.len() as u64;
            if hole && !shared.cannot_punch.load(Ordering::SeqCst) {
                match punch(base, offset, run_len) {
                    Ok(()) => {
                        stats.punches += 1;
                        stats.zero_bytes += run_len;
                        continue;
                    }
                    Err(nix::errno::Errno::EOPNOTSUPP) => {
                        shared.cannot_punch.store(true, Ordering::SeqCst)
                    }
                    Err(e) => bail!(
                        "punching a hole of {} bytes at offset {} of the base: {}",
                        run_len,
                        offset,
                        e
                    ),
                }
            }
            if hole {
                stats.unpunched_zero_bytes += run_len;
            }
            base.write_all_at(bytes, offset)
                .with_context(|| format!("writing to base at offset {offset}"))?;
        }
        Ok(stats)
    }
}

/// A granule of zeros, to compare the diff's granules with.
static ZERO_GRANULE: [u8; GRANULE as usize] = [0; GRANULE as usize];

/// The runs of `data`, which is the file from offset `start` on, each as a range of `data` and whether it is all-zero
/// granules. Runs are cut at multiples of [`GRANULE`] in the file and joined while they agree. A granule `data` holds
/// only part of, at either end, is not a zero granule.
fn granule_runs(
    start: u64,
    data: &[u8],
) -> impl Iterator<Item = (std::ops::Range<usize>, bool)> + '_ {
    let granule = GRANULE as usize;
    // The granule that begins at `at`: where it ends in `data`, and whether it is a whole granule of zeros.
    let granule_at = move |at: usize| {
        let end = data
            .len()
            .min(at + granule - ((start + at as u64) % GRANULE) as usize);
        (
            end,
            end - at == granule && data[at..end] == ZERO_GRANULE[..],
        )
    };
    let mut at = 0;
    // The granule at `at`, when the run before measured it and found it of the other kind.
    let mut measured = None;
    std::iter::from_fn(move || {
        if at >= data.len() {
            return None;
        }
        let (mut end, zero) = measured.take().unwrap_or_else(|| granule_at(at));
        while end < data.len() {
            let next = granule_at(end);
            if next.1 != zero {
                measured = Some(next);
                break;
            }
            end = next.0;
        }
        let run = at..end;
        at = end;
        Some((run, zero))
    })
}

/// The runs of a piece as the merge puts them on the base, each as a range of `data` and whether it is punched as a
/// hole: every run of all-zero granules at least `min_punch` long is, and the bytes between them are written, a
/// shorter zero run with the data beside it. A run is measured inside its piece, so a window boundary cuts one in
/// two.
fn piece_runs(
    start: u64,
    data: &[u8],
    min_punch: u64,
) -> impl Iterator<Item = (std::ops::Range<usize>, bool)> + '_ {
    let mut runs = granule_runs(start, data)
        .map(move |(run, zero)| {
            let hole = zero && run.len() as u64 >= min_punch;
            (run, hole)
        })
        .peekable();
    std::iter::from_fn(move || {
        let (mut run, hole) = runs.next()?;
        if !hole {
            while let Some((next, _)) = runs.next_if(|(_, next_hole)| !next_hole) {
                run.end = next.end;
            }
        }
        Some((run, hole))
    })
}

/// Punch a hole of `len` bytes at `offset` of `file`, keeping its length.
pub(crate) fn punch_hole(file: &std::fs::File, offset: u64, len: u64) -> nix::Result<()> {
    use nix::fcntl::{fallocate, FallocateFlags};

    let offset = libc::off_t::try_from(offset).map_err(|_| nix::errno::Errno::EOVERFLOW)?;
    let len = libc::off_t::try_from(len).map_err(|_| nix::errno::Errno::EOVERFLOW)?;
    fallocate(
        file,
        FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE,
        offset,
        len,
    )
}

/// The bytes a diff snapshot wrote, for the dirty-tracking check: what was measured, or 0
/// when it could not be, so a diff of unknown size is retried as a Full snapshot.
fn diff_bytes_written(snapshot: &str, measured: std::io::Result<u64>) -> u64 {
    match measured {
        Ok(bytes) => bytes,
        Err(e) => {
            error!(snapshot = %snapshot, error = %e,
                "could not measure what the diff wrote; it counts as nothing written");
            0
        }
    }
}

/// The name a diff is renamed to in its snapshot directory when the Full retry replaces it.
const SET_ASIDE_DIFF: &str = "memory.set-aside";

/// Rename the diff at `diff` out of the way of a Full snapshot written into `dir`, and return
/// where it went, or None when there was no diff.
fn set_diff_aside(diff: &Path, dir: &Path) -> std::io::Result<Option<PathBuf>> {
    let aside = dir.join(SET_ASIDE_DIFF);
    match std::fs::rename(diff, &aside) {
        Ok(()) => Ok(Some(aside)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Why `file` cannot take an in-place diff, or None: it is not `memory_bytes` long
/// (Firecracker truncates a memory file of another length and writes only the dirty pages
/// into it), or its filesystem does not report which extents it shares, which is how the
/// snapshot finds the pages Firecracker wrote.
fn memory_file_refuses_in_place_diff(
    file: &std::fs::File,
    memory_bytes: u64,
) -> std::io::Result<Option<String>> {
    let len = file.metadata()?.len();
    if len != memory_bytes {
        return Ok(Some(format!(
            "the parent's memory file is {len} bytes, the VM's memory {memory_bytes}"
        )));
    }
    Ok(
        match crate::storage::extents::reports_shared_extents(file) {
            Ok(true) => None,
            Ok(false) => Some("the filesystem does not report shared extents".to_string()),
            Err(e) => Some(format!("the filesystem cannot report extents: {e}")),
        },
    )
}

/// Create the empty file a Full snapshot's memory is written to, nodatacow where the store
/// has the flag. btrfs compresses only copy-on-write data, so on a store mounted with
/// `compress-force` the memory file is otherwise zstd-compressed in 128 KiB extents: a
/// restore that faults or replays scattered 4 KiB pages then reads and decompresses a whole
/// extent for each, which made replaying a 72 GiB working set 64 to 83 s against 32 s
/// uncompressed (128 GiB www guest, 2026-11-04). The price is disk: that memory file took
/// 47 GiB compressed and takes 128 GiB uncompressed. Firecracker opens the file without
/// truncating it, so the empty inode it finds keeps the flag. A file that already exists is
/// left as it is.
pub(crate) fn create_memory_file_nodatacow(path: &Path, snapshot: &str) -> Result<()> {
    let file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
    };
    let nodatacow = crate::storage::inode_flags::make_nodatacow(&file);
    debug!(snapshot = %snapshot, nodatacow, path = %path.display(), "created the memory file");
    Ok(())
}

/// Create the empty file a diff is merged into, with the base's nodatacow flag. btrfs shares
/// extents only between files whose flags agree, so a copy into a file of the other kind writes
/// every byte of the base again, which needs the base's size in free space. With the flags
/// matched the copy shares the base's extents, and a nodatacow base gives a nodatacow (so
/// uncompressed) merged file.
fn create_merge_target(base: &Path, dst: &Path) -> Result<()> {
    let base_file =
        std::fs::File::open(base).with_context(|| format!("opening {}", base.display()))?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .with_context(|| format!("creating {}", dst.display()))?;
    crate::storage::inode_flags::match_nodatacow(&base_file, &file);
    Ok(())
}

/// Clone the parent's memory file to `dst` for an in-place diff snapshot, with FICLONE.
///
/// Returns false, leaving no `dst`, when the snapshot has to be written as a sparse diff and
/// merged instead: the parent's file is not `memory_bytes` long (Firecracker truncates a
/// memory file of another length and writes only the dirty pages into it), the store cannot
/// clone it, or its filesystem does not report which extents a file shares, which is how the
/// snapshot finds the pages Firecracker wrote. A clone costs one reference per extent of the
/// parent's file, which is why it is made before the VM is paused.
async fn clone_base_for_in_place_diff(
    base: &Path,
    dst: &Path,
    memory_bytes: u64,
    snapshot: &str,
) -> Result<bool> {
    let (base, dst) = (base.to_path_buf(), dst.to_path_buf());
    let started = std::time::Instant::now();
    let outcome =
        tokio::task::spawn_blocking(move || -> Result<std::result::Result<(), String>> {
            let base_file = std::fs::File::open(&base)
                .with_context(|| format!("opening {}", base.display()))?;
            let base_len = base_file
                .metadata()
                .context("reading the base's length")?
                .len();
            if base_len != memory_bytes {
                return Ok(Err(format!(
                    "the parent's memory file is {base_len} bytes, the VM's memory {memory_bytes}"
                )));
            }
            let dst_file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&dst)
                .with_context(|| format!("creating {}", dst.display()))?;
            // btrfs refuses a clone between a nodatacow file and a copy-on-write one; the new
            // file is empty, so it can take the parent's flag and the clone run again.
            let mut cloned = crate::storage::pmem_store::ficlone(&base_file, &dst_file);
            if matches!(&cloned, Err(e) if e.raw_os_error() == Some(libc::EINVAL))
                && crate::storage::inode_flags::match_nodatacow(&base_file, &dst_file)
            {
                cloned = crate::storage::pmem_store::ficlone(&base_file, &dst_file);
            }
            let refused = match cloned {
                Ok(()) => memory_file_refuses_in_place_diff(&dst_file, memory_bytes)
                    .context("checking the cloned memory file")?,
                Err(e) => match e.raw_os_error() {
                    Some(libc::EXDEV | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOTTY) => Some(
                        format!("the store cannot clone the parent's memory file: {e}"),
                    ),
                    _ => {
                        return Err(
                            anyhow::Error::new(e).context("cloning the parent's memory file")
                        )
                    }
                },
            };
            match refused {
                None => Ok(Ok(())),
                Some(reason) => {
                    drop(dst_file);
                    std::fs::remove_file(&dst)
                        .with_context(|| format!("removing {}", dst.display()))?;
                    Ok(Err(reason))
                }
            }
        })
        .await
        .context("base clone task panicked")??;
    match outcome {
        Ok(()) => {
            info!(snapshot = %snapshot, clone_ms = started.elapsed().as_millis() as u64,
                "cloned the parent's memory file, the diff is written into it");
            Ok(true)
        }
        Err(reason) => {
            info!(snapshot = %snapshot, reason = %reason,
                "writing the diff to memory.diff and merging it");
            Ok(false)
        }
    }
}

/// Why the memory file a staged subvolume snapshot brought from the parent cannot take the
/// diff in place, or None. Firecracker opens the memory file by name and follows a symlink, so
/// the staged entry must be the regular file the subvolume snapshot made; opening it for
/// writing here finds a read-only file before the pause, where Firecracker would find it after.
fn staged_memory_refusal(path: &Path, memory_bytes: u64) -> Result<Option<String>> {
    use std::os::unix::fs::OpenOptionsExt;
    let meta =
        std::fs::symlink_metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if !meta.file_type().is_file() {
        return Ok(Some(
            "the parent's memory file is not a regular file".to_string(),
        ));
    }
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(e) => {
            return Ok(Some(format!(
                "the staged memory file cannot be opened for writing: {e}"
            )))
        }
    };
    memory_file_refuses_in_place_diff(&file, memory_bytes)
        .context("checking the staged memory file")
}

/// Whether the memory file a staged subvolume snapshot brought from the parent can take the
/// diff in place (`memory_file_refuses_in_place_diff`). The caller discards a refused
/// staging as a whole subvolume, since removing the file alone drops its references one
/// extent at a time.
async fn staged_memory_takes_in_place_diff(
    memory: &Path,
    memory_bytes: u64,
    snapshot: &str,
) -> Result<bool> {
    let path = memory.to_path_buf();
    let refused = tokio::task::spawn_blocking(move || staged_memory_refusal(&path, memory_bytes))
        .await
        .context("staged memory check task panicked")??;
    match refused {
        None => {
            info!(snapshot = %snapshot,
                "staged as a subvolume snapshot of the parent, the diff is written into its memory file");
            Ok(true)
        }
        Some(reason) => {
            info!(snapshot = %snapshot, reason = %reason, "writing the diff to memory.diff and merging it");
            Ok(false)
        }
    }
}

/// Free space a memory snapshot of a `memory_mib` guest needs. A full snapshot writes at
/// most all guest memory (the default Firecracker build leaves all-zero pages as holes), so
/// that is an upper bound and the check errs toward refusing. A diff snapshot needs a tenth
/// of it as a buffer.
pub(crate) fn snapshot_space_required(memory_mib: u32, diff: bool) -> u64 {
    let memory_bytes = u64::from(memory_mib) * 1024 * 1024;
    if diff {
        memory_bytes / 10
    } else {
        memory_bytes
    }
}

/// The free bytes on the filesystem that will hold the snapshot directory `snapshot_dir`
/// (its parent when it does not exist yet), as `available_after_deletes` reads them.
pub(crate) async fn snapshot_space_available(snapshot_dir: &Path, required: u64) -> Option<u64> {
    available_after_deletes(existing_or_parent(snapshot_dir), required).await
}

/// `dir`, or its parent when it does not exist yet.
fn existing_or_parent(dir: &Path) -> &Path {
    if dir.exists() {
        dir
    } else {
        dir.parent().unwrap_or(dir)
    }
}

/// A memory snapshot refused because its filesystem has less free space than it needs
/// (`snapshot_space_required`). Callers that know more, such as how much space there was
/// when they started, find it in the error chain and add it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSpaceShortfall {
    /// "full" or "diff".
    pub kind: &'static str,
    pub required_bytes: u64,
    pub available_bytes: u64,
    pub path: PathBuf,
}

impl std::fmt::Display for SnapshotSpaceShortfall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Not enough disk space for {} snapshot: need {} MiB, have {} MiB free on {}. \
             Use --mem to limit VM memory, or increase btrfs_size in rootfs-config.toml.",
            self.kind,
            self.required_bytes / (1024 * 1024),
            self.available_bytes / (1024 * 1024),
            self.path.display()
        )
    }
}

impl std::error::Error for SnapshotSpaceShortfall {}

/// The free bytes on the filesystem holding `path`, or None when statvfs fails. When fewer
/// than `required` are free, it first waits for btrfs to free the space of deleted
/// subvolumes: a replaced or pruned snapshot directory is deleted as a subvolume, and its
/// space comes back on the cleaner thread after the delete returns.
async fn available_after_deletes(path: &Path, required: u64) -> Option<u64> {
    let now = available_bytes(path)?;
    if now >= required {
        return Some(now);
    }
    crate::storage::disk::wait_for_deleted_subvolumes(path).await;
    available_bytes(path)
}

/// The free bytes on the filesystem holding `path` now, or None when statvfs fails.
fn available_bytes(path: &Path) -> Option<u64> {
    nix::sys::statvfs::statvfs(path)
        .ok()
        .map(|stat| stat.blocks_available() * stat.fragment_size())
}

/// What giving an in-place diff's long zero runs back as holes did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InPlaceStats {
    /// Bytes in the extents the snapshot wrote, the memory file's unshared ones.
    pub written_bytes: u64,
    /// Those extents, with touching ones joined.
    pub ranges: u64,
    /// Bytes read to find zero runs: the ranges long enough to hold one.
    pub read_bytes: u64,
    /// Holes punched, one fallocate call each.
    pub punches: u64,
    /// Bytes the punches covered (see `MergeStats::zero_bytes`).
    pub zero_bytes: u64,
    /// Bytes of zero runs long enough to punch that stay written, because the filesystem
    /// refused the punch: those of the range it refused in. Later ranges are not read.
    pub unpunched_zero_bytes: u64,
}

/// Punch the long zero runs of an in-place diff as holes, as a merge does for the zero runs
/// of a sparse diff (`MergeWrite::apply_with`), so memory the guest gave back costs the
/// snapshot nothing. Only the extents the snapshot wrote are considered: the memory file's
/// unshared extents, with touching ones joined. A range shorter than `min_punch` cannot hold
/// a run to punch and is not read, which skips most of a diff of scattered pages. A longer
/// one is read in pieces cut at multiples of `MERGE_WINDOW`, and in each piece every run of
/// all-zero granules at least `min_punch` long is punched (`piece_runs`). The data is left
/// where Firecracker wrote it. Where the filesystem refuses a punch with EOPNOTSUPP, the zeros
/// stay written and nothing more is read or punched: the zero runs of the rest of that range
/// are counted apart, and later ranges are not read. The file is flushed before this
/// returns, as a merged file is.
fn punch_in_place_diff(path: &Path, min_punch: u64) -> Result<InPlaceStats> {
    punch_in_place_diff_with(path, min_punch, &punch_hole)
}

/// `punch_in_place_diff` with the punch it makes passed in, for the tests.
fn punch_in_place_diff_with(
    path: &Path,
    min_punch: u64,
    punch: MergePuncher<'_>,
) -> Result<InPlaceStats> {
    use std::os::unix::fs::FileExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let ranges = crate::storage::extents::unshared_ranges(&file)
        .context("reading the in-place diff's extents")?;
    let mut stats = InPlaceStats {
        ranges: ranges.len() as u64,
        ..Default::default()
    };
    stats.written_bytes = ranges.iter().map(|range| range.end - range.start).sum();
    let mut cannot_punch = false;
    let mut buffer = Vec::new();
    for range in ranges {
        if cannot_punch {
            break;
        }
        if range.end - range.start < min_punch {
            continue;
        }
        stats.read_bytes += range.end - range.start;
        let mut start = range.start;
        while start < range.end {
            let end = range.end.min((start / MERGE_WINDOW + 1) * MERGE_WINDOW);
            buffer.resize((end - start) as usize, 0);
            file.read_exact_at(&mut buffer, start)
                .with_context(|| format!("reading the in-place diff at offset {start}"))?;
            for (run, hole) in piece_runs(start, &buffer, min_punch) {
                if !hole {
                    continue;
                }
                let (offset, len) = (start + run.start as u64, run.len() as u64);
                if cannot_punch {
                    stats.unpunched_zero_bytes += len;
                    continue;
                }
                match punch(&file, offset, len) {
                    Ok(()) => {
                        stats.punches += 1;
                        stats.zero_bytes += len;
                    }
                    Err(nix::errno::Errno::EOPNOTSUPP) => {
                        cannot_punch = true;
                        stats.unpunched_zero_bytes += len;
                    }
                    Err(e) => bail!(
                        "punching a hole of {} bytes at offset {} of the in-place diff: {}",
                        len,
                        offset,
                        e
                    ),
                }
            }
            start = end;
        }
    }
    file.sync_all().context("flushing the in-place diff")?;
    Ok(stats)
}

/// Whether the byte at `offset` of the diff is data.
fn diff_has_data_at(diff_file: &std::fs::File, offset: u64) -> Result<bool> {
    match lseek(diff_file, offset as i64, Whence::SeekData) {
        Ok(pos) => Ok(pos as u64 == offset),
        // ENXIO means no more data after this offset
        Err(nix::errno::Errno::ENXIO) => Ok(false),
        Err(e) => Err(anyhow::anyhow!(
            "SEEK_DATA failed at offset {}: {}",
            offset,
            e
        )),
    }
}

/// The writes for window `index` of a file of `size` bytes, counted in `stats`: one for each piece of the diff's
/// runs inside the window.
fn window_writes(
    diff_file: &std::fs::File,
    index: u64,
    size: u64,
    window: u64,
    stats: &mut MergeStats,
) -> Result<Vec<MergeWrite>> {
    let start = index * window;
    let end = size.min(start + window);
    // A run that began in an earlier window is counted there.
    let mut begun_before = start > 0 && diff_has_data_at(diff_file, start - 1)?;
    let mut writes: Vec<MergeWrite> = Vec::new();
    let mut offset = start;
    while offset < end {
        // Find the next data run (skip holes)
        let data_start = match lseek(diff_file, offset as i64, Whence::SeekData) {
            Ok(pos) => pos as u64,
            // ENXIO means no more data after this offset
            Err(nix::errno::Errno::ENXIO) => break,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "SEEK_DATA failed at offset {}: {}",
                    offset,
                    e
                ));
            }
        };
        if data_start >= end {
            break;
        }
        // Data is followed by a hole, at the end of the file if nowhere sooner, so this seek has no error that
        // means "data to the end". Reading one as that would lay zeros over the base.
        let run_end = lseek(diff_file, data_start as i64, Whence::SeekHole)
            .map_err(|e| anyhow::anyhow!("SEEK_HOLE failed at offset {}: {}", data_start, e))?
            as u64;
        anyhow::ensure!(
            run_end > data_start && run_end <= size,
            "the diff's data run at offset {} ends at {} in a file of {} bytes",
            data_start,
            run_end,
            size
        );
        let data_end = run_end.min(end);
        if !(begun_before && data_start == start) {
            stats.runs += 1;
        }
        begun_before = false;
        stats.diff_bytes += data_end - data_start;
        stats.writes += 1;
        writes.push(MergeWrite {
            start: data_start,
            end: data_end,
        });
        offset = data_end;
    }
    Ok(writes)
}

/// One worker's share of a pass: it takes the next window nobody has taken until none is left or `shared.stop` is
/// raised.
/// With `io` it makes each window's writes; without, it only counts them.
fn merge_windows(
    base_path: &Path,
    diff_path: &Path,
    size: u64,
    window: u64,
    next: &std::sync::atomic::AtomicU64,
    shared: &MergeShared,
    io: Option<MergeIo<'_>>,
) -> Result<MergeStats> {
    use std::sync::atomic::Ordering;

    let diff_file = std::fs::File::open(diff_path)
        .with_context(|| format!("opening diff snapshot: {}", diff_path.display()))?;
    let base_file = match io {
        Some(_) => Some(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(base_path)
                .with_context(|| {
                    format!("opening base snapshot for writing: {}", base_path.display())
                })?,
        ),
        None => None,
    };
    let windows = size.div_ceil(window);
    let mut stats = MergeStats::default();
    let mut buffer: Vec<u8> = Vec::new();
    while !shared.stop.load(Ordering::SeqCst) {
        let index = next.fetch_add(1, Ordering::SeqCst);
        if index >= windows {
            break;
        }
        let writes = window_writes(&diff_file, index, size, window, &mut stats)?;
        if let (Some(io), Some(base_file)) = (io, base_file.as_ref()) {
            for write in &writes {
                if shared.stop.load(Ordering::SeqCst) {
                    return Ok(stats);
                }
                stats.add(&(io.write)(
                    write,
                    base_file,
                    &diff_file,
                    shared,
                    &mut buffer,
                )?);
            }
        }
    }
    Ok(stats)
}

/// One pass over every window of the file with up to `workers` workers. The calling thread is one of them, so a
/// pass with one worker starts no thread, and a host that refuses a thread still merges with the workers it got.
///
/// A worker that fails or panics raises `shared.stop`, and the others make no further write or punch, inside a
/// piece or after it: the file is no longer wanted, and on a full disk every write they add is taken from whatever else is writing there.
fn merge_pass(
    base_path: &Path,
    diff_path: &Path,
    size: u64,
    window: u64,
    workers: u64,
    shared: &MergeShared,
    io: Option<MergeIo<'_>>,
) -> Result<MergeStats> {
    use std::sync::atomic::Ordering;

    let next = std::sync::atomic::AtomicU64::new(0);
    let work = || -> Result<MergeStats> {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            merge_windows(base_path, diff_path, size, window, &next, shared, io)
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("a merge worker panicked")));
        if result.is_err() {
            shared.stop.store(true, Ordering::SeqCst);
        }
        result
    };
    let (results, started) = std::thread::scope(|scope| {
        let handles: Vec<_> = (1..workers)
            .filter_map(|worker| {
                std::thread::Builder::new()
                    .name(format!("fcvm-merge-{worker}"))
                    .spawn_scoped(scope, work)
                    .ok()
            })
            .collect();
        let started = handles.len() as u64 + 1;
        let mut results = vec![work()];
        results.extend(handles.into_iter().map(|handle| {
            handle
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("a merge worker panicked")))
        }));
        (results, started)
    });
    let mut stats = MergeStats {
        workers: started,
        ..MergeStats::default()
    };
    for result in results {
        stats.add(&result?);
    }
    Ok(stats)
}

/// `merge_diff_snapshot` with its tuning and the way to the base as arguments.
fn merge_with(
    base_path: &Path,
    diff_path: &Path,
    tuning: &MergeTuning,
    io: MergeIo<'_>,
) -> Result<MergeStats> {
    use std::os::unix::fs::MetadataExt;

    anyhow::ensure!(
        tuning.window > 0
            && tuning.workers > 0
            && tuning.bytes_per_worker > 0
            && tuning.writes_per_worker > 0,
        "a merge needs a window of at least one byte and at least one worker"
    );
    anyhow::ensure!(
        tuning.window.is_multiple_of(GRANULE),
        "a merge window of {} bytes is not a multiple of the {}-byte granule, so two workers could share one",
        tuning.window,
        GRANULE
    );
    let diff_meta = std::fs::metadata(diff_path)
        .with_context(|| format!("getting diff file metadata: {}", diff_path.display()))?;
    let size = diff_meta.len();
    let base_size = std::fs::metadata(base_path)
        .with_context(|| format!("getting base file metadata: {}", base_path.display()))?
        .len();
    anyhow::ensure!(
        base_size == size,
        "the base memory file holds {} bytes and the diff {}: they are not snapshots of the same guest memory",
        base_size,
        size
    );

    // Both passes find the diff's data with SEEK_DATA and SEEK_HOLE in a loop of their own, a window at a time. The
    // diff is flushed here, once, before the first of those seeks: until then a page still dirty in the page cache
    // reads as a hole on FUSE, and the merge would leave it out of the base, and many of them make each seek slow on
    // btrfs. A diff that its VMM synced costs nothing here.
    let diff = std::fs::File::open(diff_path)
        .with_context(|| format!("opening diff snapshot: {}", diff_path.display()))?;
    crate::uffd::flush_for_hole_walk(&diff)
        .with_context(|| format!("diff snapshot: {}", diff_path.display()))?;
    drop(diff);

    let shared = MergeShared::new(tuning.min_punch);
    // The walk that counts only seeks, and what it has to cover is known before it starts from the blocks the
    // diff has allocated. A small diff is walked on the calling thread.
    let planners = (diff_meta.blocks() * 512)
        .div_ceil(tuning.bytes_per_worker)
        .clamp(1, tuning.workers);
    let plan = merge_pass(
        base_path,
        diff_path,
        size,
        tuning.window,
        planners,
        &shared,
        None,
    )?;
    let workers = plan
        .diff_bytes
        .div_ceil(tuning.bytes_per_worker)
        .max(plan.writes.div_ceil(tuning.writes_per_worker))
        .clamp(1, tuning.workers);

    let stats = merge_pass(
        base_path,
        diff_path,
        size,
        tuning.window,
        workers,
        &shared,
        Some(io),
    )?;
    // A filesystem that cannot punch holes refuses every punch alike, so the merge says it once.
    if stats.unpunched_zero_bytes > 0 {
        warn!(
            base = %base_path.display(),
            unpunched_zero_bytes = stats.unpunched_zero_bytes,
            "the filesystem cannot punch holes (EOPNOTSUPP), so the zero runs the merge would have punched were written as zeros"
        );
    }

    // The caller names this file in the snapshot's config.json next, so its bytes have to be on disk first, and an
    // error the kernel met writing them back has to fail the snapshot.
    let base_file = std::fs::OpenOptions::new()
        .write(true)
        .open(base_path)
        .with_context(|| format!("opening the merged memory file: {}", base_path.display()))?;
    (io.flush)(&base_file).context("flushing the merged memory file")?;
    Ok(stats)
}

/// For a confined start, as soon as its Firecracker binary is known and before anything is
/// created: the binary has the seccomp filter `fcvm setup` compiled for it, unchanged
/// ([`crate::confine::Decision::require_filter`]). A host that was upgraded and not set up
/// again is refused here with nothing started, and so is a start whose Firecracker binary
/// cannot be found: no start builds one (`fcvm setup` does), so there is nothing to wait
/// for. The launch makes this check again on the binary it runs, and hands the VMM the bytes
/// it checked.
pub fn require_confined_filter(
    decision: &crate::confine::Decision,
    runtime_config: &RuntimeConfig,
) -> Result<()> {
    if decision.confinement().is_none() {
        return Ok(());
    }
    let unfound = |why: String| {
        anyhow::anyhow!(
            "this start must be confined and cannot be; nothing was started:\n  seccomp: \
             {why}, so its confined seccomp filter cannot be checked. Run `fcvm setup`"
        )
    };
    let firecracker = match runtime_config.firecracker_bin.clone() {
        Some(path) => path,
        None => find_firecracker(runtime_config)
            .map_err(|error| unfound(format!("no Firecracker binary was found ({error:#})")))?,
    };
    if !firecracker.exists() {
        return Err(unfound(format!(
            "the Firecracker binary {} does not exist",
            firecracker.display()
        )));
    }
    decision.require_filter(&firecracker)
}

/// Returns the path to the Firecracker binary if it exists and meets minimum version requirements.
/// Fails with a clear error if Firecracker is not found or version is too old.
///
/// Resolution order:
/// 1. `RuntimeConfig.firecracker_bin` (from --firecracker-bin, the binary a snapshot
///    recorded, or the kernel profile / [firecracker] config)
/// 2. `FCVM_FIRECRACKER_BIN` env var
///
/// With neither, it fails: PATH is never searched, because a system-wide
/// Firecracker is not one of fcvm's builds.
pub fn find_firecracker(config: &RuntimeConfig) -> Result<std::path::PathBuf> {
    find_firecracker_with_version(config).map(|(firecracker_bin, _)| firecracker_bin)
}

/// [`find_firecracker`], also returning the version the binary reports.
pub(crate) fn find_firecracker_with_version(
    config: &RuntimeConfig,
) -> Result<(std::path::PathBuf, FirecrackerVersion)> {
    let firecracker_bin = if let Some(ref path) = config.firecracker_bin {
        if !path.exists() {
            anyhow::bail!("Firecracker binary {} does not exist", path.display());
        }
        path.clone()
    } else if let Ok(path) = std::env::var("FCVM_FIRECRACKER_BIN") {
        let p = std::path::PathBuf::from(&path);
        if !p.exists() {
            anyhow::bail!("FCVM_FIRECRACKER_BIN={} does not exist", path);
        }
        p
    } else {
        anyhow::bail!("no Firecracker is configured: rootfs-config.toml has no [firecracker] section and no kernel profile names a firecracker_repo; add one, or set FCVM_FIRECRACKER_BIN")
    };

    // Check version. Cached per binary identity (path + mtime + size): this runs
    // on every VM launch and clone, and the answer only changes when the binary
    // does — a rebuilt or swapped firecracker is re-probed. See version_cache.
    let version_str =
        crate::version_cache::version_output(&firecracker_bin).with_context(|| {
            format!(
                "checking firecracker version at {}",
                firecracker_bin.display()
            )
        })?;
    let version = parse_firecracker_version(&version_str).with_context(|| {
        format!(
            "binary: {}, stdout: {:?}",
            firecracker_bin.display(),
            version_str.trim(),
        )
    })?;

    if !version.at_least(MIN_FIRECRACKER_VERSION) {
        anyhow::bail!(
            "Firecracker version {}.{}.{}{} is too old. Minimum required: {}.{}.{} (the first whose balloon configuration says whether it reports free pages, which snapshots and restores read)",
            version.release.0, version.release.1, version.release.2,
            if version.prerelease { " (pre-release)" } else { "" },
            MIN_FIRECRACKER_VERSION.0, MIN_FIRECRACKER_VERSION.1, MIN_FIRECRACKER_VERSION.2
        );
    }

    debug!(
        "Found Firecracker {}.{}.{} at {:?}",
        version.release.0, version.release.1, version.release.2, firecracker_bin
    );

    Ok((firecracker_bin, version))
}

/// What `<cloud-hypervisor> --version` prints, trimmed (`cloud-hypervisor v55.0-751-g41e5ae726f0a`).
/// Cached per binary identity, and only when the probe succeeds, so a binary that cannot
/// run here keeps failing.
pub(crate) fn cloud_hypervisor_version(bin: &std::path::Path) -> Option<String> {
    crate::version_cache::version_output(bin)
        .ok()
        .map(|s| s.trim().to_string())
}

/// Locate the Cloud Hypervisor binary (#632).
///
/// Resolution order:
///   1. `FCVM_CLOUD_HYPERVISOR_BIN` (explicit override)
///   2. the build of the commit the config's `[cloud_hypervisor]` section names
///      (assets_dir/cloud-hypervisor/cloud-hypervisor-<sha>.bin, built by
///      `fcvm setup --cloud-hypervisor`). Its name is computed from the config, so this
///      needs no network, and when that file is absent the lookup fails: no other build
///      in the store and nothing on PATH stands in for the configured commit.
///   3. `cloud-hypervisor` on PATH, only for a config with no `[cloud_hypervisor]` section
pub fn find_cloud_hypervisor() -> Result<std::path::PathBuf> {
    // 1. Explicit override — must exist and run; no fallback (the user asked for THIS one).
    if let Ok(path) = std::env::var("FCVM_CLOUD_HYPERVISOR_BIN") {
        let p = std::path::PathBuf::from(&path);
        if !p.exists() {
            anyhow::bail!("FCVM_CLOUD_HYPERVISOR_BIN={} does not exist", path);
        }
        match cloud_hypervisor_version(&p) {
            Some(v) => {
                debug!(
                    "Found Cloud Hypervisor via FCVM_CLOUD_HYPERVISOR_BIN {:?}: {}",
                    p, v
                );
                return Ok(p);
            }
            None => anyhow::bail!("FCVM_CLOUD_HYPERVISOR_BIN={} failed `--version`", path),
        }
    }

    let (plan, _, _) = crate::setup::rootfs::load_plan()
        .context("reading the config that names the Cloud Hypervisor build")?;
    find_configured_cloud_hypervisor(&plan, cloud_hypervisor_version, || {
        which::which("cloud-hypervisor").map_err(Into::into)
    })
}

/// [`find_cloud_hypervisor`] for the loaded config `plan`: the build it names, in the store
/// of the assets directory it names. Both come from that one config and not from this
/// process's paths: `fcvm fleet` starts with the default paths, and its agent looks up the
/// build that its `fcvm vm run` commands, which read the config, run.
fn find_configured_cloud_hypervisor(
    plan: &crate::setup::rootfs::Plan,
    version_of: impl Fn(&std::path::Path) -> Option<String>,
    on_path: impl FnOnce() -> Result<std::path::PathBuf>,
) -> Result<std::path::PathBuf> {
    find_cloud_hypervisor_in(
        plan.cloud_hypervisor.as_ref(),
        &crate::setup::kernel::cloud_hypervisor_store_of(plan),
        version_of,
        on_path,
    )
}

/// [`find_cloud_hypervisor`] after the override: the configured build in `store`, or PATH
/// when nothing is configured. `version_of` and `on_path` are parameters so tests need
/// neither a real binary nor the process's PATH.
fn find_cloud_hypervisor_in(
    pin: Option<&crate::setup::rootfs::CloudHypervisorConfig>,
    store: &std::path::Path,
    version_of: impl Fn(&std::path::Path) -> Option<String>,
    on_path: impl FnOnce() -> Result<std::path::PathBuf>,
) -> Result<std::path::PathBuf> {
    // 2. The configured build, or nothing.
    if let Some(pin) = pin {
        let bin = crate::setup::kernel::cloud_hypervisor_path_in(store, pin)?;
        if !bin.exists() {
            anyhow::bail!(
                "Cloud Hypervisor commit {} of {} is not built here ({} is missing): run \
                 `fcvm setup --cloud-hypervisor`, or set FCVM_CLOUD_HYPERVISOR_BIN",
                pin.commit,
                pin.repo,
                bin.display()
            );
        }
        return match version_of(&bin) {
            Some(v) => {
                debug!("Found Cloud Hypervisor (configured build) {:?}: {}", bin, v);
                Ok(bin)
            }
            None => anyhow::bail!(
                "the Cloud Hypervisor build of commit {} ({}) failed `--version`; remove it and \
                 run `fcvm setup --cloud-hypervisor`",
                pin.commit,
                bin.display()
            ),
        };
    }

    // 3. PATH, for a config that names no build.
    let bin = on_path().context(
        "cloud-hypervisor not found: the config has no [cloud_hypervisor] section to build \
         one from; set FCVM_CLOUD_HYPERVISOR_BIN, or install it on PATH",
    )?;
    match version_of(&bin) {
        Some(v) => {
            debug!("Found Cloud Hypervisor on PATH {:?}: {}", bin, v);
            Ok(bin)
        }
        None => anyhow::bail!(
            "cloud-hypervisor on PATH ({}) failed `--version`",
            bin.display()
        ),
    }
}

/// Parse Firecracker version from `--version` output without compiling a `Regex`.
///
/// Matches the leftmost `v?(\d+)\.(\d+)\.(\d+)(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?`
/// occurrence (e.g. `"Firecracker v1.17.0-dev+fcvm.drive-overrides"`).
pub(crate) fn parse_firecracker_version(output: &str) -> Result<FirecrackerVersion> {
    fn is_meta_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'.' || b == b'-'
    }

    let bytes = output.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        let digit_start = if bytes[pos] == b'v' { pos + 1 } else { pos };
        let mut i = digit_start;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == digit_start || i >= bytes.len() || bytes[i] != b'.' {
            pos += 1;
            continue;
        }
        let major_end = i;
        i += 1;
        let minor_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == minor_start || i >= bytes.len() || bytes[i] != b'.' {
            pos += 1;
            continue;
        }
        let minor_end = i;
        i += 1;
        let patch_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == patch_start {
            pos += 1;
            continue;
        }
        let patch_end = i;

        let major: u32 = output[digit_start..major_end]
            .parse()
            .context("invalid major version")?;
        let minor: u32 = output[minor_start..minor_end]
            .parse()
            .context("invalid minor version")?;
        let patch: u32 = output[patch_start..patch_end]
            .parse()
            .context("invalid patch version")?;

        let prerelease = if i + 1 < bytes.len() && bytes[i] == b'-' && is_meta_byte(bytes[i + 1]) {
            i += 1;
            while i < bytes.len() && is_meta_byte(bytes[i]) {
                i += 1;
            }
            true
        } else {
            false
        };

        let build_slice = if i + 1 < bytes.len() && bytes[i] == b'+' && is_meta_byte(bytes[i + 1]) {
            let start = i + 1;
            i = start;
            while i < bytes.len() && is_meta_byte(bytes[i]) {
                i += 1;
            }
            &output[start..i]
        } else {
            ""
        };

        let mut build = build_slice.split('.');
        let is_fcvm = build.next() == Some("fcvm");
        let (mut drive_overrides, mut numa_window, mut write_set, mut tap_fd, mut block_queues) =
            (false, false, false, false, false);
        let (mut disk_arrival, mut save_base, mut prefault, mut mem_map) =
            (false, false, false, false);
        let (mut prefault_list, mut prefault_map, mut copy_ahead) = (false, false, false);
        let mut free_ranges = false;
        if is_fcvm {
            for tag in build {
                match tag {
                    "drive-overrides" => drive_overrides = true,
                    "numa-window" => numa_window = true,
                    "write-set" => write_set = true,
                    "tap-fd" => tap_fd = true,
                    "block-queues" => block_queues = true,
                    "disk-arrival" => disk_arrival = true,
                    "save-base" => save_base = true,
                    "prefault" => prefault = true,
                    "mem-map" => mem_map = true,
                    "prefault-list" => prefault_list = true,
                    "prefault-map" => prefault_map = true,
                    "copy-ahead" => copy_ahead = true,
                    "free-ranges" => free_ranges = true,
                    _ => {}
                }
            }
        }
        return Ok(FirecrackerVersion {
            release: (major, minor, patch),
            prerelease,
            drive_overrides,
            numa_window,
            write_set,
            tap_fd,
            block_queues,
            disk_arrival,
            save_base,
            prefault,
            mem_map,
            prefault_list,
            prefault_map,
            copy_ahead,
            free_ranges,
        });
    }

    anyhow::bail!("could not parse Firecracker version from output")
}

/// A Firecracker build's version, from its `--version` output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FirecrackerVersion {
    /// (major, minor, patch).
    pub release: (u32, u32, u32),
    /// Whether the version carries a pre-release suffix such as `-dev`.
    pub prerelease: bool,
    /// Whether the build metadata says the snapshot load takes `drive_overrides`
    /// (`+fcvm.drive-overrides`, ejc3/firecracker).
    pub drive_overrides: bool,
    /// Whether the build takes `--numa-balancing-after-secs` (`+fcvm.…numa-window`).
    pub numa_window: bool,
    /// Whether a File-backend load takes `mem_backend.write_set_path` (`+fcvm.…write-set`).
    /// Earlier builds refuse the field.
    pub write_set: bool,
    /// Whether the build metadata says a net device takes `host_dev_fd`, a TAP queue the
    /// VMM inherited (`tap-fd` after `+fcvm.`, ejc3/firecracker).
    pub tap_fd: bool,
    /// Whether a drive takes a queue count (`block-queues` after `+fcvm.`), which puts the
    /// drive's queue on a worker thread of its own. A build without it refuses the field.
    pub block_queues: bool,
    /// Whether a drive's requests wait for the pieces of a file that is still arriving
    /// (`disk-arrival` after `+fcvm.`, `crate::storage::arrival`). Another build reads zeros
    /// where a piece is missing.
    pub disk_arrival: bool,
    /// Whether a Full snapshot takes `base_mem_file_path` (`save-base` after `+fcvm.`). A
    /// build without it refuses the field.
    pub save_base: bool,
    /// Whether the machine config takes `prefault_memory` (`prefault` after `+fcvm.`).
    pub prefault: bool,
    /// Whether a snapshot create takes `mem_map_path` (`mem-map` after `+fcvm.`).
    pub mem_map: bool,
    /// Whether a snapshot load takes `prefault_list_path` (`prefault-list` after `+fcvm.`).
    pub prefault_list: bool,
    /// Whether that load also takes `prefault_list_map` (`prefault-map` after `+fcvm.`).
    pub prefault_map: bool,
    /// Whether there is `/snapshot/copy-ahead` (`copy-ahead` after `+fcvm.`).
    pub copy_ahead: bool,
    /// Whether a File-backend load takes `mem_backend.free_ranges` (`free-ranges` after `+fcvm.`).
    pub free_ranges: bool,
}

/// The pages that Firecracker puts in before a VM on held memory runs
/// (`crate::storage::prefault_list`).
#[derive(Debug, Clone)]
pub struct Prefault {
    /// The pipe through which the server of the held memory gives the list
    /// (`crate::uffd::MemoryBase::list_pipe`).
    pub list: PathBuf,
    /// Whether it names pages, of an earlier VM. An empty one only ends the wait.
    pub listed: bool,
    /// Whether the VM needs a Firecracker that waits for it: the memory gets an overlay's pages first.
    pub wait: bool,
    /// Whether KVM maps all of them then, also those that were only read.
    pub map: bool,
    /// How long that may take, on top of a load's usual time.
    pub within: std::time::Duration,
    /// The command's shutdown request, which ends the load.
    pub stop: tokio_util::sync::CancellationToken,
}

/// What a load is given as `prefault_list_path` and `prefault_list_map`. A Firecracker that does not
/// take them runs the VM without: its guest then waits for the pages one by one. A VM of an overlay
/// it cannot run: it would touch pages before the overlay's are there.
fn prefault_to_send(
    prefault: Option<&Prefault>,
    vmm: FirecrackerVersion,
) -> Result<(Option<String>, Option<bool>)> {
    let Some(Prefault {
        list,
        listed,
        map,
        wait,
        ..
    }) = prefault
    else {
        return Ok((None, None));
    };
    anyhow::ensure!(
        vmm.prefault_list || !wait,
        "the snapshot's Firecracker cannot start a VM of an overlay on held memory: it does not wait \
         for the overlay's pages (its version does not say `prefault-list`)"
    );
    if *listed && (!vmm.prefault_list || (*map && !vmm.prefault_map)) {
        info!(
            list = %list.display(),
            takes_a_list = vmm.prefault_list,
            maps_it = vmm.prefault_map,
            "the snapshot's Firecracker does not do all that is asked for with the list of pages"
        );
    }
    if !vmm.prefault_list {
        return Ok((None, None));
    }
    let map = (*map && vmm.prefault_map).then_some(true);
    Ok((Some(list.display().to_string()), map))
}

/// The context of a snapshot load that failed. A restore that died under its memory server
/// is told from other failed restores by it (`restore_failure_with_its_memory_server`).
pub(crate) const LOADING_SNAPSHOT: &str = "loading snapshot";

/// Whether the Firecracker at `bin` takes `--numa-balancing-after-secs`. False when its
/// version cannot be read: the flag is then left off, which leaves its guest memory under
/// the default policy.
pub(crate) fn firecracker_takes_numa_window(bin: &Path) -> bool {
    crate::version_cache::version_output(bin)
        .ok()
        .and_then(|out| parse_firecracker_version(&out).ok())
        .is_some_and(|version| version.numa_window)
}

/// Whether the Firecracker at `bin` takes a drive's `discard`, which 1.17.0 added. False when
/// its version cannot be read: the guest then keeps its free blocks, as it did before.
pub(crate) fn firecracker_takes_discard(bin: &Path) -> bool {
    crate::version_cache::version_output(bin)
        .ok()
        .and_then(|out| parse_firecracker_version(&out).ok())
        .is_some_and(|version| version.takes_discard())
}

/// Fails unless the Firecracker at `bin` can allocate and map a guest's memory before the
/// guest starts (`prefault_memory`). The caller asked for it, so it is not left out quietly.
pub(crate) fn firecracker_must_prefault(bin: &Path) -> Result<()> {
    ensure_prefault(bin, &crate::version_cache::version_output(bin)?)
}

fn ensure_prefault(bin: &Path, version: &str) -> Result<()> {
    anyhow::ensure!(
        parse_firecracker_version(version)?.prefault,
        "{} does not take --prefault-memory: its version ({}) does not say `prefault`",
        bin.display(),
        version.lines().next().unwrap_or_default()
    );
    Ok(())
}

/// Where the Firecracker at `bin` serves a drive's queue: on a worker thread of the drive's
/// own when its version says it takes a queue count, and on the VMM thread when it does not
/// or its version cannot be read.
pub(crate) fn firecracker_drive_queue(bin: &Path) -> crate::firecracker::api::DriveQueue {
    let version = crate::version_cache::version_output(bin)
        .map_err(|e| format!("{e:#}"))
        .and_then(|out| parse_firecracker_version(&out).map_err(|e| format!("{e:#}")));
    let takes = match version {
        Ok(version) => version.block_queues,
        Err(e) => {
            warn!(
                firecracker = %bin.display(),
                error = %e,
                "could not read the Firecracker version; serving every drive on the VMM thread"
            );
            false
        }
    };
    if takes {
        crate::firecracker::api::DriveQueue::Workers(1)
    } else {
        crate::firecracker::api::DriveQueue::VmmThread
    }
}

impl FirecrackerVersion {
    /// Whether this build has everything release `min` shipped. A pre-release of `min`
    /// itself does not count: a `1.16.0-dev` build can predate changes 1.16.0 includes.
    fn at_least(&self, min: (u32, u32, u32)) -> bool {
        self.release > min || (self.release == min && !self.prerelease)
    }

    /// Whether a drive takes `discard`. Earlier builds refuse the field.
    fn takes_discard(&self) -> bool {
        self.at_least((1, 17, 0))
    }
}

/// Whether a clone restored by `backend` gets its TAP as a queue it inherits, which is what
/// lets it run in a pooled namespace (`crate::netpool`): a pooled TAP is attached once, by
/// its namespace's holder, and nothing can attach to it by name. `firecracker` is the
/// version of the binary the restore runs, when the backend is Firecracker and the binary
/// could be read.
pub(crate) fn vmm_takes_a_tap_queue(
    backend: crate::hypervisor::Backend,
    firecracker: Option<FirecrackerVersion>,
) -> bool {
    backend == crate::hypervisor::Backend::Firecracker
        && firecracker.is_some_and(|version| version.tap_fd)
}

/// A clone that was lent a pooled namespace hands its VMM the TAP's queue, and only a
/// Firecracker whose version says `tap-fd` takes one. The claim was made for a binary that
/// does ([`vmm_takes_a_tap_queue`]); this is the same question asked of the binary the
/// restore is about to run, so a mismatch between the two is named here and not by the
/// snapshot load refusing a field it does not know.
pub(crate) fn tap_queue_needs_its_capability(
    tap_fd: Option<std::os::fd::RawFd>,
    firecracker: FirecrackerVersion,
) -> Result<()> {
    if tap_fd.is_some() && !firecracker.tap_fd {
        bail!(
            "this clone was lent a pooled namespace, whose TAP is a queue the VMM inherits, and \
             the Firecracker that restores it does not take one (no `tap-fd` in its version): \
             the binary the claim was made for is not the one the restore runs"
        );
    }
    Ok(())
}

/// Refuse the snapshot of a VM while a disk beside its root disk `disk_path`, or that one, is
/// still arriving, and that of a VM whose disk reads are recorded. The same goes for `image_disk`,
/// the VM's disk in the image cache: a clone runs on it while an import fills it.
pub(crate) fn ensure_the_vms_disks_are_whole(
    disk_path: &Path,
    image_disk: Option<&Path>,
) -> Result<()> {
    let disks = disk_path.parent().context("a disk path has a directory")?;
    crate::storage::disk_reads::ensure_not_recorded(disks)?;
    crate::storage::arrival::ensure_whole(disk_path, "snapshot its VM")?;
    crate::storage::arrival::ensure_all_whole(disks, "snapshot its VM")?;
    match image_disk {
        Some(disk) if crate::storage::arrival::is_incomplete(disk)? => {
            crate::storage::arrival::ensure_whole(disk, "snapshot its VM")
        }
        _ => Ok(()),
    }
}

/// Take the snapshot's disk at `source` for the clone, to `dest`, if it is still arriving, as
/// `create_cow_disk` takes the root disk. Whether it did. What is at `dest` then is a copy that
/// a btrfs snapshot of the disks' directory made, and nobody fills it. Fails, naming the clone
/// that took it, when an earlier clone took the disk while it was arriving.
fn take_arriving_disk(source: &Path, dest: &Path) -> Result<bool> {
    use crate::storage::arrival;
    if arrival::is_incomplete(source)? {
        arrival::discard_incomplete(dest)?;
    }
    crate::storage::disk::take_if_arriving(source, dest)
}

/// Wait until the arriving disk at `path` has all its pieces. A VMM holds a drive's request
/// back for a piece that has not come, but a virtio-pmem device is a mapping of the file:
/// the guest would read zeros. `cancel` ends the wait with an error.
fn wait_for_a_mapped_disk(path: &Path, cancel: &tokio_util::sync::CancellationToken) -> Result<()> {
    use crate::storage::arrival::Pieces;
    let Some(pieces) = Pieces::of(path)? else {
        return Ok(());
    };
    let len = std::fs::metadata(path)
        .with_context(|| format!("reading the length of {}", path.display()))?
        .len();
    info!(disk = %path.display(), "waiting for the whole image disk, which the guest maps");
    pieces.wait_for_unless(std::iter::once((0, len)), || cancel.is_cancelled())
}

/// A VM whose disk is still arriving (`crate::storage::arrival`) runs only on a VMM that holds
/// a request back until its pieces are there. Any other would read zeros for them.
fn arriving_disk_needs_a_vmm_that_waits(
    disk: &Path,
    image_disk: Option<&Path>,
    waits: bool,
) -> Result<()> {
    let arriving = crate::storage::arrival::incomplete_disks(disk, image_disk)?;
    for disk in &arriving {
        // A table that is not the disk's says nothing about which of its pieces are there.
        crate::storage::arrival::ensure_own_table(disk, "restore it")?;
    }
    if waits {
        return Ok(());
    }
    if let Some(disk) = arriving.first() {
        bail!(
            "the disk {} is still arriving, and only a Firecracker whose --version says \
             disk-arrival waits for what has not arrived",
            disk.display()
        );
    }
    Ok(())
}

/// Save VM state with complete network configuration
///
/// This function ensures both baseline and clone VMs save identical network data,
/// preventing issues where certain fields (like host_veth) might be missing.
///
/// # Arguments
/// * `state_manager` - State manager for persisting VM state to disk
/// * `vm_state` - Mutable VM state to update
/// * `network_config` - Complete network configuration to save
pub async fn save_vm_state_with_network(
    state_manager: &StateManager,
    vm_state: &mut VmState,
    network_config: &NetworkConfig,
) -> Result<()> {
    // Assign network config directly (typed struct, no serialization needed)
    vm_state.config.network = network_config.clone();

    // Capture fcvm PID (current process, not Firecracker child)
    let fcvm_pid = std::process::id();
    info!("Saving fcvm PID: {}", fcvm_pid);
    vm_state.pid = Some(fcvm_pid);
    // Keep the owner's in-memory state identical to the persisted process identity.
    // StateManager::save_state also records this on its private clone, but snapshot
    // creation later revalidates the long-lived in-memory state against disk.
    vm_state.pid_start_time = crate::utils::process_start_time(fcvm_pid);

    // Mark VM as running and persist to disk
    vm_state.status = VmStatus::Running;
    state_manager
        .save_state(vm_state)
        .await
        .context("persisting VM state to disk")?;

    Ok(())
}

/// Atomically publish that the VM lifecycle is safe for external observers to act on.
///
/// State and PID are written earlier because setup components need them, but an observer
/// must not capture children or deliver a lifecycle signal until the owner has installed
/// every long-lived resource. The identity predicate is evaluated while the state-file
/// update lock is held, so a stale/replaced record is never marked ready.
pub async fn publish_lifecycle_ready(
    state_manager: &StateManager,
    vm_state: &mut VmState,
) -> Result<()> {
    let expected_vm_id = vm_state.vm_id.clone();
    let expected_pid = vm_state
        .pid
        .ok_or_else(|| anyhow::anyhow!("cannot publish lifecycle readiness without a PID"))?;
    let expected_start = vm_state.pid_start_time.ok_or_else(|| {
        anyhow::anyhow!("cannot publish lifecycle readiness without a process start time")
    })?;
    anyhow::ensure!(
        crate::utils::process_start_time(expected_pid) == Some(expected_start),
        "cannot publish lifecycle readiness for stale PID {} start {}",
        expected_pid,
        expected_start
    );

    let ours = {
        let vm_id = expected_vm_id.clone();
        move |state: &VmState| {
            state.vm_id == vm_id
                && state.pid == Some(expected_pid)
                && state.pid_start_time == Some(expected_start)
        }
    };
    let is_ours = ours.clone();
    let updated = state_manager
        .update_state(&expected_vm_id, move |state| {
            if is_ours(state) {
                state.lifecycle_ready = true;
            }
        })
        .await
        .context("publishing VM lifecycle readiness")?
        .context("VM state disappeared before lifecycle readiness could be published")?;
    anyhow::ensure!(
        ours(&updated),
        "VM state identity changed before lifecycle readiness could be published"
    );

    vm_state.lifecycle_ready = true;
    info!(vm_id = %vm_state.vm_id, "VM lifecycle ready");
    Ok(())
}

const LIFECYCLE_SETTING_UP: u8 = 0;
const LIFECYCLE_PUBLISHING: u8 = 1;
const LIFECYCLE_READY: u8 = 2;
const LIFECYCLE_CANCELLED: u8 = 3;

/// Linearizes cancellation against the one transition that publishes lifecycle readiness.
///
/// Signal handlers must call [`LifecycleReadyGate::cancel`] instead of cancelling the
/// token directly. A cancellation that claims the gate while setup is still in progress
/// prevents the state write. If publication claims it first, the owning task awaits that
/// write before it can observe the cancellation and enter cleanup, so cleanup can never
/// race an in-flight readiness write.
#[derive(Clone)]
pub struct LifecycleReadyGate {
    phase: std::sync::Arc<std::sync::atomic::AtomicU8>,
    cancel: tokio_util::sync::CancellationToken,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LifecycleReadyOutcome {
    Published,
    Cancelled,
}

/// The process's shutdown request and the lifecycle gates it cancels.
///
/// One fcvm process can run several lifecycles in turn: `podman run` on a cache
/// hit restores through `snapshot run`, which creates its own gate and signal
/// streams after taking the snapshot's generation lock. A signal that reaches
/// the process between the two only wakes the handlers already installed, so a
/// gate created later has to learn of it from here. Every gate registers at
/// creation, and a request cancels every live gate; a gate created after a
/// request is cancelled at creation. Both happen under one lock, so a gate is
/// either registered before the request and cancelled by it, or created after
/// it and born cancelled. Issue 1162.
pub(crate) struct ShutdownRegistry {
    state: std::sync::Mutex<ShutdownState>,
}

#[derive(Default)]
struct ShutdownState {
    requested: bool,
    gates: Vec<(
        std::sync::Weak<std::sync::atomic::AtomicU8>,
        tokio_util::sync::CancellationToken,
    )>,
}

impl ShutdownRegistry {
    pub(crate) const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(ShutdownState {
                requested: false,
                gates: Vec::new(),
            }),
        }
    }

    /// A new gate, registered with this registry, or cancelled at creation
    /// when shutdown was already requested.
    pub(crate) fn gate(&self) -> LifecycleReadyGate {
        let gate = LifecycleReadyGate::unregistered();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.requested {
            gate.cancel();
        } else {
            state.gates.retain(|(phase, _)| phase.strong_count() > 0);
            state
                .gates
                .push((std::sync::Arc::downgrade(&gate.phase), gate.cancel.clone()));
        }
        gate
    }

    /// Record the request and cancel every live gate.
    pub(crate) fn request_shutdown(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.requested = true;
        for (phase, cancel) in state.gates.drain(..) {
            if let Some(phase) = phase.upgrade() {
                LifecycleReadyGate { phase, cancel }.cancel();
            }
        }
    }
}

static PROCESS_SHUTDOWN: ShutdownRegistry = ShutdownRegistry::new();

/// What a SIGTERM or SIGINT handler calls: cancel every lifecycle gate of this
/// process, including gates created after this call.
pub fn request_process_shutdown() {
    PROCESS_SHUTDOWN.request_shutdown();
}

impl LifecycleReadyGate {
    /// A gate that a shutdown requested of this process cancels, whenever the
    /// request arrives (`ShutdownRegistry`).
    pub fn new() -> Self {
        PROCESS_SHUTDOWN.gate()
    }

    fn unregistered() -> Self {
        Self {
            phase: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(LIFECYCLE_SETTING_UP)),
            cancel: tokio_util::sync::CancellationToken::new(),
        }
    }

    pub fn cancellation_token(&self) -> tokio_util::sync::CancellationToken {
        self.cancel.clone()
    }

    /// Record cancellation before waking code that can begin cleanup.
    pub fn cancel(&self) {
        let _ = self.phase.compare_exchange(
            LIFECYCLE_SETTING_UP,
            LIFECYCLE_CANCELLED,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        );
        self.cancel.cancel();
    }

    /// Claim a terminal, synchronous publication without writing VM readiness state.
    ///
    /// Finite lifecycle commands use this immediately before their final response. A signal
    /// that claims setup first prevents the response; once publication claims the gate, a
    /// later signal cannot turn an already-linearized success into a cancellation race.
    pub fn claim_terminal_publication(&self) -> Result<LifecycleReadyOutcome> {
        match self.phase.compare_exchange(
            LIFECYCLE_SETTING_UP,
            LIFECYCLE_READY,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        ) {
            Ok(_) | Err(LIFECYCLE_READY) => Ok(LifecycleReadyOutcome::Published),
            Err(LIFECYCLE_CANCELLED) => Ok(LifecycleReadyOutcome::Cancelled),
            Err(LIFECYCLE_PUBLISHING) => {
                bail!("lifecycle readiness publication is already in progress")
            }
            Err(phase) => bail!("invalid lifecycle readiness phase {phase}"),
        }
    }

    /// Publish readiness only if cancellation did not claim the setup phase first.
    pub async fn publish(
        &self,
        state_manager: &StateManager,
        vm_state: &mut VmState,
    ) -> Result<LifecycleReadyOutcome> {
        // Test-only when armed; the normal fast path is a single environment lookup.
        // Holding here gives the lifecycle interleave regression an exact boundary
        // between a caller's cancellation precheck and this gate's linearization CAS.
        failpoint::hit_async("lifecycle.before_ready_claim").await;
        match self.phase.compare_exchange(
            LIFECYCLE_SETTING_UP,
            LIFECYCLE_PUBLISHING,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        ) {
            Ok(_) => {}
            Err(LIFECYCLE_CANCELLED) => return Ok(LifecycleReadyOutcome::Cancelled),
            Err(LIFECYCLE_READY) => return Ok(LifecycleReadyOutcome::Published),
            Err(LIFECYCLE_PUBLISHING) => {
                bail!("lifecycle readiness publication is already in progress")
            }
            Err(phase) => bail!("invalid lifecycle readiness phase {phase}"),
        }

        match publish_lifecycle_ready(state_manager, vm_state).await {
            Ok(()) => {
                self.phase
                    .store(LIFECYCLE_READY, std::sync::atomic::Ordering::SeqCst);
                Ok(LifecycleReadyOutcome::Published)
            }
            Err(error) => {
                self.phase
                    .store(LIFECYCLE_CANCELLED, std::sync::atomic::Ordering::SeqCst);
                self.cancel.cancel();
                Err(error)
            }
        }
    }
}

impl Default for LifecycleReadyGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Owned resources for VM cleanup that can be moved into the cleanup call.
pub struct CleanupContext {
    pub vm_id: String,
    pub volume_server_handles: Vec<JoinHandle<()>>,
    /// Each volume's server, for its inode table at snapshot time, one entry per volume.
    /// Dropped during cleanup.
    pub volume_tables: Vec<crate::volume::TableSource>,
    /// The VM's runtime directory (`paths::vm_runtime_dir`): sockets and markers.
    pub data_dir: PathBuf,
    /// The VM's disk directory (`paths::vm_disk_dir`): disks, and the logs the runtime
    /// directory does not hold.
    pub disk_dir: PathBuf,
    pub health_cancel_token: Option<tokio_util::sync::CancellationToken>,
    pub health_monitor_handle: Option<JoinHandle<()>>,
    pub output_listener_handle: Option<JoinHandle<()>>,
    /// `podman prepare` only: the container output writer, stopped and joined after the output
    /// listener and before the logs are copied out.
    pub container_log: Option<super::podman::ContainerLogWriter>,
}

/// Errors observed while tearing down independent VM resources.
///
/// Cleanup must always attempt every resource even when an earlier action fails.  Normal
/// `run` keeps its existing best-effort contract, while `prepare` uses the verified wrapper
/// below and refuses to publish success when this collection is non-empty.
#[derive(Default)]
struct CleanupFailures {
    failures: Vec<String>,
}

impl CleanupFailures {
    /// Log and collect a failed teardown action. `action` is a gerund phrase naming the
    /// resource ("cleaning network"), so it reads as a sentence in both the warning and
    /// the aggregated error.
    fn record<T>(&mut self, action: &str, result: Result<T>) {
        if let Err(error) = result {
            warn!("failed while {action}: {error:#}");
            self.failures.push(format!("{action}: {error:#}"));
        }
    }

    fn into_result(self) -> Result<()> {
        if self.failures.is_empty() {
            Ok(())
        } else {
            bail!("verified VM cleanup failed: {}", self.failures.join("; "))
        }
    }
}

/// How long teardown waits for the health monitor to observe its cancellation before
/// aborting it. Cleanup must then await the abort before tearing down network resources:
/// dropping a live `JoinHandle` detaches its task, which could otherwise keep using the
/// network namespace after cleanup has begun destroying it.
const HEALTH_MONITOR_STOP_BUDGET: std::time::Duration = std::time::Duration::from_millis(100);

/// Stop and reap the exact health-monitor task before resource teardown continues.
///
/// The timeout borrows the handle. If graceful cancellation misses its budget, ownership
/// therefore remains here so the task can be aborted and awaited; moving the handle directly
/// into a `select!` arm would drop and detach it when the timeout arm wins.
async fn stop_health_monitor(mut handle: JoinHandle<()>) {
    match tokio::time::timeout(HEALTH_MONITOR_STOP_BUDGET, &mut handle).await {
        Ok(Ok(())) => debug!("health monitor stopped gracefully"),
        Ok(Err(error)) => {
            warn!(?error, "health monitor task failed while stopping");
        }
        Err(_) => {
            debug!(
                budget_ms = HEALTH_MONITOR_STOP_BUDGET.as_millis(),
                "health monitor didn't stop in time; aborting it"
            );
            handle.abort();
            match handle.await {
                Ok(()) => debug!("health monitor completed while its abort was being delivered"),
                Err(error) if error.is_cancelled() => {
                    debug!("health monitor aborted and reaped");
                }
                Err(error) => {
                    warn!(?error, "health monitor task failed while being aborted");
                }
            }
        }
    }
}

/// Total CPU charged to this process's REAPED children so far (`RUSAGE_CHILDREN`).
///
/// A child's ENTIRE lifetime CPU lands here at the moment it is reaped, not as it runs — so
/// a raw delta across teardown is the VMM's whole-life CPU (measured: 12.3 CPU-seconds for
/// a VM that lived a couple of minutes), NOT the cost of tearing it down. See
/// [`process_cpu`] for the subtraction that turns this into a reclaim figure.
fn reaped_children_cpu() -> std::time::Duration {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage fully initializes the rusage it is given; we only read it on success.
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr()) } != 0 {
        return std::time::Duration::ZERO;
    }
    let usage = unsafe { usage.assume_init() };
    let to_duration = |t: libc::timeval| {
        std::time::Duration::new(t.tv_sec.max(0) as u64, (t.tv_usec.max(0) as u32) * 1000)
    };
    to_duration(usage.ru_utime) + to_duration(usage.ru_stime)
}

/// CPU (`utime + stime`) consumed so far by a LIVE process, from `/proc/<pid>/stat`.
///
/// Sampled just before the SIGKILL, this is what a child had already spent while doing its
/// job. Subtracting it from that child's whole-life CPU (credited to `RUSAGE_CHILDREN` when
/// it is reaped) leaves exactly the CPU it accrued after the signal — i.e. its exit path,
/// which for the VMM is dominated by `exit_mmap()` unmapping the guest's multi-GiB address
/// space. Returns zero if the process is already gone, which biases the reported reclaim
/// UP, never down: this number exists to stop teardown being called free.
///
/// `comm` (field 2) can contain spaces and parentheses, so fields are counted from after
/// the last `") "`; `utime`/`stime` are fields 14/15, i.e. indices 11/12 from there.
fn process_cpu(pid: u32) -> std::time::Duration {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid)) else {
        return std::time::Duration::ZERO;
    };
    let Some(after_comm) = stat.rsplit_once(") ").map(|(_, rest)| rest) else {
        return std::time::Duration::ZERO;
    };
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    let ticks: u64 = [11usize, 12]
        .iter()
        .filter_map(|i| fields.get(*i))
        .filter_map(|f| f.parse::<u64>().ok())
        .sum();
    // SAFETY: sysconf is a pure query with no memory effects.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz <= 0 {
        return std::time::Duration::ZERO;
    }
    std::time::Duration::from_nanos(ticks.saturating_mul(1_000_000_000 / hz as u64))
}

fn verify_process_reaped(label: &str, identity: Option<(u32, u64)>) -> Result<()> {
    let Some((pid, start_time)) = identity else {
        return Ok(());
    };
    anyhow::ensure!(
        crate::utils::process_start_time(pid) != Some(start_time),
        "{} process {} with start time {} is still running after cleanup",
        label,
        pid,
        start_time
    );
    Ok(())
}

/// Tear down every resource a VM owns. Used by both the podman and snapshot commands.
///
/// Ordered to minimize how long the caller is blocked without deferring any of the work:
///
/// 1. **Signal, block on nothing.** SIGKILL the VMM, the namespace holder and the network
///    helper, and cancel/abort the in-process tasks — no `await` in between, so every
///    process is already dying before the first wait. Previously each kill awaited its own
///    exit before the next was even signalled, which serialized ~40ms of VMM address-space
///    reclaim, the holder's exit and ~28ms of pasta teardown that could have overlapped.
/// 2. **Join the waits together**, so the total is the slowest exit rather than their sum.
/// 3. **Network cleanup**, once the processes that were using the namespace are gone. A
///    network whose cleanup they do not hinder (`cleanup_beside_processes`) is cleaned up
///    during step 2, so `processes_us` and `network_us` overlap there.
/// 4. **On-disk reaping — synchronous, always.** State file, NFS exports, Firecracker log,
///    VM data directory.
///
/// Nothing is moved to a background task or a janitor. "Leave nothing on disk" is a
/// correctness contract exactly like "leave no orphaned VM": a deferred sweep would let a
/// crash between here and the sweep strand a state file (whose PID is then reused), a
/// reflinked rootfs, or an `/etc/exports.d` entry that makes every later `exportfs -ra`
/// fail. It measures ~10ms. It is not the problem.
///
/// Emits one `vm teardown complete` record with three DISTINCT numbers, because a fast
/// teardown and a free one are not the same thing:
/// - `caller_blocking_ms` — what the request actually pays, start to finish.
/// - `until_gone_ms` — first SIGKILL until the last resource is released. Below
///   `caller_blocking_ms` only by the pre-signal bookkeeping; that they are near-equal is
///   the point, and is what makes "nothing was deferred" checkable rather than asserted.
/// - `reclaim_cpu_ms` — CPU the VMM and holder accrued AFTER their SIGKILL, i.e. what the
///   kernel spent actually destroying them (mostly `exit_mmap()` on the guest mapping).
///   Overlapping the waits does not shrink it: the box is still burning this either way,
///   which is the whole reason it is reported separately from the wall-clock numbers.
///
/// Plus a per-phase breakdown in MICROseconds (`processes_us`/`network_us`/`disk_us`) —
/// two of those phases are sub-millisecond in bridged mode and would round to a useless 0.
pub async fn cleanup_vm(
    ctx: CleanupContext,
    vm_manager: &mut dyn Hypervisor,
    holder_child: &mut Option<tokio::process::Child>,
    network: &mut dyn NetworkManager,
    state_manager: &StateManager,
) {
    // Normal runs intentionally retain their best-effort teardown contract.  Prepare calls
    // `cleanup_vm_verified` so it can fail closed instead of reporting a durable artifact
    // while host resources remain.
    let _ = cleanup_vm_inner(ctx, vm_manager, holder_child, network, state_manager).await;
}

/// Tear down every VM resource and return an error if any cleanup action failed.
///
/// All actions are attempted before the aggregated error is returned.  This is the cleanup
/// contract used by finite lifecycle operations such as `podman prepare`, where a successful
/// response is also a claim that the disposable source VM has been fully reaped.
pub async fn cleanup_vm_verified(
    ctx: CleanupContext,
    vm_manager: &mut dyn Hypervisor,
    holder_child: &mut Option<tokio::process::Child>,
    network: &mut dyn NetworkManager,
    state_manager: &StateManager,
) -> Result<()> {
    cleanup_vm_inner(ctx, vm_manager, holder_child, network, state_manager).await
}

/// Set (to anything but empty or `0`) to have teardown copy the VM's Firecracker log to
/// `/tmp/fcvm-firecracker-<vm_id>.log`. Unset, no copy is made: one copy per exit is unbounded
/// growth of one flat directory on a host that starts VMs continuously.
pub(crate) const KEEP_FIRECRACKER_LOG_ENV: &str = "FCVM_KEEP_FIRECRACKER_LOG";

fn keep_firecracker_log() -> bool {
    std::env::var(KEEP_FIRECRACKER_LOG_ENV).is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Copy a VM's logs into `dest_dir` as `fcvm-<kind>-<vm_id>.log`: the VMM log at `vmm_log`, where
/// the VMM was told to write it (only when `keep_firecracker`, for debugging snapshot restore
/// failures), and the container output a `podman prepare` kept in `disk_dir`, which it forwards
/// nowhere else. A VMM log that cannot be copied is logged; container output that cannot be
/// copied is an error, because it is lost once the directory is removed.
async fn save_vm_logs(
    vmm_log: Option<&Path>,
    disk_dir: &Path,
    vm_id: &str,
    dest_dir: &Path,
    keep_firecracker: bool,
) -> Result<()> {
    let mut lost = Vec::new();
    let logs = [
        (vmm_log.map(Path::to_path_buf), "firecracker"),
        (
            Some(disk_dir.join(super::podman::CONTAINER_LOG)),
            "container",
        ),
        (
            Some(disk_dir.join(super::podman::CONTAINER_LOG_ROTATED)),
            "container.1",
        ),
    ];
    for (src, kind) in logs {
        if kind == "firecracker" && !keep_firecracker {
            continue;
        }
        let Some(src) = src else {
            continue;
        };
        if !src.exists() {
            continue;
        }
        let dest = saved_log_path(dest_dir, kind, vm_id);
        // The Firecracker log is kept from its end: at FCVM_FIRECRACKER_LOG_LEVEL=Debug a
        // FUSE-over-vsock guest writes gigabytes an hour, and every exit left a copy that size
        // in /tmp (#969). The container output is kept whole: its writer caps it already.
        let keep = (kind == "firecracker").then_some(FIRECRACKER_LOG_KEPT);
        match publish_log(&src, &dest, keep).await {
            Ok(()) => info!(vm_id = %vm_id, log = %dest.display(), "saved {kind} log"),
            Err(e) if kind == "firecracker" => {
                debug!(vm_id = %vm_id, error = %e, "could not save {kind} log")
            }
            Err(e) => lost.push(format!("{}: {e:#}", dest.display())),
        }
    }
    if lost.is_empty() {
        Ok(())
    } else {
        bail!("could not save the container's output: {}", lost.join("; "))
    }
}

/// The most of a VM's Firecracker log teardown copies to /tmp: its last 16 MiB. At the default
/// level a whole log is far below it (the largest of 382 kept on one test host was 129 KiB).
pub(crate) const FIRECRACKER_LOG_KEPT: u64 = 16 << 20;

/// Where the data of `file`, `len` bytes long, starts: after the hole at its start, if it has
/// one. A file that is all hole starts at its end. A filesystem that cannot say
/// (`SEEK_DATA` refused) is read as having none.
fn first_data(file: &tokio::fs::File, len: u64) -> u64 {
    use std::os::fd::AsRawFd;
    // SAFETY: lseek on a descriptor `file` owns, with no pointers.
    let at = unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_DATA) };
    if at >= 0 {
        (at as u64).min(len)
    } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO) {
        len
    } else {
        0
    }
}

/// Where teardown copies a VM's log of `kind` (`firecracker`, `container`, `container.1`).
pub(crate) fn saved_log_path(dest_dir: &Path, kind: &str, vm_id: &str) -> PathBuf {
    dest_dir.join(format!("fcvm-{kind}-{vm_id}.log"))
}

/// Copy a VM's log out of its directory to `dest` (a path in /tmp other users can guess), as a file
/// this process creates: written to a new 0600 file opened create-exclusive beside `dest`, then renamed
/// over it. A rename replaces whatever `dest` is, a symlink included, instead of writing through it,
/// so a symlink planted at the name cannot make fcvm (often root) overwrite the file it points to.
///
/// With `keep`, a `src` longer than that many bytes is copied from its end: from the first whole
/// line in its last `keep` bytes, after a line saying how much was left out. A `src` whose start
/// was dropped while it was written (a hole, as [`crate::firecracker::vm`]'s cap on a log in the
/// runtime directory leaves) is copied from the first whole line after the hole, and a second
/// line says how much was dropped.
pub(crate) async fn publish_log(
    src: &std::path::Path,
    dest: &std::path::Path,
    keep: Option<u64>,
) -> std::io::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("fcvm.log");
    let tmp = dest.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut out = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .await?;
    let copied = async {
        let mut input = tokio::fs::File::open(src).await?;
        let len = input.metadata().await?.len();
        let dropped = first_data(&input, len);
        let cut = keep.map_or(0, |keep| len.saturating_sub(keep)).max(dropped);
        match cut {
            cut if cut > 0 => {
                // The byte before the cut says whether the cut lands inside a line: when it is
                // a newline the kept bytes start with a whole line, and nothing more is skipped.
                input.seek(std::io::SeekFrom::Start(cut - 1)).await?;
                let mut before = [0u8; 1];
                input.read_exact(&mut before).await?;
                let mut input = tokio::io::BufReader::new(input);
                let mut skipped = 0;
                if before[0] != b'\n' {
                    let mut partial = Vec::new();
                    skipped = input.read_until(b'\n', &mut partial).await? as u64;
                }
                let mut note = format!(
                    "fcvm: the first {} of this log's {len} bytes were not kept\n",
                    cut + skipped
                );
                if dropped > 0 {
                    note.push_str(&format!(
                        "fcvm: {dropped} of them were dropped while the VM ran, to hold the log \
                         in the VM's runtime directory to its cap\n"
                    ));
                }
                out.write_all(note.as_bytes()).await?;
                tokio::io::copy(&mut input, &mut out).await?;
            }
            _ => {
                tokio::io::copy(&mut input, &mut out).await?;
            }
        }
        out.flush().await?;
        drop(out);
        tokio::fs::rename(&tmp, dest).await
    }
    .await;
    if copied.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    copied
}

async fn cleanup_vm_inner(
    ctx: CleanupContext,
    vm_manager: &mut dyn Hypervisor,
    holder_child: &mut Option<tokio::process::Child>,
    network: &mut dyn NetworkManager,
    state_manager: &StateManager,
) -> Result<()> {
    let CleanupContext {
        vm_id,
        mut volume_server_handles,
        volume_tables: _,
        data_dir,
        disk_dir,
        health_cancel_token,
        health_monitor_handle,
        mut output_listener_handle,
        container_log,
    } = ctx;
    // Started before the first log line so `caller_blocking_ms` covers everything the
    // caller actually waits for, including our own bookkeeping.
    let cleanup_start = std::time::Instant::now();
    let cpu_before = reaped_children_cpu();
    let mut failures = CleanupFailures::default();
    // Where the VMM was told to write its log: the runtime or the disk directory
    // (`crate::firecracker::firecracker_log`).
    let vmm_log = vm_manager.vmm_log_path().map(Path::to_path_buf);
    info!("cleaning up resources");

    // --- Phase 1: signal everything. No `await` until all signals are out. -------------
    // Sample what the VMM and holder have already spent, so the reclaim figure below is
    // their POST-signal CPU rather than their whole-life CPU (see `process_cpu`).
    let cpu_spent_before_kill = vm_manager.pid().map(process_cpu).unwrap_or_default()
        + holder_child
            .as_ref()
            .and_then(|h| h.id())
            .map(process_cpu)
            .unwrap_or_default();
    let vm_process_identity = vm_manager
        .pid()
        .ok()
        .and_then(|pid| crate::utils::process_start_time(pid).map(|start| (pid, start)));
    let holder_process_identity = holder_child.as_ref().and_then(|holder| {
        holder
            .id()
            .and_then(|pid| crate::utils::process_start_time(pid).map(|start| (pid, start)))
    });

    failpoint::hit_async("teardown.pre_kill").await;
    let kill_start = std::time::Instant::now();
    failures.record("signalling VM process", vm_manager.start_kill());
    if let Some(ref mut holder) = holder_child {
        failures.record(
            "signalling namespace holder process",
            // `record` names the action, so no duplicate `.context` here.
            holder.start_kill().map_err(anyhow::Error::from),
        );
    }
    network.start_kill_processes();

    // In-process tasks: cancel/abort is synchronous, the join happens in phase 2.
    if let Some(ref token) = health_cancel_token {
        token.cancel();
    }
    // A prepare keeps the container's output, so its listener drains the established connection
    // instead of being aborted with the guest's last lines still unread.
    match (container_log.as_ref(), output_listener_handle.as_ref()) {
        (Some(writer), _) => writer.listener_drain.cancel(),
        (None, Some(handle)) => handle.abort(),
        (None, None) => {}
    }
    for handle in &volume_server_handles {
        handle.abort();
    }

    // --- Phase 2: join every wait at once. ---------------------------------------------
    let vmm_reaped = vm_manager.reap();
    let holder_reaped = async {
        if let Some(ref mut holder) = holder_child {
            let pid = holder.id();
            // Reap the zombie left by the SIGKILL above.
            holder
                .wait()
                .await
                .context("waiting for namespace holder process")?;
            if let Some(pid) = pid {
                crate::companion::forget(pid);
                crate::network::netns_agent::forget(pid);
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let health_stopped = async {
        // Unconditional abort-and-reap: dropping a live JoinHandle detaches its
        // task, which could keep using the network namespace after cleanup has
        // begun destroying it — on the fast path as much as the verified one.
        if let Some(handle) = health_monitor_handle {
            stop_health_monitor(handle).await;
        }
        Ok::<(), anyhow::Error>(())
    };
    let listeners_stopped = async {
        let mut errors = Vec::new();
        if let Some(writer) = container_log {
            let listener = output_listener_handle.take();
            if let Err(error) = writer
                .finish_after_listener(listener, super::podman::OUTPUT_DRAIN_BOUND)
                .await
            {
                errors.push(error);
            }
        } else if let Some(handle) = output_listener_handle.take() {
            if let Err(error) = handle.await {
                if !error.is_cancelled() {
                    errors.push(format!("joining output listener: {error}"));
                }
            }
        }
        for handle in volume_server_handles.drain(..) {
            if let Err(error) = handle.await {
                if !error.is_cancelled() {
                    errors.push(format!("joining volume server: {error}"));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            bail!(errors.join("; "))
        }
    };
    let beside = network.cleanup_beside_processes();
    let processes_gone = async {
        let gone = tokio::join!(vmm_reaped, holder_reaped, listeners_stopped);
        (gone, kill_start.elapsed().as_micros())
    };
    // The health monitor enters the namespace, so it has stopped before anything is removed.
    let health_then_network = async {
        let health_stopped = health_stopped.await;
        let network_start = std::time::Instant::now();
        let cleaned = match beside {
            true => Some((network.cleanup().await, network_start.elapsed().as_micros())),
            false => None,
        };
        (health_stopped, cleaned)
    };
    let ((((), holder_reaped, listeners_stopped), processes_us), (health_stopped, cleaned_beside)) =
        tokio::join!(processes_gone, health_then_network);
    failures.record("reaping namespace holder process", holder_reaped);
    failures.record("stopping health monitor", health_stopped);
    failures.record("stopping VM listeners", listeners_stopped);
    let vm_reaped = verify_process_reaped("VM", vm_process_identity);
    let holder_gone = verify_process_reaped("namespace holder", holder_process_identity);
    let processes_reaped = vm_reaped.is_ok() && holder_gone.is_ok();
    failures.record("verifying VM process reap", vm_reaped);
    failures.record("verifying namespace holder process reap", holder_gone);

    // Sampled HERE, before network cleanup reaps pasta, so the delta covers exactly the two
    // processes whose pre-kill CPU we subtracted. Anything reaped later (pasta) would add
    // its whole lifetime and silently inflate the reclaim.
    let reclaim_cpu = reaped_children_cpu()
        .saturating_sub(cpu_before)
        .saturating_sub(cpu_spent_before_kill);

    // --- Phase 3: network teardown, now that nothing is using the namespace. A network that
    // does not mind the exiting processes is gone already. --------------------------------
    let (cleaned, network_us) = match cleaned_beside {
        Some(cleaned) => cleaned,
        None => {
            let network_start = std::time::Instant::now();
            let cleaned = network.cleanup().await;
            (cleaned, network_start.elapsed().as_micros())
        }
    };
    failures.record("cleaning network", cleaned);
    if !processes_reaped {
        // Cleanup may have left the veth to go with the namespace, which such a process holds.
        network.delete_left_link().await;
    }

    // --- Phase 4: on-disk reaping. Synchronous — cleanup_vm does not return until every
    // one of these is done. They are independent of each other, so they run concurrently;
    // the log copy and the directory removal are the one ordered pair (the log lives in
    // the directory), so they share a future.
    let disk_start = std::time::Instant::now();
    // Removing this VM's /etc/exports.d entry (no-op when it had none) belongs on every exit
    // path — podman run, converge teardown, restored clones. A leftover entry for a deleted
    // directory makes every later `exportfs -ra` fail until the self-heal prunes it.
    let exports_removed = super::podman::cleanup_nfs_exports(&vm_id);
    let state_deleted = state_manager.delete_state(&vm_id);
    let data_dir_removed = async {
        // The logs are copied out BEFORE removing the directory they live in.
        let saved = save_vm_logs(
            vmm_log.as_deref(),
            &disk_dir,
            &vm_id,
            std::path::Path::new("/tmp"),
            keep_firecracker_log(),
        )
        .await;

        failpoint::hit_async("teardown.pre_remove_data_dir").await;
        // The runtime directory (sockets, markers) and the disk directory (disks, logs). A
        // clone of this VM's snapshot binds its own directories on a tmpfs of its own
        // namespace, not over these, so nothing waits for a restore (#1311).
        let removed = remove_vm_dirs(&data_dir, &disk_dir)
            .await
            .map(|()| info!(vm_id = %vm_id, "cleaned up VM directories"));
        (saved, removed)
    };
    let (exports_removed, state_deleted, (logs_saved, data_dir_removed)) =
        tokio::join!(exports_removed, state_deleted, data_dir_removed);
    failures.record("removing NFS exports", exports_removed);
    failures.record("deleting state", state_deleted);
    failures.record("saving the container's output", logs_saved);
    failures.record("removing VM data directory", data_dir_removed);
    // Teardown removed what it made. This deletes the VM's owner record; a resource it
    // cannot remove stays recorded for the next sweep (crate::reclaim).
    failures.record(
        "reclaiming the VM's recorded resources",
        crate::reclaim::complete(&vm_id).await,
    );
    // A snapshot generation deleted while this VM's VMM mapped its memory file is queued for
    // the btrfs cleaner only now that the VMM has exited: ask for it to be dropped now rather
    // than with every generation deleted in the next 30 s (#2266). Nothing queued, nothing
    // asked.
    if let Some(store) = data_dir.parent() {
        crate::storage::cleaner::drop_deleted_subvolumes_async(store).await;
    }
    let disk_us = disk_start.elapsed().as_micros();

    info!(
        vm_id = %vm_id,
        caller_blocking_ms = cleanup_start.elapsed().as_millis(),
        until_gone_ms = kill_start.elapsed().as_millis(),
        reclaim_cpu_ms = reclaim_cpu.as_millis(),
        processes_us,
        network_us,
        disk_us,
        "vm teardown complete"
    );

    failures.into_result()
}

/// Memory backend configuration for snapshot restore
pub enum MemoryBackend {
    /// Load memory directly from file (used by podman cache restore).
    /// Firecracker maps the snapshot file MAP_PRIVATE, so clean pages are shared through
    /// the host page cache and guest writes CoW.
    File {
        memory_path: PathBuf,
        /// The snapshot generation's recorded write set (`storage::write_set`), which
        /// Firecracker populates writable before the VM runs, when the file exists.
        write_set: Option<PathBuf>,
        /// The parts of the file that hold only zeros (`SnapshotConfig::free_ranges`).
        free_ranges: Option<Vec<[u64; 2]>>,
    },
    /// Use UFFD server for on-demand page loading (used by snapshot clones).
    /// MISSING faults on anonymous memory, resolved with UFFDIO_COPY: lazy, but every
    /// faulted page becomes a private per-clone copy.
    Uffd { socket_path: PathBuf },
    /// Use the UFFD server in MINOR mode: Firecracker receives a shared memfd from the
    /// server, maps it MAP_PRIVATE, and the server resolves minor faults with
    /// UFFDIO_CONTINUE. Lazy *and* shared — clean pages have exactly one physical copy
    /// across all clones, writes CoW into private memory.
    UffdMinor {
        socket_path: PathBuf,
        prefault: Option<Prefault>,
    },
    /// `Uffd` with a server whose memory arrives while the VM runs (`snapshot run
    /// --memory-from`, `crate::uffd::ArrivingMemory`): the load waits for that server
    /// ([`load_timeout`]), unless `stop` (the command's shutdown request) ends it first
    /// ([`until_stopped`]).
    Arriving {
        socket_path: PathBuf,
        stop: tokio_util::sync::CancellationToken,
    },
    /// A hugetlbfs file that already holds the snapshot's memory
    /// (`crate::storage::hugepage_spares`), handed to Firecracker over `socket_path` and
    /// mapped shared, with no memory server. The load restores 2 MiB pages, so the DMA map of
    /// a passthrough device pins guest memory without faulting it.
    Prefilled {
        socket_path: PathBuf,
        backing: PrefilledBackingFd,
    },
}

/// A prefilled backing's descriptor, kept open for as long as anything holds this.
pub type PrefilledBackingFd = std::sync::Arc<dyn std::os::fd::AsRawFd + Send + Sync>;

/// The greeting Firecracker expects with a prefilled backing's descriptor
/// (ejc3/firecracker `PREFILLED_BACKING_HELLO_V1`).
const PREFILLED_BACKING_HELLO: &[u8] = b"FCVM_PREFILLED_MEMORY";
/// How long the load has to connect for its prefilled backing.
const PREFILLED_ACCEPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Bind `socket_path` and, on a blocking thread, send `backing` with its greeting to the first
/// connection: the snapshot load's. The socket file is removed once the descriptor is sent,
/// and the thread gives up after [`PREFILLED_ACCEPT_TIMEOUT`].
fn serve_prefilled_backing(
    socket_path: &Path,
    backing: PrefilledBackingFd,
) -> Result<tokio::task::JoinHandle<Result<()>>> {
    use vmm_sys_util::sock_ctrl_msg::ScmSocket;
    let _ = std::fs::remove_file(socket_path);
    let listener = std::os::unix::net::UnixListener::bind(socket_path)
        .with_context(|| format!("binding {}", socket_path.display()))?;
    listener.set_nonblocking(true)?;
    let path = socket_path.to_path_buf();
    Ok(tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + PREFILLED_ACCEPT_TIMEOUT;
        let result = loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    break stream
                        .send_with_fd(PREFILLED_BACKING_HELLO, backing.as_raw_fd())
                        .map(|_| ())
                        .map_err(|e| anyhow::anyhow!("sending the prefilled backing: {e}"));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        break Err(anyhow::anyhow!(
                            "the snapshot load did not connect for its prefilled memory within {:?}",
                            PREFILLED_ACCEPT_TIMEOUT
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(e) => break Err(e).context("accepting the snapshot load's connection"),
            }
        };
        let _ = std::fs::remove_file(&path);
        result
    }))
}

/// What decides on the pages under a clone's memory.
#[derive(Clone, Copy, Default)]
struct GuestPages {
    /// KVM tracks the pages the guest writes.
    tracked: bool,
    /// The snapshot's memory is hugetlb pages.
    hugetlb: bool,
    /// The guest has a virtual EL2 (ARM64 NV2).
    nv2: bool,
    /// The snapshot's VM ran on the host's transparent huge pages, and the snapshot records it.
    host_thp: bool,
    /// The guest's memory is an odd number of MiB.
    odd_mib: bool,
}

/// The `huge_pages` a snapshot load asks for, or `None` for the setting the snapshot
/// recorded. A prefilled backing is 2 MiB hugetlbfs pages.
///
/// The copy-mode memory server gives long stretches of the guest's free memory to the kernel
/// (`uffd::handover`), which fills them with 2 MiB pages if the load asks for `Transparent`.
/// A clone whose writes are tracked does not ask, because KVM then maps 4 KiB of them at a
/// time. The server keeps the free memory of a hugetlb and of an NV2 clone, so those do not ask
/// either, and a hugetlb snapshot would lose its pages if they did. Firecracker refuses
/// `Transparent` for a guest with an odd number of MiB.
///
/// A snapshot of a VM that ran on the host's transparent huge pages records `Transparent`, and a
/// load that reused it would advise the memory of a tracked clone too. The load asks for "None"
/// there, so that clone restores as a clone of a 4 KiB VM does.
///
/// Any other load sends no value, because a Firecracker without the field (an upstream one, or
/// an older snapshot's recorded binary) refuses a load that names it. ejc3/firecracker took the
/// field before its version named `drive-overrides`, so a build that names that has it. A clone
/// on another build starts as before, with 4 KiB pages.
fn load_huge_pages(
    backend: &MemoryBackend,
    pages: GuestPages,
    firecracker: FirecrackerVersion,
) -> Option<String> {
    let asked = match backend {
        MemoryBackend::Prefilled { .. } => "2M",
        MemoryBackend::Uffd { .. } | MemoryBackend::Arriving { .. }
            if firecracker.drive_overrides
                && !(pages.tracked || pages.hugetlb || pages.nv2 || pages.odd_mib) =>
        {
            crate::firecracker::TRANSPARENT_HUGE_PAGES
        }
        _ if pages.host_thp => "None",
        _ => return None,
    };
    Some(asked.to_string())
}

/// How long a snapshot load may take before the restore gives the VMM up.
///
/// The load touches guest memory, so with memory that arrives it waits for the pages it touches
/// until the sender sends them. The memory server bounds that wait: it kills the VMM and leaves
/// the reason (no sender connected, the sender fell silent or left) once
/// [`crate::uffd::ArrivingMemory::GIVES_UP_WITHIN`] has passed. With the client's usual 30 s
/// the load ended first and the error named only the timeout (#2726), so that load waits the
/// server's bound on top of the usual time.
///
/// With a list of pages the load also copies up to a quarter of the VM's memory. A slow host must not
/// lose a start to that, so a load that is sent one (`with_list`) has [`Prefault::within`] for it.
fn load_timeout(backend: &MemoryBackend, with_list: bool) -> std::time::Duration {
    let usual = crate::firecracker::api::DEFAULT_REQUEST_TIMEOUT;
    match backend {
        MemoryBackend::Arriving { .. } => crate::uffd::ArrivingMemory::GIVES_UP_WITHIN + usual,
        MemoryBackend::UffdMinor {
            prefault: Some(prefault),
            ..
        } if with_list => usual + prefault.within,
        _ => usual,
    }
}

/// The load, or an error once the command is asked to stop while a load of arriving memory
/// waits, or one that puts a list of pages in. Both can take longer than any other
/// ([`load_timeout`]); a SIGTERM must not wait that out. The error leaves the restore through its
/// failure path, which kills the VMM.
async fn until_stopped<T>(
    load: impl std::future::Future<Output = Result<T>>,
    backend: &MemoryBackend,
) -> Result<T> {
    let stop = match backend {
        MemoryBackend::Arriving { stop, .. } => stop,
        MemoryBackend::UffdMinor {
            prefault: Some(prefault),
            ..
        } => &prefault.stop,
        _ => return load.await,
    };
    tokio::select! {
        loaded = load => loaded,
        () = stop.cancelled() => bail!("stopped while the load waited for the VM's memory"),
    }
}

/// Configuration for restoring a VM from a snapshot
pub struct SnapshotRestoreConfig {
    /// VM state path (vmstate.bin)
    pub vmstate_path: PathBuf,
    /// Memory backend configuration
    pub memory_backend: MemoryBackend,
    /// Source disk for CoW copy
    pub source_disk_path: PathBuf,
    /// Precomputed total extent count of the snapshot's `disk/` files, if recorded.
    pub disk_extents: Option<u64>,
    /// The generation whose disk `source_disk_path` is, when its memory is held: the hold may
    /// have a copy of the disk ready.
    pub ready_disk_of: Option<uuid::Uuid>,
    /// Original VM lineage (from original cache creation), used for disk redirects.
    pub original_vm_id: String,
    /// Exact vsock base path embedded in the source VMM state. When the load
    /// cannot override the vsock path, its parent is redirected to the clone's
    /// vsock target directory before the VMM starts.
    pub source_vsock_socket_path: PathBuf,
    /// The clone's actual host-side listener directory, where its vsock sockets
    /// land (through the load's vsock override, or the mount redirect before
    /// Firecracker 1.16.0). `None` means the clone runtime directory; a custom
    /// `--vsock-dir` lands here so snapshot-cache hits and clones honor the flag
    /// instead of silently ignoring it.
    pub vsock_target_dir: Option<PathBuf>,
    /// Snapshot VM ID for disk path redirect (the VM that was snapshotted)
    /// This is needed because disk paths are patched during cache restore,
    /// so vmstate.bin has a different VM ID for disk than for vsock.
    pub snapshot_vm_id: Option<String>,
    /// Whether this VM uses hugepages
    pub hugepages: bool,
    /// Whether the snapshot's VM had its memory advised for the host's transparent huge pages
    /// (`load_huge_pages`)
    pub host_thp: bool,
    /// The guest's memory in MiB
    pub memory_mib: u32,
    /// Extra disk images to copy from snapshot directory
    pub extra_disks: Vec<crate::storage::snapshot::SnapshotExtraDisk>,
    /// Snapshot directory for extra disk source files
    pub snapshot_dir: Option<PathBuf>,
    /// Run the VM on the snapshot's own disk file (`--take-cached-disk`).
    pub cached_disk: Option<Arc<crate::storage::cached_disk::CachedDisk>>,
    /// The overlay whose pages go into the VM's disks (`crate::storage::overlay`), when the
    /// snapshot's own disks are the ones of the snapshot it was made from.
    pub overlay: Option<PathBuf>,
    /// The Cloud Hypervisor build that wrote the snapshot, as its metadata records it
    /// (`SnapshotMetadata::cloud_hypervisor_version`). A Cloud Hypervisor restore refuses a
    /// snapshot another build wrote; a Firecracker restore does not read it.
    pub cloud_hypervisor_version: Option<String>,
}

/// What Firecracker reports when it cannot read a snapshot's format, from
/// `SnapshotError` in src/vmm/src/snapshot/mod.rs (the same on the pre-v1.17.0 fork
/// and on v1.17.0). A snapshot whose bytes decode reports its version
/// ("Invalid data version: <version>"); one whose layout no longer decodes fails
/// first ("An error occurred during bitcode serialization: <cause>"), which is what
/// v1.17.0 reports for a format 11 snapshot.
const FIRECRACKER_UNREADABLE_SNAPSHOT: [&str; 2] = [
    crate::firecracker::error_text::INVALID_DATA_VERSION,
    crate::firecracker::error_text::STATE_DOES_NOT_DECODE,
];

/// Why a Firecracker restore runs on the binary it runs on.
///
/// A Firecracker that writes a newer snapshot format rejects an older one, so a
/// restore runs on the binary the snapshot recorded. The choice is logged, and a
/// failed snapshot load reports it when the binary is not the recorded one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirecrackerChoice {
    /// `--firecracker-bin`, or the binary a podman cache hit's key names.
    Requested,
    /// The binary the snapshot recorded when it was created.
    Recorded,
    /// The snapshot records no binary, so its kernel profile resolved one.
    NotRecorded,
    /// The recorded binary no longer exists, so the kernel profile resolved one.
    RecordedMissing(PathBuf),
}

impl FirecrackerChoice {
    fn reason(&self) -> &'static str {
        match self {
            Self::Requested => "requested explicitly",
            Self::Recorded => "recorded by the snapshot",
            Self::NotRecorded => "the snapshot records no binary",
            Self::RecordedMissing(_) => "the snapshot's recorded binary no longer exists",
        }
    }

    /// Context for a snapshot load that Firecracker refused because it cannot read
    /// the snapshot's format, on a binary the snapshot did not record.
    fn load_failure_hint(&self, error: &anyhow::Error, firecracker_bin: &Path) -> Option<String> {
        let rendered = format!("{error:#}");
        if !FIRECRACKER_UNREADABLE_SNAPSHOT
            .iter()
            .any(|marker| rendered.contains(marker))
        {
            return None;
        }
        match self {
            Self::Requested | Self::Recorded => None,
            Self::NotRecorded => Some(format!(
                "the snapshot records no Firecracker binary, so it was loaded with {}. It \
                 predates recorded binaries and may have been made by an older Firecracker: \
                 re-create the snapshot, or pass --firecracker-bin with the binary that made it",
                firecracker_bin.display()
            )),
            Self::RecordedMissing(recorded) => Some(format!(
                "the Firecracker binary the snapshot recorded ({}) no longer exists, so it was \
                 loaded with {}: re-create the snapshot, or pass --firecracker-bin with the \
                 binary that made it",
                recorded.display(),
                firecracker_bin.display()
            )),
        }
    }
}

/// Find the Firecracker a restore runs on, log why it was chosen, and record it in
/// the clone's state, so a snapshot of the clone restores on the same binary. Returns
/// the binary and the version it reports.
fn restore_firecracker_bin(
    runtime_config: &RuntimeConfig,
    choice: &FirecrackerChoice,
    vm_state: &mut VmState,
) -> Result<(PathBuf, FirecrackerVersion)> {
    let (firecracker_bin, version) = find_firecracker_with_version(runtime_config)?;
    info!(
        firecracker_bin = %firecracker_bin.display(),
        reason = choice.reason(),
        "restoring on Firecracker"
    );
    vm_state.config.firecracker_bin = Some(firecracker_bin.clone());
    Ok((firecracker_bin, version))
}

/// First Firecracker release whose snapshot load takes `vsock_override`
/// (upstream 3d642c5fd, "allow vsock uds path override on restore").
const VSOCK_OVERRIDE_MIN_FIRECRACKER: (u32, u32, u32) = (1, 16, 0);

/// The vsock UDS a restored clone's Firecracker is told to use, when the binary can
/// take one.
///
/// Without it the vsock device keeps the snapshot's embedded path, which is under the
/// source VM's directory and reaches the clone's sockets only through the mount
/// redirect, which the device resolves again for each guest-initiated connection. With
/// the override the device uses the clone's own path and never depends on the redirect.
/// A 1.16.0 pre-release counts as older, because it can predate the change.
fn snapshot_load_vsock_override(
    firecracker_version: FirecrackerVersion,
    clone_vsock_socket_path: &Path,
) -> Option<crate::firecracker::api::VsockOverride> {
    firecracker_version
        .at_least(VSOCK_OVERRIDE_MIN_FIRECRACKER)
        .then(|| crate::firecracker::api::VsockOverride {
            uds_path: clone_vsock_socket_path.display().to_string(),
        })
}

/// What a restored clone's snapshot load overrides, which decides what its mount
/// namespace has to redirect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadOverrides {
    /// Nothing: disks and vsock both resolve through the redirect.
    None,
    /// The vsock path: the disks resolve through the redirect.
    Vsock,
    /// Every path the vmstate names under the source VMs' directories, so the VMM
    /// needs no mount namespace.
    Everything,
}

/// Refuse to record the disk reads of a clone of a snapshot with the root disk `root`, the disks
/// beside it and the image disk `image` while one of them is still arriving. A disk has one table, and that of the
/// recording would say that a piece is there which has not come. This comes before the clone is
/// made, because a clone takes an arriving disk out of its snapshot.
fn ensure_disk_reads_can_be_recorded(root: &Path, image: Option<&Path>) -> Result<()> {
    let act = "record the disk reads of its VM";
    std::iter::once(root)
        .chain(image)
        .try_for_each(|disk| crate::storage::arrival::ensure_whole(disk, act))?;
    let disks = root.parent().context("a disk path has a directory")?;
    crate::storage::arrival::ensure_all_whole(disks, act)
}

/// Start to record what the clone uses of its disks (`storage::disk_reads`): the root disk and
/// the `--disk-dir` disks in `vm_dir`, and the image disk `image`. That one is shared with
/// every VM of the image, so the clone gets it at a path of its own, a symbolic link, beside
/// which its table lies, and `overrides` gets the entry that names the link.
fn record_the_disk_reads(
    list: &Path,
    vm_dir: &Path,
    extra_disks: &[crate::storage::SnapshotExtraDisk],
    image: Option<&Path>,
    vmstate: &[u8],
    overrides: &mut Vec<crate::firecracker::api::DriveOverride>,
) -> Result<crate::storage::disk_reads::DiskReads> {
    use crate::storage::disk_reads::{DiskReads, RecordedDisk};
    let archived = |name: &str| {
        crate::storage::snapshot::snapshot_disk_dir(Path::new("snapshot"))
            .join(name)
            .display()
            .to_string()
    };
    let mut disks = vec![RecordedDisk {
        name: archived(crate::storage::snapshot::SNAPSHOT_DISK_FILE),
        path: vm_dir.join("rootfs.raw"),
    }];
    disks.extend(extra_disks.iter().map(|disk| RecordedDisk {
        name: archived(&disk.filename),
        path: vm_dir.join(&disk.filename),
    }));
    if let Some(image) = image {
        let drive_id = image_drive_id(vmstate, extra_disks.len())?;
        let link = vm_dir.join(crate::storage::disk_reads::IMAGE_LINK);
        std::os::unix::fs::symlink(image, &link)
            .with_context(|| format!("linking {} to {}", link.display(), image.display()))?;
        overrides.push(crate::firecracker::api::DriveOverride {
            drive_id,
            path_on_host: link.display().to_string(),
        });
        disks.push(RecordedDisk {
            // An archive's first external file is the image disk (`recorded_externals`).
            name: "external/0".to_string(),
            path: link,
        });
    }
    DiskReads::start(list, &disks)
}

/// The drive of the image disk: the one after the `--disk` and `--disk-dir` disks
/// (`configure_vm`). The snapshot's metadata does not list `--disk` disks, and with one of
/// those the number is higher than `extra_disks`, so the vmstate must not name a drive after it.
///
/// Firecracker writes the drives' ids into the vmstate one directly after the other. The same
/// text after a slash is part of a path, such as `/mnt/disk1/fcvm`.
fn image_drive_id(vmstate: &[u8], extra_disks: usize) -> Result<String> {
    let names = |id: &str| {
        let found = |at: usize| vmstate[at..].starts_with(id.as_bytes());
        (0..vmstate.len()).any(|at| found(at) && (at == 0 || vmstate[at - 1] != b'/'))
    };
    let (id, next) = (
        format!("disk{extra_disks}"),
        format!("disk{}", extra_disks + 1),
    );
    anyhow::ensure!(
        names(&id) && !names(&next),
        "the snapshot does not say which drive its image disk is (a VM with --disk disks), so \
         its disk reads cannot be recorded"
    );
    Ok(id)
}

/// The drives a restored clone's load opens from the clone's own files, when the binary
/// takes `drive_overrides`, the load also overrides the vsock path, and the vmstate names
/// nothing under the source VMs' directories (`source_dirs`) but those drives and the
/// vsock socket. Otherwise None, and the VMM keeps reaching those paths through its
/// mount namespace.
///
/// The check is on the vmstate's bytes because a path the snapshot metadata does not list
/// (a drive added outside fcvm, or metadata that disagrees with the vmstate) would
/// otherwise be opened at the source VM's own file, the #608 corruption.
fn snapshot_load_drive_overrides(
    firecracker_version: FirecrackerVersion,
    vsock_overridden: bool,
    vmstate: &[u8],
    source_dirs: &[PathBuf],
    source_vsock_socket_path: &Path,
    extra_disks: &[crate::storage::SnapshotExtraDisk],
    clone_disk_dir: &Path,
) -> Option<Vec<crate::firecracker::api::DriveOverride>> {
    use std::os::unix::ffi::OsStrExt;
    if !firecracker_version.drive_overrides || !vsock_overridden {
        return None;
    }
    let mut known: Vec<PathBuf> = vec![source_vsock_socket_path.to_path_buf()];
    for dir in source_dirs {
        let disks = dir.join("disks");
        known.push(disks.join("rootfs.raw"));
        known.extend(extra_disks.iter().map(|disk| disks.join(&disk.filename)));
    }
    for dir in source_dirs {
        let mut prefix = dir.as_os_str().as_bytes().to_vec();
        prefix.push(b'/');
        // The serialized form gives no reliable end to a path, so each occurrence of the
        // prefix has to start with a known path, and no known path may account for two
        // occurrences: an unlisted path that merely starts with a known one is then a
        // second occurrence of it. fcvm writes each of these paths into a VM's state once.
        let mut used = vec![false; known.len()];
        let unknown = vmstate
            .windows(prefix.len())
            .enumerate()
            .filter(|(_, window)| *window == prefix.as_slice())
            .any(|(at, _)| {
                match known
                    .iter()
                    .position(|path| vmstate[at..].starts_with(path.as_os_str().as_bytes()))
                {
                    Some(index) if !used[index] => {
                        used[index] = true;
                        false
                    }
                    _ => true,
                }
            });
        if unknown {
            info!(
                source_dir = %dir.display(),
                "the vmstate names a path under a source VM directory that no override \
                 covers; the clone keeps its mount namespace"
            );
            return None;
        }
    }
    let mut overrides = vec![crate::firecracker::api::DriveOverride {
        drive_id: "rootfs".to_string(),
        path_on_host: clone_disk_dir.join("rootfs.raw").display().to_string(),
    }];
    overrides.extend(
        extra_disks
            .iter()
            .map(|disk| crate::firecracker::api::DriveOverride {
                drive_id: disk.drive_id.clone(),
                path_on_host: clone_disk_dir.join(&disk.filename).display().to_string(),
            }),
    );
    Some(overrides)
}

/// The ids of the VMs a restore's snapshot names its disks under: the VM the snapshot
/// lineage started from, and the VM the snapshot was taken of when that is another one.
fn source_vm_ids<'a>(original_vm_id: &'a str, snapshot_vm_id: Option<&'a str>) -> Vec<&'a str> {
    let mut ids = vec![original_vm_id];
    if let Some(snapshot_vm_id) = snapshot_vm_id {
        if snapshot_vm_id != original_vm_id {
            ids.push(snapshot_vm_id);
        }
    }
    ids
}

/// The source VMs' runtime directories as the snapshot recorded them: each directory `D`
/// named by one of `ids`, inside this host's `vm-disks`, for which a disk path the snapshot
/// names is under `D/disks/`. What the snapshot recorded is what the VMM will open, so these
/// are the directories to check (#608) and to redirect, whatever layout the build that made
/// the snapshot used (`vm-disks/<id>`, or `vm-disks/<bucket>/<id>`).
///
/// A directory outside `vm-disks` of this data directory is not taken (a snapshot made under
/// another data directory, #638), nor one named by another VM's id (a sibling's disk, #608):
/// the coverage check then refuses the restore.
fn recorded_source_dirs<'p>(
    disk_paths: impl IntoIterator<Item = &'p Path>,
    ids: &[&str],
) -> Vec<PathBuf> {
    let vm_disks = paths::vm_disks_dir();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for path in disk_paths {
        let dir = path.ancestors().skip(1).find(|dir| {
            dir.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| ids.contains(&name))
        });
        let Some(dir) = dir else {
            continue;
        };
        let under_disks = path.starts_with(dir.join("disks"));
        if under_disks
            && dir.starts_with(&vm_disks)
            && dir != vm_disks
            && !dirs.iter().any(|d| d == dir)
        {
            dirs.push(dir.to_path_buf());
        }
    }
    dirs
}

/// The disk paths inside this host's `vm-disks` that a VMM state names, as far as
/// `recorded_source_dirs` needs them: for each occurrence of `<data_dir>/vm-disks/` followed
/// by `<id>/disks/` or by one directory and `<id>/disks/`, for an id of `ids`, the path up
/// to and including `disks/`. The serialized state gives no reliable end to a string, so the
/// path is matched by its known parts and never read to an end; the data directory's own
/// bytes are matched exactly.
fn vmstate_vm_disks_paths(bytes: &[u8], ids: &[&str]) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let vm_disks = paths::vm_disks_dir();
    let mut prefix = vm_disks.as_os_str().as_bytes().to_vec();
    prefix.push(b'/');
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = bytes[from..]
        .windows(prefix.len())
        .position(|window| window == prefix.as_slice())
    {
        let rest = &bytes[from + at + prefix.len()..];
        for id in ids {
            let mut tail = id.as_bytes().to_vec();
            tail.extend_from_slice(b"/disks/");
            if rest.starts_with(&tail) {
                found.push(vm_disks.join(id).join("disks/"));
                continue;
            }
            // One directory between vm-disks and the id: a bucket, short and plain.
            let Some(slash) = rest.iter().take(64).position(|byte| *byte == b'/') else {
                continue;
            };
            let segment = &rest[..slash];
            let plain =
                !segment.is_empty() && segment.iter().all(|b| b.is_ascii_graphic() && *b != b'/');
            if plain && rest[slash + 1..].starts_with(&tail) {
                found.push(
                    vm_disks
                        .join(std::ffi::OsStr::from_bytes(segment))
                        .join(id)
                        .join("disks/"),
                );
            }
        }
        from += at + prefix.len();
    }
    found
}

/// The vsock base path a restored VMM's state names, which a snapshot of the clone
/// embeds: the clone's own path when the load overrode it, else the ancestor's.
fn restored_vsock_source_path(
    vsock_override: Option<&crate::firecracker::api::VsockOverride>,
    snapshot_source: &Path,
) -> PathBuf {
    vsock_override
        .map(|vsock| PathBuf::from(&vsock.uds_path))
        .unwrap_or_else(|| snapshot_source.to_path_buf())
}

/// What a failed `PATCH /balloon` on a restored VM is reported as. Every failure
/// says what was being done. A 400 also says what Firecracker refuses and how to
/// run without the restore; a timeout or a dead VMM is neither of those causes.
fn balloon_target_failure(error: anyhow::Error, target_mib: u32) -> anyhow::Error {
    let doing = format!("setting the balloon target to {target_mib} MiB on the restored VM");
    if firecracker_refused(&error) {
        error.context(format!(
            "{doing} ({BALLOON_TARGET_REFUSALS}; --no-snapshot cold-boots at the target \
             instead of restoring)"
        ))
    } else {
        error.context(doing)
    }
}

/// Check that the guest of a VM cold-booted with `--free-page-reporting` brought
/// its balloon device up.
///
/// With the switch on, Firecracker gives the device one more queue, for the guest's
/// reports. A guest that does not accept the feature never sets that queue up, and
/// Firecracker then does not activate the device at all: the VM has a balloon that
/// takes no target, where the same guest without the switch has a working one. A
/// snapshot of that VM hands the dead device to every run restored from it, so
/// `podman run` makes this check before it takes one, and every memory snapshot
/// repeats the test with the VM paused (`snapshot_balloon_device`). The caller
/// runs this one once the guest's agent is up, because the guest's kernel has
/// probed its devices by then.
///
/// The test is `reporting_balloon_must_be_active`: a device its statistics show
/// to be active is sent nothing, and any other is sent the target it already has,
/// which Firecracker refuses for a device that is not active. This function holds
/// the per-VM snapshot lock from its read of the target to that PATCH. `fcvm
/// balloon` takes that lock to set a target, so the check cannot put back a target
/// another process has just changed.
pub(crate) async fn require_active_balloon(
    client: &crate::firecracker::FirecrackerClient,
    vm_runtime_dir: &Path,
) -> Result<()> {
    let _snapshot_lock = acquire_vm_snapshot_lock(vm_runtime_dir).await?;
    let device = client
        .balloon_device()
        .await
        .context("reading the VM's balloon device to check that the guest brought it up")?
        .context("the VM was booted with --free-page-reporting and has no balloon device")?;
    reporting_balloon_must_be_active(client, &device).await
}

/// Test that the guest activated a balloon device that has free page reporting,
/// sending the guest as little as that takes.
///
/// One `GET /balloon/statistics`, which answers for an active and an inactive
/// device alike, shows an active device in two ways. A balloon that holds memory
/// was inflated by the guest's driver: the Linux driver writes a size above 0 only
/// after an inflate the device answered. And a reply with the guest's memory
/// counters comes from a device that served its statistics queue: Firecracker
/// fills them only from the queue of an active device. fcvm attaches every balloon
/// with statistics every second, so an active device has the counters about a
/// second after its guest's driver came up, and keeps them through a snapshot.
/// Such a device is sent nothing, so the check leaves a running guest's balloon as
/// it is, including one the guest deflated when it ran out of memory.
///
/// A device that shows neither is sent the target it already has, and Firecracker
/// refuses that `PATCH /balloon` for a device that is not active. An accepted
/// PATCH makes the guest's driver move its balloon to the target. It can reach an
/// active device only in the first second after its driver came up, before its
/// first statistics, when the balloon is on its way to the target anyway.
///
/// The caller holds the per-VM snapshot lock, which `fcvm balloon` takes to set a
/// target, so the target sent is still the one read.
async fn reporting_balloon_must_be_active(
    client: &crate::firecracker::FirecrackerClient,
    device: &crate::firecracker::BalloonDevice,
) -> Result<()> {
    let stats = client.balloon_stats().await.context(
        "reading the size of the VM's balloon to check that the guest brought the device up",
    )?;
    if stats.actual_mib > 0 || stats.total_memory.is_some() {
        return Ok(());
    }
    client
        .patch_balloon(crate::firecracker::api::BalloonUpdate {
            amount_mib: device.target_mib,
        })
        .await
        .map_err(inactive_balloon_failure)
}

/// What a failed check of the guest's balloon device is reported as. Every failure
/// says what was being checked and for which flag. A 400 is Firecracker saying the
/// device is not active, and gets the known causes. A timeout or a dead VMM is
/// none of them.
fn inactive_balloon_failure(error: anyhow::Error) -> anyhow::Error {
    let doing = "checking that the guest brought up the balloon device it was given with \
                 --free-page-reporting";
    if firecracker_refused(&error) {
        error.context(format!(
            "{doing}: it did not, so the VM has no working balloon, and no snapshot of it is \
             taken. A guest does not accept free page reporting when it boots with \
             init_on_free=1 or with page poisoning (page_poison=1), set in the kernel \
             profile's boot_args or in FCVM_BOOT_ARGS, or when its virtio balloon driver has \
             no free page reporting, and Firecracker then leaves the whole device inactive. A \
             kernel with no virtio balloon driver leaves it inactive with or without the \
             flag. Remove the cause, or run without --free-page-reporting"
        ))
    } else {
        error.context(doing)
    }
}

/// The balloon device a memory snapshot records, read from the VMM with the VM
/// paused: its target and its free page reporting switch from one
/// `GET /vm/config`, or None for a VM with no device.
///
/// A device with free page reporting is then tested for a guest that never
/// activated it (`reporting_balloon_must_be_active`; `require_active_balloon` says
/// how a guest leaves it so). A snapshot of such a VM would hand the inactive
/// device to every run restored from it. The refusal is returned as the error of
/// `inactive_balloon_failure`, and the caller takes no snapshot. `podman run`
/// makes the same test earlier, to fail the run. This one covers every creator of
/// a memory snapshot and every boot, the ones no run checked included. The caller
/// holds the per-VM snapshot lock, which the test needs.
async fn snapshot_balloon_device(
    client: &crate::firecracker::FirecrackerClient,
) -> Result<Option<crate::firecracker::BalloonDevice>> {
    let device = client
        .balloon_device()
        .await
        .context("reading the VM's balloon device for the snapshot")?;
    if let Some(device) = device.filter(|device| device.free_page_reporting) {
        reporting_balloon_must_be_active(client, &device).await?;
    }
    Ok(device)
}

/// What Firecracker answers 400 to when it is asked to set a balloon target.
pub(crate) const BALLOON_TARGET_REFUSALS: &str =
    "Firecracker refuses a target for a device the guest never activated, as with a kernel \
     that has no virtio balloon driver or a guest that did not accept --free-page-reporting, \
     for a VM with no balloon device, and above the guest's memory";

/// Whether `error` is Firecracker answering 400: it understood the request and
/// refused it. A timeout, a dead VMM and any other status are not that.
pub(crate) fn firecracker_refused(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::firecracker::api::ApiRefusal>()
        .is_some_and(|refusal| refusal.is_bad_request())
}

/// The state of the VM a command names with `--pid` or `--name`.
pub async fn load_vm_state(
    state_manager: &StateManager,
    pid: Option<u32>,
    name: Option<&str>,
) -> Result<VmState> {
    if let Some(pid) = pid {
        state_manager
            .load_state_by_pid(pid)
            .await
            .with_context(|| format!("No VM found with PID {}", pid))
    } else if let Some(name) = name {
        state_manager
            .load_state_by_name(name)
            .await
            .with_context(|| format!("No VM found with name '{}'", name))
    } else {
        bail!("Either --pid or name is required");
    }
}

/// Parameters for snapshot restore, grouping the many read-only inputs.
pub struct RestoreParams<'a> {
    /// From the restore's [`crate::confine::resolve`]; the VMM is spawned under it.
    pub decision: crate::confine::Decision,
    pub vm_id: &'a str,
    pub vm_name: &'a str,
    /// The clone's runtime directory (`paths::vm_runtime_dir`): its sockets.
    pub data_dir: &'a Path,
    /// The clone's disk directory (`paths::vm_disk_dir`): its disks and log.
    pub disk_dir: &'a Path,
    pub socket_path: &'a Path,
    pub runtime_config: &'a RuntimeConfig,
    pub restore_config: &'a SnapshotRestoreConfig,
    pub network_config: &'a NetworkConfig,
    /// Restore generation already published by the caller's vsock listener
    /// before VMM resume. Firecracker mirrors this exact value into MMDS after
    /// resume so switching back to its normal transport cannot trigger a
    /// duplicate restore.
    pub restore_epoch: &'a str,
    /// For routed mode clones: the unique per-clone IPv6 that fc-agent should
    /// configure on eth0, replacing the snapshot's shared guest IPv6.
    pub clone_ipv6: Option<String>,
    /// Enable KVM dirty page tracking (needed for subsequent diff snapshots
    /// from this VM). File-backed restore memory is mmap'd MAP_PRIVATE either
    /// way, so clones share clean pages through the host page cache in BOTH
    /// modes — sharing is bounded by the guest's write footprint, and tracking
    /// showed no material PSS erosion when measured (#632: 3x 1GiB clones
    /// ≈ 230MiB total PSS, ON vs OFF within 1MiB). Disabled for hugepage VMs
    /// (KVM would split 2MB TLB entries to 4K).
    pub track_dirty_pages: bool,
    /// Why `runtime_config` names the Firecracker binary it names.
    pub firecracker_choice: FirecrackerChoice,
    /// Balloon target this run asked for, in MiB. A snapshot key says whether a
    /// balloon device exists and not its target, so the loaded VM holds the target
    /// of the run that made the snapshot. Some sets this one before the guest
    /// resumes. None (a plain `snapshot run`) leaves the device as it was saved.
    pub balloon_target_mib: Option<u32>,
    /// Host PCI devices (canonical SSSS:BB:DD.F) the snapshot load attaches to the
    /// paused VM before it resumes. Empty for a VM without passthrough devices.
    pub gpus: &'a [String],
    /// Leave the guest's wall clock as the snapshot has it, mirrored into MMDS.
    pub hold_wall_clock: bool,
    /// The restoring host's identity, mirrored into MMDS with the restore epoch.
    pub identity: &'a RestoreIdentity,
    /// The guest's resolvers when they were not known yet as `identity` was made.
    pub late_dns: Option<LateGuestDns>,
    /// For a raw guest (no fc-agent): where the restore puts the clone's namespace helper
    /// (`commands::vm::NsHelper`: its rdp.sock relay and clock line), which it starts in the
    /// clone's namespace once the namespace has its address and before the guest resumes.
    /// The slot holds it whether or not the restore then fails, and the caller stops it. None
    /// for a Linux guest, whose fc-agent takes its generation and clock from the restore
    /// epoch. Cloud Hypervisor only.
    pub raw_ns_helper: Option<&'a mut Option<crate::commands::vm::NsHelper>>,
    /// The file that gets what the VM uses of its disks (`storage::disk_reads`).
    pub record_disk_reads: Option<&'a Path>,
}

/// What a restored guest takes from the host that restores it, not the one that
/// prepared the snapshot. fc-agent applies it before the restore hook runs
/// (fc-agent `restore::handle_clone_restore`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreIdentity {
    /// The host identity IPv6 the guest holds on lo (`snapshot run --host-ipv6`, or a
    /// `podman run`'s `--env HOST_IPV6`). None removes the address the guest holds.
    pub host_ipv6: Option<std::net::Ipv6Addr>,
    /// The resolvers a boot on this host would give the guest. None leaves the
    /// guest's resolv.conf as it is.
    pub dns: Option<crate::commands::podman::GuestDns>,
    /// The proxies this run gives the guest, or none. Always applied: the snapshot
    /// records no proxy, and a guest restored without one must not keep the proxy of
    /// the run that made the snapshot.
    pub proxy: GuestProxy,
    /// Whether the guest has an IPv6 default route via its gateway: this namespace's
    /// mode, which a boot gives as `ipv6=...` with or without `|local`
    /// (`ipv6_default_route`). None, for a guest without IPv6, keeps the snapshot's.
    pub ipv6_default_route: Option<bool>,
}

/// The IPv6 mode a restore gives the guest, from the restoring namespace: a default
/// route via the gateway when it reaches beyond it, none when the gateway is all it
/// reaches (a rootless namespace on a host without global IPv6). The boot fixed the
/// mode of the host that made the snapshot, which a later host need not share
/// (#2549). None for a network without guest IPv6.
pub fn ipv6_default_route(network_config: &NetworkConfig) -> Option<bool> {
    network_config
        .guest_ipv6
        .as_ref()
        .map(|_| !network_config.guest_ipv6_local_only)
}

/// The proxy settings a guest is given (`vm_config::guest_proxy`), at boot in the boot
/// plan and at every restore in the restore document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuestProxy {
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub no_proxy: Option<String>,
}

/// The restore document's key for the guest's resolvers, and what it holds.
pub const GUEST_DNS_KEY: &str = "dns";

pub fn guest_dns_field(dns: &crate::commands::podman::GuestDns) -> serde_json::Value {
    serde_json::json!({ "servers": dns.servers, "search": dns.search })
}

/// A restored guest's resolvers while the host's name servers are still being asked which of
/// them answer. What reads the restore document waits for them, and the restore does not.
pub type LateGuestDns = futures_util::future::Shared<
    futures_util::future::BoxFuture<'static, Option<crate::commands::podman::GuestDns>>,
>;

/// The restore document's key that says this host takes fc-agent's `agent` stream;
/// fc-agent's `LatestMetadata::agent_log`.
pub const RESTORE_AGENT_LOG_KEY: &str = "agent-log";

impl RestoreIdentity {
    /// Add this identity to a restore document. "host-ipv6" is always written, null
    /// when there is none, because the guest sets its address to exactly this.
    pub fn write_into(&self, document: &mut serde_json::Value) {
        document["host-ipv6"] = match self.host_ipv6 {
            Some(address) => serde_json::Value::String(address.to_string()),
            None => serde_json::Value::Null,
        };
        if let Some(ref dns) = self.dns {
            document[GUEST_DNS_KEY] = guest_dns_field(dns);
        }
        document["proxy"] = serde_json::json!({
            "http_proxy": self.proxy.http_proxy,
            "https_proxy": self.proxy.https_proxy,
            "no_proxy": self.proxy.no_proxy,
        });
        if let Some(default_route) = self.ipv6_default_route {
            document["ipv6-default-route"] = serde_json::Value::Bool(default_route);
        }
        // This fcvm's output listener takes fc-agent's own lines (the `agent` stream) and
        // logs them (`run_output_listener`). fc-agent sends a restore's progress lines
        // there only when the document says so; without it, as from an fcvm older than
        // the stream, it writes them to the serial console (fc-agent
        // `console::release_source_snapshot_hold`).
        document[RESTORE_AGENT_LOG_KEY] = serde_json::Value::Bool(true);
    }
}

/// The version of what a boot-plan document says to a restored fc-agent ([`RestoreDocument`];
/// fc-agent's `LatestMetadata`). See [`crate::guest_protocols`] for when to raise it.
pub const RESTORE_DOCUMENT_VERSION: u32 = 1;

/// The restore document's key for `NetworkConfig::guest_tcp_direct`. It is not a field of
/// [`RestoreDocument`], which is made before the restore's network has decided it. A guest
/// that does not know the key, and a document without it, keep the guest's redirect.
pub const GUEST_TCP_DIRECT_KEY: &str = "guest-tcp-direct";

/// What the host tells a restored guest over the boot-plan port. The listener adds the host's
/// clock and [`GUEST_TCP_DIRECT_KEY`] when the guest connects.
pub struct RestoreDocument<'a> {
    /// New for every restore: the guest does its restore work once per epoch.
    pub epoch: &'a str,
    /// Routed clones: the IPv6 that replaces the snapshot's shared guest IPv6.
    pub clone_ipv6: Option<&'a str>,
    /// The MTU the guest sets on eth0 before egress opens: this namespace's. Sent on every
    /// restore, so a clone takes its own namespace's value whatever eth0 had in the snapshot.
    pub guest_mtu: Option<u32>,
    /// Whether guest TCP to the gateway goes through the egress proxy: this namespace's
    /// stack's answer, so a snapshot made under one rootless stack restores under the other
    /// (fc-agent `proxy::route_gateway`).
    pub gateway_through_egress_proxy: Option<bool>,
    /// The command the guest runs in the container before this clone is published
    /// (`--on-restore`, recorded in the snapshot's metadata). Carried here, per restore, so
    /// it is no part of the snapshot's cache key.
    pub restore_hook: Option<&'a str>,
    /// The GPUs the snapshot load attaches. The guest kernel is not told of them, so fc-agent
    /// rescans PCI, loads the driver and writes the CDI spec before it acknowledges this
    /// restore (fc-agent `gpu::attach`).
    pub gpus: &'a [String],
    pub gpus_host_scrubbed: bool,
    /// Every GPU was seen to have been reset since its last VM (`gpu::reset`), so the guest may
    /// take the GPU's own word that its memory is cleared.
    pub gpus_reset_confirmed: bool,
    /// Always sent: the snapshot's guest runs in whatever mode its source had, and a clone
    /// that asked for none gets the kernel's own back.
    pub transparent_hugepage: &'a str,
    /// The guest leaves its wall clock as the snapshot has it and runs no chronyd
    /// (`--hold-wall-clock`).
    pub hold_wall_clock: bool,
    pub identity: &'a RestoreIdentity,
}

impl RestoreDocument<'_> {
    pub fn to_json(&self) -> serde_json::Value {
        let mut document = serde_json::json!({
            "restore-epoch": self.epoch,
            "transparent-hugepage": self.transparent_hugepage,
        });
        if let Some(address) = self.clone_ipv6 {
            document["clone-ipv6"] = serde_json::json!(address);
        }
        if let Some(mtu) = self.guest_mtu {
            document["guest-mtu"] = serde_json::json!(mtu);
        }
        if let Some(through_proxy) = self.gateway_through_egress_proxy {
            document["gateway-through-egress-proxy"] = serde_json::json!(through_proxy);
        }
        if let Some(hook) = self.restore_hook {
            document["restore-hook"] = serde_json::json!(hook);
        }
        if !self.gpus.is_empty() {
            document["gpus"] = serde_json::json!(self.gpus);
            if self.gpus_host_scrubbed {
                document["gpus-host-scrubbed"] = serde_json::json!(true);
            }
            if self.gpus_reset_confirmed {
                document["gpus-reset-confirmed"] = serde_json::json!(true);
            }
        }
        if self.hold_wall_clock {
            document["hold-wall-clock"] = serde_json::json!(true);
        }
        self.identity.write_into(&mut document);
        document
    }
}

/// Diagnostic helper (#608): the `vm-disks/<id>` directory ids whose **rootfs** path is
/// embedded in a Firecracker `vmstate.bin`.
///
/// Firecracker serializes each drive's `path_on_host` as a plain UTF-8 string, so we can
/// read which rootfs path `LoadSnapshot` will open. Anchored to the `…/disks/rootfs.raw`
/// suffix so an external `--disk` that merely lives under a vm-disks dir is not matched.
/// Best-effort: an unreadable file or no matches yields an empty vec. Used log-only at
/// restore to detect (and make diagnosable) any case where the embedded rootfs dir is not
/// covered by `baseline_dirs` — empirically that never happens (CreateSnapshot serializes
/// the patched creator path, always in baseline_dirs), but this turns the rare observed
/// failure into evidence instead of a guess.
fn rootfs_disk_vm_ids_in_bytes(bytes: &[u8]) -> Vec<String> {
    const PREFIX: &[u8] = b"/vm-disks/";
    const SUFFIX: &[u8] = b"/disks/rootfs.raw";

    let mut ids: Vec<String> = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = bytes[search_from..]
        .windows(PREFIX.len())
        .position(|w| w == PREFIX)
    {
        let mut id_start = search_from + rel + PREFIX.len();
        // `vm-disks/<bucket>/<id>` (paths::vm_disk_dir), or `vm-disks/<id>` from builds
        // before the buckets.
        let bucket = bytes.get(id_start..id_start + 3);
        if bucket.is_some_and(|b| {
            b[2] == b'/' && std::str::from_utf8(&b[..2]).is_ok_and(paths::is_vm_bucket)
        }) {
            id_start += 3;
        }
        let mut id_end = id_start;
        while id_end < bytes.len() {
            let c = bytes[id_end];
            if c == b'/' {
                break;
            }
            if !(c.is_ascii_alphanumeric() || c == b'-') {
                id_end = id_start;
                break;
            }
            id_end += 1;
        }
        if id_end > id_start && bytes[id_end..].starts_with(SUFFIX) {
            if let Ok(id) = std::str::from_utf8(&bytes[id_start..id_end]) {
                if !ids.iter().any(|e| e == id) {
                    ids.push(id.to_string());
                }
            }
        }
        search_from = id_start.max(search_from + rel + 1);
    }
    ids
}

/// Whether `needle` (an absolute path) appears verbatim in the vmstate bytes.
fn vmstate_contains_path(bytes: &[u8], needle: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let needle = needle.as_os_str().as_bytes();
    if needle.is_empty() || needle.len() > bytes.len() {
        return false;
    }
    bytes.windows(needle.len()).any(|w| w == needle)
}

/// Refuse a restore whose metadata does not name the exact vsock path embedded
/// in Firecracker's vmstate. Redirecting a guessed/default directory would make
/// a custom `--vsock-dir` clone bind the source socket or fail with EADDRINUSE.
fn assert_vmstate_vsock_source_matches(vmstate_path: &Path, source_path: &Path) -> Result<()> {
    let bytes = std::fs::read(vmstate_path)
        .with_context(|| format!("reading vmstate vsock source: {}", vmstate_path.display()))?;
    anyhow::ensure!(
        vmstate_contains_path(&bytes, source_path),
        "refusing to restore: vmstate.bin does not contain recorded source vsock path {}; delete and recreate the snapshot",
        source_path.display()
    );
    Ok(())
}

/// Build the ordered `(mountpoint, source)` bind pairs that isolate a clone.
///
/// Every source disk directory the vmstate references is redirected to the clone's disk
/// directory (`clone_dir`). The source vsock directory is the parent of the socket path
/// the snapshot recorded (`source_vsock_socket_path`), never one derived from the source
/// VM's id: a snapshot made before the runtime directories moved to tmpfs records it in
/// the source's disk directory, a later one in the source's runtime directory, and a
/// `--vsock-dir` source wherever that named. It is redirected to `vsock_target_dir`, the
/// clone's runtime directory by default or a caller-owned `--vsock-dir`. When the source
/// colocated its vsock with its disks and the clone wants a different vsock target, which
/// is every snapshot made before the move, the pair list splits at the existing `disks/`
/// directory boundary: the whole source dir goes to the vsock target first, then the
/// clone's `disks/` is bound back on top (order matters: the second mountpoint resolves
/// inside the first mount).
///
/// `vsock_redirected` is false when the snapshot load overrides the vsock path
/// (Firecracker 1.16.0 and later): the source vsock directory then gets no pair, and
/// its layout is not checked, because nothing resolves through it.
fn build_clone_mount_redirects(
    disk_dirs: &[PathBuf],
    source_vsock_socket_path: &Path,
    clone_dir: &Path,
    vsock_target_dir: &Path,
    vsock_redirected: bool,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    if !vsock_redirected {
        return Ok(disk_dirs
            .iter()
            .map(|dir| (dir.clone(), clone_dir.to_path_buf()))
            .collect());
    }
    let source_vsock_dir = source_vsock_socket_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("source vsock path has no parent"))?
        .to_path_buf();
    // Reject aliased layouts outright — snapshot metadata is an on-disk
    // artifact, so the restore must not trust it to be well-formed. A source
    // vsock dir nested INSIDE a disk dir would be appended after it and its
    // bind would shadow the clone's disks (mounts apply in order); one that
    // CONTAINS a disk dir would shadow the disk binds the same way; relative
    // components dodge both prefix checks.
    anyhow::ensure!(
        source_vsock_dir.components().all(|component| matches!(
            component,
            std::path::Component::RootDir | std::path::Component::Normal(_)
        )),
        "source vsock dir {} carries relative components; refusing to build mount redirects",
        source_vsock_dir.display()
    );
    for dir in disk_dirs {
        anyhow::ensure!(
            *dir == source_vsock_dir
                || (!source_vsock_dir.starts_with(dir) && !dir.starts_with(&source_vsock_dir)),
            "source vsock dir {} nests with disk dir {}; the ordered binds would shadow the \
             clone's disks",
            source_vsock_dir.display(),
            dir.display()
        );
    }
    let mut redirects: Vec<(PathBuf, PathBuf)> = Vec::new();
    for dir in disk_dirs {
        if *dir == source_vsock_dir && vsock_target_dir != clone_dir {
            redirects.push((dir.clone(), vsock_target_dir.to_path_buf()));
            redirects.push((dir.join("disks"), clone_dir.join("disks")));
        } else {
            redirects.push((dir.clone(), clone_dir.to_path_buf()));
        }
    }
    // A dedicated source vsock dir gets its own pair. Skip the identity case
    // (source dir IS the target, e.g. a converged relaunch reusing the same
    // `--vsock-dir`): the VMM then binds the real directory directly.
    if !disk_dirs.contains(&source_vsock_dir) && source_vsock_dir != vsock_target_dir {
        redirects.push((source_vsock_dir, vsock_target_dir.to_path_buf()));
    }
    Ok(redirects)
}

/// The redirect pairs of a restored clone ([`build_clone_mount_redirects`]) and the
/// directory its vsock sockets go to: `vsock_dir` (`--vsock-dir`) when given, else the
/// clone's runtime directory. The source disk directories (`source_dirs`, from what the
/// snapshot recorded) go to the clone's disk directory, and the source vsock directory is
/// taken from `source_vsock_socket_path`, the path the snapshot recorded. A load that
/// overrides every source path needs no pair.
fn clone_redirect_pairs(
    source_dirs: &[PathBuf],
    source_vsock_socket_path: &Path,
    vsock_dir: Option<&Path>,
    runtime_dir: &Path,
    disk_dir: &Path,
    overrides: LoadOverrides,
) -> Result<(Vec<(PathBuf, PathBuf)>, PathBuf)> {
    if overrides == LoadOverrides::None && in_a_runtime_place(source_vsock_socket_path) {
        let (major, minor, patch) = VSOCK_OVERRIDE_MIN_FIRECRACKER;
        bail!(
            "this snapshot records its vsock socket in its source VM's runtime directory on tmpfs \
             ({}), and this Firecracker is older than {major}.{minor}.{patch}, so its snapshot load \
             cannot be told the clone's own socket. Redirecting the recorded directory instead \
             would make that directory on the host when the source is gone, and let a running \
             source's teardown detach the clone's socket. Restore it with Firecracker \
             {major}.{minor}.{patch} or later (every Firecracker fcvm builds is)",
            source_vsock_socket_path.display()
        );
    }
    let disk_dirs = match overrides {
        LoadOverrides::Everything => Vec::new(),
        LoadOverrides::None | LoadOverrides::Vsock => source_dirs.to_vec(),
    };
    let vsock_target_dir = vsock_dir.unwrap_or(runtime_dir).to_path_buf();
    let redirects = build_clone_mount_redirects(
        &disk_dirs,
        source_vsock_socket_path,
        disk_dir,
        &vsock_target_dir,
        overrides == LoadOverrides::None,
    )?;
    Ok((redirects, vsock_target_dir))
}

/// Whether `socket` is in a VM's runtime directory (`<runtime>/vm/<bucket>/<12 hex>/`, or
/// `<runtime>/vm/<16 hex>/` as a snapshot of an earlier build recorded it), where a VM
/// started by this build keeps its vsock socket, rather than in a disk directory under
/// `vm-disks` (a snapshot from before the move) or a `--vsock-dir`.
fn in_a_runtime_place(socket: &Path) -> bool {
    let hex = |name: Option<&std::ffi::OsStr>, len: usize| {
        name.and_then(|name| name.to_str()).is_some_and(|name| {
            name.len() == len
                && name
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    };
    let is_vm_dir = |dir: Option<&Path>| {
        dir.and_then(Path::file_name)
            .is_some_and(|name| name == crate::runtime_dir::VM_DIR)
    };
    let Some(dir) = socket.parent() else {
        return false;
    };
    let above = dir.parent();
    // <runtime>/vm/<bucket>/<12 hex>
    (hex(dir.file_name(), 12)
        && hex(above.and_then(Path::file_name), 2)
        && is_vm_dir(above.and_then(Path::parent)))
        // <runtime>/vm/<16 hex>
        || (hex(dir.file_name(), 16) && is_vm_dir(above))
}

/// What a load overrides, from whether it overrides the drives and the vsock path.
fn overrides_of(drives: bool, vsock: bool) -> LoadOverrides {
    match (drives, vsock) {
        (true, _) => LoadOverrides::Everything,
        (false, true) => LoadOverrides::Vsock,
        (false, false) => LoadOverrides::None,
    }
}

/// The directories directly inside `view`, sorted.
fn view_entries(view: &Path) -> Result<Vec<PathBuf>> {
    view_children(view, |kind| kind.is_dir())
}

/// The regular files directly inside `view`, sorted: a read-only `--disk` can sit there.
fn view_files(view: &Path) -> Result<Vec<PathBuf>> {
    view_children(view, |kind| kind.is_file())
}

fn view_children(view: &Path, wanted: fn(&std::fs::FileType) -> bool) -> Result<Vec<PathBuf>> {
    let mut children = Vec::new();
    for entry in std::fs::read_dir(view)
        .with_context(|| format!("listing {} for the clone's mount view", view.display()))?
    {
        let entry = entry.with_context(|| format!("listing {}", view.display()))?;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        // The store's own entries (`VmDiskStore::is_internal`, exact names) are directories,
        // no VM's and never a source path. Every other entry, a dot name or a regular file
        // with one of the store's names included, may be a disk a VM was given (a `--disk`
        // under `vm-disks`) or a directory holding one.
        if kind.is_dir() && crate::storage::vm_disks::VmDiskStore::is_internal(&entry.file_name()) {
            continue;
        }
        if wanted(&kind) {
            children.push(entry.path());
        }
    }
    children.sort();
    Ok(children)
}

/// The view's entries with every bucket (`paths::is_vm_bucket`) that holds a redirect's
/// mountpoint or one of the clone's own directories replaced by that bucket's own entries.
///
/// The view's direct entries are buckets (and, from builds before the buckets, VM
/// directories). A bucket that held a mountpoint and were bound onto itself would put that
/// mountpoint on the host's real directory under it, whose removal by its VM's teardown
/// detaches the clone's mount (#1187); kept whole after the pairs, it would cover them.
/// So such a bucket is made in the view's tmpfs like the mountpoints in it, and its entries
/// are kept one by one, one bucket's worth, not every VM's: its directories (returned first)
/// and its regular files (returned second, for `keep_files`), such as a read-only `--disk`
/// image a source VM was given from inside the bucket.
fn expand_buckets(
    entries: Vec<PathBuf>,
    pairs: &[(PathBuf, PathBuf)],
    own: &[&Path],
) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut expanded = Vec::with_capacity(entries.len());
    let mut files = Vec::new();
    for entry in entries {
        let bucket = entry
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(paths::is_vm_bucket);
        let holds = pairs
            .iter()
            .map(|(mountpoint, _)| mountpoint.as_path())
            .chain(own.iter().copied())
            .any(|path| path != entry && path.starts_with(&entry));
        if bucket && holds {
            expanded.extend(view_entries(&entry)?);
            files.extend(view_files(&entry)?);
        } else {
            expanded.push(entry);
        }
    }
    expanded.sort();
    files.sort();
    Ok((expanded, files))
}

/// The mount view of a clone's VMM, or `None` when the snapshot load overrides every source
/// path and the VMM needs no mount namespace.
///
/// With `None` nothing under `view` is read. `view` is the directory every VM's disk
/// directory is in, so listing it costs a directory entry per VM alive, and btrfs takes a
/// directory's lock exclusively to open it for reading and again in each read of it, which
/// is the lock every other start's `mkdir` of its own disk directory needs. Two listings
/// a start (directories, then files) made that lock the one thing every start queued on:
/// of 1555 ms a clone spent asleep on locks and I/O in a ramp of 1000 at 512 at a time,
/// 641 ms was these listings waiting for it and 133 ms the `mkdir`s waiting behind them
/// (c8gd.metal-24xl, 7.0.0-1018-aws, btrfs on NVMe, 2026-11-25).
fn clone_mount_redirects(
    overrides: LoadOverrides,
    view: &Path,
    pairs: Vec<(PathBuf, PathBuf)>,
    clone_dir: &Path,
    vsock_target_dir: &Path,
) -> Result<Option<crate::utils::MountRedirects>> {
    if overrides == LoadOverrides::Everything {
        return Ok(None);
    }
    let (entries, bucket_files) =
        expand_buckets(view_entries(view)?, &pairs, &[clone_dir, vsock_target_dir])?;
    let mut redirects = clone_mount_view(view, pairs, clone_dir, vsock_target_dir, &entries)?;
    redirects.keep_files = view_files(view)?;
    redirects.keep_files.extend(bucket_files);
    Ok(Some(redirects))
}

/// The mount namespace for a clone's VMM: `pairs` (from [`build_clone_mount_redirects`])
/// under a tmpfs over `view`, the directory every VM's disk directory is in (`vm-disks`).
///
/// Only what a pair names is visible under `view`. The clone's disk directory (`clone_dir`:
/// disks, log) and its vsock directory, when that is inside `view`, get a pair onto
/// themselves. The clone's runtime directory (API socket, vsock sockets) is on tmpfs
/// outside `view`, where the VMM reaches it as the host does. Every other directory `view` holds (`view_entries`, listed before the
/// VMM starts) that no redirect replaces is kept: bound onto itself if it still exists as
/// the VMM starts, so a read-only `--disk` under another VM's directory stays reachable,
/// and passed over if that VM's teardown removed it first. Nothing is read out of the
/// snapshot's state.
///
/// A directory that holds a redirect's mountpoint (a source's `--vsock-dir` under
/// `vm-disks/<dir>/`) is bound first, so the redirect lands inside it. A directory of the
/// clone's own that contains a redirect's mountpoint (a `--vsock-dir` of `vm-disks`
/// itself) is refused: binding it onto itself after them would cover those redirects
/// with the host's directories again.
fn clone_mount_view(
    view: &Path,
    mut pairs: Vec<(PathBuf, PathBuf)>,
    clone_dir: &Path,
    vsock_target_dir: &Path,
    view_entries: &[PathBuf],
) -> Result<crate::utils::MountRedirects> {
    let mut first = Vec::new();
    for dir in view_entries {
        let covered = pairs
            .iter()
            .any(|(mountpoint, _)| dir.starts_with(mountpoint));
        let holds = pairs
            .iter()
            .any(|(mountpoint, _)| mountpoint != dir && mountpoint.starts_with(dir));
        if !covered && holds {
            first.push((dir.clone(), dir.clone()));
        }
    }
    pairs.splice(0..0, first);
    for own in [clone_dir, vsock_target_dir] {
        if !own.starts_with(view)
            || pairs
                .iter()
                .any(|(mountpoint, _)| own.starts_with(mountpoint))
        {
            continue;
        }
        if let Some((covered, _)) = pairs
            .iter()
            .find(|(mountpoint, _)| mountpoint.starts_with(own))
        {
            bail!(
                "the clone's directory {} contains {}, which its mount namespace redirects; \
                 give the clone a directory of its own (--vsock-dir)",
                own.display(),
                covered.display()
            );
        }
        pairs.push((own.to_path_buf(), own.to_path_buf()));
    }
    let keep = view_entries
        .iter()
        .filter(|dir| {
            !pairs
                .iter()
                .any(|(mountpoint, _)| dir.starts_with(mountpoint))
        })
        .cloned()
        .collect();
    Ok(crate::utils::MountRedirects {
        view: view.to_path_buf(),
        pairs,
        keep,
        keep_files: Vec::new(),
    })
}

/// True if vmstate references a rootfs path under one of the baseline bind-mount dirs,
/// i.e. `<dir>/disks/rootfs.raw` for some `dir` in `covered_dirs` appears verbatim.
///
/// Presence-based on purpose (#638): we confirm the EXPECTED covered rootfs path is the
/// one vmstate stores, rather than enumerating every embedded path and rejecting unknowns
/// — the latter would false-abort a restore that legitimately attaches a read-only
/// external `--disk` pointing under another VM's `vm-disks/<id>/disks/...`. Checking the
/// exact absolute path (current `data_dir` prefix) also catches a same-id/different-prefix
/// mismatch that a vm-id reconstruction would miss.
fn vmstate_rootfs_covered(bytes: &[u8], covered_dirs: &[PathBuf]) -> bool {
    covered_dirs
        .iter()
        .any(|d| vmstate_contains_path(bytes, &d.join("disks").join("rootfs.raw")))
}

/// #608 real fix: refuse to restore if vmstate.bin does not reference a rootfs disk path
/// covered by the mount-namespace redirect (`vm_disk_dir(original|snapshot)`).
///
/// `LoadSnapshot` reopens the rootfs path embedded in vmstate BEFORE `patch_drive`
/// retargets it; the redirect only covers the baseline VM dirs. If the embedded rootfs
/// path is not one of those (sibling VM, or a different `data_dir` prefix), restore would
/// open another VM's real disk and corrupt it (the ~0.7% #608 failure). Aborting here —
/// called at the very start of restore, before any holder/disk side effects — converts
/// that silent corruption into a clear, actionable error.
fn assert_vmstate_rootfs_covered(
    vmstate_path: &Path,
    original_vm_id: &str,
    snapshot_vm_id: Option<&str>,
) -> Result<Vec<PathBuf>> {
    // Fail CLOSED: if we cannot read vmstate we cannot verify coverage, and Firecracker
    // may still open whatever path it has embedded — so abort rather than proceed blind.
    let bytes = std::fs::read(vmstate_path).with_context(|| {
        format!(
            "reading vmstate for #608 coverage check: {}",
            vmstate_path.display()
        )
    })?;
    let ids = source_vm_ids(original_vm_id, snapshot_vm_id);
    let recorded = vmstate_vm_disks_paths(&bytes, &ids);
    let covered_dirs = recorded_source_dirs(recorded.iter().map(PathBuf::as_path), &ids);
    if vmstate_rootfs_covered(&bytes, &covered_dirs) {
        // #608 diagnostics: the observed ~0.7% sibling-disk failure has never been
        // caught with its inputs visible (the metadata-divergence hypothesis was
        // empirically refuted — the embedded path's vm_id always matched). Log the
        // exact coverage inputs on every restore so the next occurrence is
        // self-diagnosing instead of a reconstruction from artifacts: which vm_ids
        // vmstate embeds, which dirs the bind-mount will cover, and the data_dir
        // prefix (a prefix change between create and restore is the leading
        // remaining hypothesis — #638-class).
        debug!(
            embedded_vm_ids = ?rootfs_disk_vm_ids_in_bytes(&bytes),
            covered_dirs = ?covered_dirs
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>(),
            data_dir = %paths::data_dir().display(),
            "#608 coverage check passed"
        );
        return Ok(covered_dirs);
    }
    anyhow::bail!(
        "#608: refusing to restore — vmstate.bin does not reference a rootfs disk under any \
         baseline bind-mount {:?} (it references vm-disks ids {:?}; data_dir prefix {}). \
         LoadSnapshot would open an uncovered/sibling VM's disk and corrupt it.",
        covered_dirs
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>(),
        rootfs_disk_vm_ids_in_bytes(&bytes),
        paths::data_dir().display(),
    )
}

/// #608 guard for the Cloud Hypervisor restore path — the CH analogue of
/// [`assert_vmstate_rootfs_covered`].
///
/// CH has no `patch_drive`: it opens the disk paths embedded in the snapshot's
/// `config.json` directly, and the mount-namespace redirect only retargets the baseline VM
/// dirs (`vm_disk_dir(original|snapshot)`). A WRITABLE disk path outside those dirs
/// (sibling VM, or a different `data_dir` prefix between create and restore) would be
/// opened read-write against another VM's real disk and corrupt it — the exact exposure the
/// FC path guards against. Read-only disks (external `--disk`) may legitimately point
/// elsewhere, so only writable disks are checked. Called before any holder/disk side
/// effects so a violation aborts cleanly instead of corrupting silently.
/// Pure check behind [`assert_ch_config_disks_covered`]: returns the first WRITABLE disk
/// `path` in `cfg` that is not under any `covered_dirs` entry, or `None` if all are covered.
/// Read-only disks (external `--disk`) may legitimately point anywhere and are skipped.
/// Split out (like [`vmstate_rootfs_covered`]) so it is unit-testable without `paths` init.
fn ch_config_uncovered_writable_disk<'a>(
    cfg: &'a serde_json::Value,
    covered_dirs: &[PathBuf],
) -> Option<&'a str> {
    let disks = cfg.get("disks").and_then(|v| v.as_array())?;
    for disk in disks {
        let readonly = disk
            .get("readonly")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if readonly {
            continue;
        }
        if let Some(path) = disk.get("path").and_then(|v| v.as_str()) {
            if !covered_dirs.iter().any(|d| Path::new(path).starts_with(d)) {
                return Some(path);
            }
        }
    }
    None
}

fn assert_ch_config_disks_covered(
    cfg: &serde_json::Value,
    original_vm_id: &str,
    snapshot_vm_id: Option<&str>,
) -> Result<Vec<PathBuf>> {
    let ids = source_vm_ids(original_vm_id, snapshot_vm_id);
    let disk_paths: Vec<&Path> = cfg
        .get("disks")
        .and_then(|disks| disks.as_array())
        .into_iter()
        .flatten()
        .filter_map(|disk| disk.get("path").and_then(|path| path.as_str()))
        .map(Path::new)
        .collect();
    let covered_dirs = recorded_source_dirs(disk_paths, &ids);
    if let Some(path) = ch_config_uncovered_writable_disk(cfg, &covered_dirs) {
        anyhow::bail!(
            "#608 (CH): refusing to restore — snapshot config.json references writable disk \
             {} outside any baseline bind-mount {:?} (data_dir prefix {}). Cloud Hypervisor \
             opens disk paths directly, so this would open an uncovered/sibling VM's disk and \
             corrupt it.",
            path,
            covered_dirs
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>(),
            paths::data_dir().display(),
        );
    }
    Ok(covered_dirs)
}

/// Refuse a Cloud Hypervisor restore whose snapshot config does not name the exact
/// vsock socket recorded in fcvm's snapshot metadata.
///
/// Unlike Firecracker's binary vmstate, CH serializes the source socket directly in
/// `config.json`. The mount redirect must cover that exact source directory before CH
/// starts: accepting a guessed or stale path could make the clone bind the still-live
/// source VM's socket, or fail with `EADDRINUSE`. This is deliberately a pure check so it
/// can run before [`prepare_clone_substrate`] creates a holder, disk, or namespace.
///
/// A raw guest (no fc-agent) is booted without a vsock device, so its config must name
/// none: one that does was not made by `fcvm vm run`, and restoring it would bind a socket
/// no redirect was planned for.
fn assert_ch_config_vsock_source_matches(
    cfg: &serde_json::Value,
    source_path: &Path,
    guest: crate::state::Guest,
) -> Result<()> {
    if !guest.runs_fc_agent() {
        let vsock = cfg.get("vsock").filter(|vsock| !vsock.is_null());
        anyhow::ensure!(
            vsock.is_none(),
            "refusing to restore: the snapshot of a raw VM has a vsock device in its Cloud \
             Hypervisor config.json ({}); delete and recreate the snapshot",
            vsock.map(ToString::to_string).unwrap_or_default()
        );
        return Ok(());
    }
    let configured_path = cfg
        .get("vsock")
        .and_then(|vsock| vsock.get("socket"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "refusing to restore: Cloud Hypervisor config.json has no vsock.socket; \
                 delete and recreate the snapshot"
            )
        })?;
    anyhow::ensure!(
        Path::new(configured_path) == source_path,
        "refusing to restore: Cloud Hypervisor config.json vsock socket {} does not match \
         recorded source {}; delete and recreate the snapshot",
        configured_path,
        source_path.display()
    );
    Ok(())
}

/// Point the vsock device of a Cloud Hypervisor snapshot's config at `socket`, the
/// restored clone's own vsock base, as a Firecracker load's vsock override does. The
/// snapshot names the source VM's socket, in the source's runtime directory (or, for a
/// snapshot made when one directory held disks and sockets, in its disk directory). With
/// the clone's own path the source's vsock directory needs no redirect, so a restore makes
/// nothing at the source's runtime directory on the host, which is outside the clone's
/// mount view over `vm-disks` (#1311). A config without a vsock device is left alone.
fn point_ch_vsock_at(cfg: &mut serde_json::Value, socket: &Path) {
    if let Some(vsock) = cfg.get_mut("vsock").and_then(|v| v.as_object_mut()) {
        vsock.insert(
            "socket".to_string(),
            serde_json::Value::String(socket.display().to_string()),
        );
    }
}

/// Backend-neutral substrate for a snapshot restore: the per-clone CoW disk, the holder
/// process (rootless), and the namespace/mount isolation to apply to the VMM process.
///
/// The work that produces it — create the network namespace (bridged/routed) or holder
/// (rootless), reflink the CoW rootfs + extra disks, and compute the mount-namespace
/// redirect — is identical for Firecracker and Cloud Hypervisor. Only the subsequent
/// VMM-specific load differs (FC `LoadSnapshot`+`patch_drive` vs CH `--restore`), so both
/// restore paths call [`prepare_clone_substrate`] and then apply this to their backend.
pub struct CloneSubstrate {
    pub rootfs_path: PathBuf,
    pub holder_child: Option<tokio::process::Child>,
    /// PID to hand `network.post_start` — the rootless holder, or (None) the VMM pid the
    /// caller fills in after spawn.
    pub holder_pid_for_post_start: Option<u32>,
    /// Namespace/mount isolation to apply to the VMM spawn. `mount_redirects` is already
    /// set to `(baseline_dirs, clone disk dir)` so the VMM opens the clone's CoW disk where the
    /// snapshot embedded the baseline's path.
    pub namespace: crate::utils::NamespaceParams,
}

/// Stop and reap a rootless namespace holder retained by a failed restore.
/// Dropping `tokio::process::Child` does not kill it, so every error after
/// `prepare_clone_substrate` must cross this barrier before it propagates.
async fn cleanup_failed_clone_holder(holder: &mut Option<tokio::process::Child>, stage: &str) {
    let Some(mut child) = holder.take() else {
        return;
    };
    if let Err(error) = child.start_kill() {
        warn!(error = %error, stage, "failed to signal clone namespace holder");
    }
    if let Err(error) = child.wait().await {
        warn!(error = %error, stage, "failed to reap clone namespace holder");
    }
}

/// Prepare the [`CloneSubstrate`]: per-network-mode namespace setup + CoW disk + extra-disk
/// copy + mount-redirect. Shared by the Firecracker and Cloud Hypervisor restore paths.
///
/// Mirrors the original inline prologue of [`restore_from_snapshot`] exactly (no behavior
/// change for Firecracker); the only difference is it records the namespace isolation into a
/// [`NamespaceParams`](crate::utils::NamespaceParams) instead of mutating a `VmManager`, so a
/// Cloud Hypervisor backend can apply the same isolation to its `ProcessSpec`.
#[allow(clippy::too_many_arguments)]
async fn prepare_clone_substrate(
    network: &mut dyn NetworkManager,
    restore_config: &SnapshotRestoreConfig,
    // The source VMs' runtime directories as the snapshot recorded them
    // (`recorded_source_dirs`, from the hypervisor's coverage check).
    source_dirs: &[PathBuf],
    vm_id: &str,
    // The clone's runtime directory, where its vsock sockets go unless `--vsock-dir`
    // names another.
    runtime_dir: &Path,
    // The clone's disk directory, where its disks go and the source disk directories are
    // redirected.
    disk_dir: &Path,
    vm_state: &mut VmState,
    // What the snapshot load overrides, so needs no redirect.
    overrides: LoadOverrides,
    decision: &crate::confine::Decision,
) -> Result<CloneSubstrate> {
    let vm_dir = disk_dir.join("disks");
    // Mount-namespace redirect: disks are under the source VM runtime dirs, but
    // vsock may be under an arbitrary dedicated `--vsock-dir`, on the source
    // side (the path embedded in vmstate) AND on the clone side (where this
    // clone's actual listener should live). Ordered (mountpoint, source) pairs
    // make the VMM open only clone-local disks while binding its socket in the
    // clone's vsock target directory.
    // A load that overrides every such path needs neither the namespace nor the lease.
    // Worked out before any holder starts: a snapshot this restore cannot redirect is
    // refused with nothing to clean up.
    let (redirects, vsock_target_dir) = clone_redirect_pairs(
        source_dirs,
        &restore_config.source_vsock_socket_path,
        restore_config.vsock_target_dir.as_deref(),
        runtime_dir,
        disk_dir,
        overrides,
    )?;
    let mut holder_child: Option<tokio::process::Child> = None;
    let mut holder_pid_for_post_start: Option<u32> = None;
    let mut namespace = crate::utils::NamespaceParams::new(vm_id, decision.clone());

    // rootfs_path is set by either the bridged, rootless, or routed branch.
    let rootfs_path: PathBuf;

    if let Some(bridged_net) = network.as_any().downcast_ref::<BridgedNetwork>() {
        if let Some(ns_id) = bridged_net.namespace_id() {
            info!(namespace = %ns_id, "configuring VM to run in network namespace");
            namespace.namespace_id = Some(ns_id.to_string());
        }

        let disk = disk_store_of(disk_dir, vm_id)?
            .take_inline_with_extents(
                vm_id,
                &restore_config.source_disk_path,
                restore_config.disk_extents,
                restore_config.ready_disk_of,
            )
            .await
            .context("creating CoW disk from snapshot")?;
        rootfs_path = disk.rootfs;
        info!(
            rootfs = %rootfs_path.display(),
            origin = disk.origin.name(),
            source_disk = %restore_config.source_disk_path.display(),
            "CoW disk prepared from snapshot"
        );
    } else if let Some(lease) = network
        .as_any()
        .downcast_ref::<PastaNetwork>()
        .and_then(PastaNetwork::lease)
    {
        // Rootless mode in a pooled namespace (`crate::netpool`): the namespace, its links
        // and its pasta exist. The VMM enters it through the descriptors the pool sent and
        // keeps the lease open for as long as it runs.
        let disk = disk_store_of(disk_dir, vm_id)?
            .take_inline_with_extents(
                vm_id,
                &restore_config.source_disk_path,
                restore_config.disk_extents,
                restore_config.ready_disk_of,
            )
            .await
            .context("creating CoW disk from snapshot")?;
        rootfs_path = disk.rootfs;
        info!(
            rootfs = %rootfs_path.display(),
            origin = disk.origin.name(),
            source_disk = %restore_config.source_disk_path.display(),
            slot = lease.grant.slot,
            "CoW disk prepared from snapshot (pooled namespace)"
        );
        namespace.user_namespace_path = Some(lease.user_namespace_path());
        namespace.net_namespace_path = Some(lease.net_namespace_path());
        // The lease, and the queue of the namespace's TAP: the VMM uses the device through
        // it and attaches nothing.
        namespace.keep_fds = vec![lease.fd(), lease.tap_fd()];
        vm_state.holder_pid = Some(lease.grant.holder_pid);
        vm_state.netpool = Some(crate::state::PooledNamespace {
            slot: lease.grant.slot,
            generation: lease.grant.generation,
        });
        holder_pid_for_post_start = Some(lease.grant.holder_pid);
    } else if let Some(pasta_net) = network.as_any().downcast_ref::<PastaNetwork>() {
        // Rootless mode: spawn holder process, then run disk creation and network setup
        // in parallel.
        info!("spawning namespace holder for rootless networking");
        let (mut child, holder_pid) = spawn_namespace_holder().await?;

        let source_disk = restore_config.source_disk_path.clone();
        let disk_extents = restore_config.disk_extents;
        let disk_task = async {
            let disk = disk_store_of(disk_dir, vm_id)?
                .take_with_extents(
                    vm_id,
                    &source_disk,
                    disk_extents,
                    restore_config.ready_disk_of,
                )
                .await
                .context("creating CoW disk from snapshot")?;
            let rootfs_path = disk.rootfs;
            info!(
                rootfs = %rootfs_path.display(),
                origin = disk.origin.name(),
                source_disk = %source_disk.display(),
                "CoW disk prepared from snapshot"
            );
            Ok::<_, anyhow::Error>(rootfs_path)
        };

        let network_task = pasta_net.build_namespace(holder_pid);

        let (disk_result, network_result) = tokio::join!(disk_task, network_task);
        if let Err(e) = &disk_result {
            let _ = child.kill().await;
            return Err(anyhow::anyhow!("disk creation failed: {:#}", e));
        }
        if let Err(e) = &network_result {
            let _ = child.kill().await;
            return Err(anyhow::anyhow!("network setup failed: {:#}", e));
        }
        rootfs_path = disk_result?;
        network_result?;
        info!(
            holder_pid = holder_pid,
            "parallel disk + network setup complete"
        );

        namespace.user_namespace_path =
            Some(PathBuf::from(format!("/proc/{}/ns/user", holder_pid)));
        namespace.net_namespace_path = Some(PathBuf::from(format!("/proc/{}/ns/net", holder_pid)));
        vm_state.holder_pid = Some(holder_pid);
        holder_pid_for_post_start = Some(holder_pid);
        holder_child = Some(child);
    } else if let Some(routed_net) = network
        .as_any()
        .downcast_ref::<crate::network::RoutedNetwork>()
    {
        if let Some(ns_id) = routed_net.namespace_id() {
            info!(namespace = %ns_id, "configuring VM to run in routed network namespace");
            namespace.namespace_id = Some(ns_id.to_string());
        }
        let disk = disk_store_of(disk_dir, vm_id)?
            .take_inline_with_extents(
                vm_id,
                &restore_config.source_disk_path,
                restore_config.disk_extents,
                restore_config.ready_disk_of,
            )
            .await
            .context("creating CoW disk from snapshot")?;
        rootfs_path = disk.rootfs;
        info!(
            rootfs = %rootfs_path.display(),
            origin = disk.origin.name(),
            source_disk = %restore_config.source_disk_path.display(),
            "CoW disk prepared from snapshot (routed)"
        );
    } else {
        anyhow::bail!("Unknown network type");
    }

    // A split pair binds the clone's disks back INSIDE the vsock target mount,
    // so the nested mountpoint needs a backing directory there.
    if redirects
        .iter()
        .any(|(mountpoint, _)| mountpoint.file_name() == Some(std::ffi::OsStr::new("disks")))
    {
        if let Err(error) = crate::paths::ensure_dir_async(vsock_target_dir.join("disks"))
            .await
            .context("creating disks backing dir inside the vsock target")
        {
            cleanup_failed_clone_holder(&mut holder_child, "creating the disks backing dir").await;
            return Err(error);
        }
    }
    let view = paths::data_dir().join("vm-disks");
    match clone_mount_redirects(overrides, &view, redirects, disk_dir, &vsock_target_dir) {
        Ok(Some(redirects)) => {
            info!(
                view = %redirects.view.display(),
                redirects = ?redirects.pairs.iter().map(|(m, s)| format!("{} <- {}", m.display(), s.display())).collect::<Vec<_>>(),
                "enabling mount namespace for path isolation"
            );
            namespace.mount_redirects = Some(redirects);
        }
        Ok(None) => info!(
            "the snapshot load overrides every source path; the VMM runs without a mount namespace"
        ),
        Err(error) => {
            cleanup_failed_clone_holder(&mut holder_child, "building the clone's mount view").await;
            return Err(error);
        }
    }

    // The VMM opens the snapshot's disks at these directories' paths, which its view binds
    // to the clone's own on a tmpfs over vm-disks (utils::MountRedirects). Nothing is made
    // or bound on the host, so a source VM's teardown that removes its directory detaches
    // nothing here and has nothing of this clone's to wait for (#1311).

    // Extra disk images (disk-dir) in the clone's disk directory, so the redirected baseline
    // paths resolve to real files. A disk directory made as a subvolume snapshot of the
    // snapshot's disk directory already holds them; the reflink copy is for one that was not.
    let extra_disks_result: Result<()> = async {
        if !restore_config.extra_disks.is_empty() && restore_config.snapshot_dir.is_some() {
            // The extra disks sit beside the recorded source disk.
            let snap_disk_dir = restore_config
                .source_disk_path
                .parent()
                .context("the snapshot's source disk has no parent directory")?;
            let mut copied = 0usize;
            // A reflink of an extra disk has no cheaper way to be made, so it waits for one
            // of the store's reflink slots, taken once for all the disks, as the root
            // disk's reflink takes one (`create_cow_disk`).
            let mut reflink_slot = None;
            for extra_disk in &restore_config.extra_disks {
                let source = snap_disk_dir.join(&extra_disk.filename);
                let dest = vm_dir.join(&extra_disk.filename);
                if take_arriving_disk(&source, &dest)? {
                    continue;
                }
                if tokio::fs::try_exists(&dest).await.with_context(|| {
                    format!("checking the clone's extra disk {}", extra_disk.filename)
                })? {
                    continue;
                }
                if reflink_slot.is_none() {
                    if let Some(snapshots_dir) = snap_disk_dir.parent().and_then(Path::parent) {
                        let snapshots_dir = snapshots_dir.to_path_buf();
                        reflink_slot = tokio::task::spawn_blocking(move || {
                            crate::storage::creates_in_flight::wait_reflink_slot(&snapshots_dir)
                        })
                        .await
                        .context("reflink slot task panicked")?;
                    }
                }
                reflink_copy(&source, &dest)
                    .await
                    .with_context(|| format!("copying extra disk {}", extra_disk.filename))?;
                copied += 1;
            }
            info!(
                num_disks = restore_config.extra_disks.len(),
                copied, "extra disk image(s) in place for the clone"
            );
        }
        Ok(())
    }
    .await;
    if let Err(error) = extra_disks_result {
        cleanup_failed_clone_holder(&mut holder_child, "copying clone extra disks").await;
        return Err(error);
    }
    if let Some(overlay) = &restore_config.overlay {
        // Before the VMM opens the disks, so the guest never reads the base's page.
        let (overlay, rootfs, vm_dir) = (overlay.clone(), rootfs_path.clone(), vm_dir.to_owned());
        let extra: Vec<_> = restore_config
            .extra_disks
            .iter()
            .map(|disk| disk.filename.clone())
            .collect();
        let put = tokio::task::spawn_blocking(move || {
            let extra = extra.iter().map(|name| vm_dir.join(name));
            for (name, disk) in overlay_disks(rootfs, extra)? {
                let changed = crate::storage::overlay::put_disk(&disk, &overlay, &name)
                    .with_context(|| format!("putting the overlay on the disk {name}"))?;
                info!(disk = %name, ?changed, "the overlay is on the VM's disk");
            }
            anyhow::Ok(())
        })
        .await
        .context("the thread that puts the overlay on the disks ended")
        .and_then(|put| put);
        if let Err(error) = put {
            cleanup_failed_clone_holder(&mut holder_child, "putting the overlay on the disks")
                .await;
            return Err(error);
        }
    }
    if let Some(cached_disk) = &restore_config.cached_disk {
        let (cached_disk, base) = (
            Arc::clone(cached_disk),
            restore_config.source_disk_path.clone(),
        );
        let disk = rootfs_path.clone();
        let taken = tokio::task::spawn_blocking(move || cached_disk.take(&base, &disk))
            .await
            .context("the thread that takes the snapshot's disk ended")
            .and_then(|taken| taken);
        if let Err(error) = taken {
            cleanup_failed_clone_holder(&mut holder_child, "taking the snapshot's disk").await;
            return Err(error);
        }
    }

    Ok(CloneSubstrate {
        rootfs_path,
        holder_child,
        holder_pid_for_post_start,
        namespace,
    })
}

/// The disks of a snapshot or of a VM, each with its name in an overlay: the root disk is `disk`,
/// and an extra disk has its file's name without the ending.
pub(crate) fn overlay_disks(
    root: PathBuf,
    extra: impl IntoIterator<Item = PathBuf>,
) -> Result<Vec<(String, PathBuf)>> {
    let named = extra.into_iter().map(|path| {
        let stem = path.file_stem().and_then(std::ffi::OsStr::to_str);
        let name = stem
            .filter(|name| !["disk", crate::storage::overlay::MEMORY_NAME].contains(name))
            .with_context(|| format!("{} has no name for an overlay", path.display()))?;
        Ok((name.to_string(), path))
    });
    std::iter::once(Ok(("disk".to_string(), root)))
        .chain(named)
        .collect()
}

/// The store of VM disks that `disk_dir` is VM `vm_id`'s directory in, opened for this
/// process. Fails for a path that is not that VM's directory in a store.
pub(crate) fn disk_store_of(
    disk_dir: &Path,
    vm_id: &str,
) -> Result<crate::storage::vm_disks::VmDiskStore> {
    match crate::paths::split_vm_disk_dir(disk_dir) {
        Some((data_dir, id)) if id == vm_id => Ok(crate::storage::vm_disks::VmDiskStore::open(
            &data_dir,
            crate::utils::effective_uid(),
        )),
        _ => anyhow::bail!(
            "{} is not VM {vm_id}'s disk directory in a store",
            disk_dir.display()
        ),
    }
}

/// Remove both of a VM's directories, its runtime directory and its disk directory, the
/// second also when the first fails. A missing directory is not an error. A disk directory
/// in a store of VM disks is retired through it (`crate::storage::vm_disks`); any other path
/// is removed in place.
pub(crate) async fn remove_vm_dirs(runtime_dir: &Path, disk_dir: &Path) -> Result<()> {
    let retire_disk_dir = async {
        match crate::paths::split_vm_disk_dir(disk_dir) {
            Some((data_dir, vm_id)) => {
                crate::storage::vm_disks::VmDiskStore::open(
                    &data_dir,
                    crate::utils::effective_uid(),
                )
                .retire(&vm_id)
                .await
            }
            None => remove_runtime_dir(disk_dir).await,
        }
    };
    match (remove_runtime_dir(runtime_dir).await, retire_disk_dir.await) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(runtime), Err(disk)) => Err(anyhow::anyhow!("{runtime:#}; {disk:#}")),
    }
}

/// Remove a VM's runtime directory. A missing directory is not an error.
pub(crate) async fn remove_runtime_dir(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("removing VM directory {}", dir.display()))
        }
    }
}

/// Mint the restore-epoch value that tells a restored guest's fc-agent "you have
/// just been restored — reconnect your vsock channels".
///
/// MUST be unique per restore, never wall-clock derived. fc-agent's watcher
/// ([`fc-agent`]'s `watch_restore_epoch`) compares epochs only for (in)equality,
/// and a snapshot taken FROM a restored VM captures the watcher's last-seen
/// epoch inside guest memory. With the old second-granularity epochs
/// (`SystemTime::now().as_secs()`), restoring such a snapshot within the same
/// wall-clock second as its ancestor's restore handed the guest an IDENTICAL
/// epoch: the watcher treated the restore as already handled, never reconnected
/// exec/egress/output vsocks, and the clone never became healthy (120s health
/// timeouts across the snapshot-hit suite once the clone hot path went
/// sub-second). A fresh UUID makes every restore observably distinct.
pub(crate) fn new_restore_epoch() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// What a restore hands its caller: the VMM backend and the rootless namespace holder.
pub type RestoredVmm<B> = (B, Option<tokio::process::Child>);

/// Restore a VM from a snapshot.
///
/// This is the core snapshot restore logic shared by:
/// - `fcvm snapshot run` (clone with UFFD memory sharing)
/// - `fcvm podman run` with cache hit (direct file load)
///
/// Both paths use identical Firecracker setup, the only differences are:
/// - Memory backend: UFFD vs File
/// - Snapshot source: snapshots/{name} vs podman-cache/{hash}
pub async fn restore_from_snapshot(
    params: RestoreParams<'_>,
    network: &mut dyn NetworkManager,
    state_manager: &StateManager,
    vm_state: &mut VmState,
) -> Result<RestoredVmm<FirecrackerBackend>> {
    let RestoreParams {
        decision,
        vm_id,
        vm_name,
        data_dir,
        disk_dir,
        socket_path,
        runtime_config,
        restore_config,
        network_config,
        restore_epoch,
        clone_ipv6,
        track_dirty_pages,
        firecracker_choice,
        balloon_target_mib,
        gpus,
        hold_wall_clock,
        identity,
        late_dns,
        raw_ns_helper,
        record_disk_reads,
    } = params;
    if raw_ns_helper.is_some() {
        bail!("a raw VM restores on Cloud Hypervisor, not Firecracker");
    }
    let vm_dir = disk_dir.join("disks");

    // #608: abort BEFORE any side effects (holder/disk) if vmstate's rootfs path would not
    // be covered by the mount redirect — otherwise LoadSnapshot opens a sibling VM's disk.
    let source_dirs = assert_vmstate_rootfs_covered(
        &restore_config.vmstate_path,
        &restore_config.original_vm_id,
        restore_config.snapshot_vm_id.as_deref(),
    )?;
    assert_vmstate_vsock_source_matches(
        &restore_config.vmstate_path,
        &restore_config.source_vsock_socket_path,
    )?;

    // Resolve the binary before acquiring a rootless namespace holder. This is
    // pure validation and must not create a process that a later `?` can detach.
    let (firecracker_bin, firecracker_version) =
        restore_firecracker_bin(runtime_config, &firecracker_choice, vm_state)?;
    tap_queue_needs_its_capability(network_config.tap_fd, firecracker_version)?;
    if let Some(image) = vm_state
        .config
        .image_disk_path
        .clone()
        .filter(|_| vm_state.config.image_disk_pmem)
    {
        // A shutdown of this process cancels the gate, so it ends the wait.
        let stop = LifecycleReadyGate::new();
        let cancel = stop.cancellation_token();
        tokio::task::spawn_blocking(move || wait_for_a_mapped_disk(&image, &cancel))
            .await
            .context("waiting for the image disk")??;
    }
    arriving_disk_needs_a_vmm_that_waits(
        &restore_config.source_disk_path,
        vm_state.config.image_disk_path.as_deref(),
        firecracker_version.disk_arrival,
    )?;
    // The log's place depends on FCVM_FIRECRACKER_LOG_LEVEL, which can be invalid for a
    // library caller (the CLI checks it first): resolve it here too, before the holder exists.
    let firecracker_log = crate::firecracker::firecracker_log(data_dir, disk_dir)?;
    let clone_vsock_socket_path = vm_state
        .config
        .vsock_socket_path
        .clone()
        .ok_or_else(|| anyhow::anyhow!("clone {vm_id} has no recorded vsock socket path"))?;
    let vsock_override =
        snapshot_load_vsock_override(firecracker_version, &clone_vsock_socket_path);
    let vmstate = std::fs::read(&restore_config.vmstate_path).with_context(|| {
        format!(
            "reading vmstate for the paths it names: {}",
            restore_config.vmstate_path.display()
        )
    })?;
    let mut drive_overrides = snapshot_load_drive_overrides(
        firecracker_version,
        vsock_override.is_some(),
        &vmstate,
        &source_dirs,
        &restore_config.source_vsock_socket_path,
        &restore_config.extra_disks,
        &vm_dir,
    );
    if record_disk_reads.is_some() {
        anyhow::ensure!(
            firecracker_version.disk_arrival && drive_overrides.is_some(),
            "recording disk reads needs a Firecracker whose --version says disk-arrival and \
             drive-overrides, and a snapshot whose disks it can be given at other paths"
        );
        ensure_disk_reads_can_be_recorded(
            &restore_config.source_disk_path,
            vm_state.config.image_disk_path.as_deref(),
        )?;
    }
    let load_overrides = overrides_of(drive_overrides.is_some(), vsock_override.is_some());
    let firecracker_args = runtime_config.effective_firecracker_args();

    // Configure namespace isolation, create the CoW disk, copy extra disks, and compute the
    // mount redirect — all shared with the Cloud Hypervisor restore path.
    let mut substrate = prepare_clone_substrate(
        network,
        restore_config,
        &source_dirs,
        vm_id,
        data_dir,
        disk_dir,
        vm_state,
        load_overrides,
        &decision,
    )
    .await?;
    failpoint::hit_async("restore.post_clone_disk").await;
    let rootfs_path = substrate.rootfs_path;
    if drive_overrides.is_some() && rootfs_path != vm_dir.join("rootfs.raw") {
        cleanup_failed_clone_holder(&mut substrate.holder_child, "checking the clone's rootfs")
            .await;
        bail!(
            "the clone's rootfs is {}, not the {} its drive override names",
            rootfs_path.display(),
            vm_dir.join("rootfs.raw").display()
        );
    }
    let disk_reads = match (record_disk_reads, &mut drive_overrides) {
        (Some(list), Some(overrides)) => {
            let started = record_the_disk_reads(
                list,
                &vm_dir,
                &restore_config.extra_disks,
                // A virtio-pmem image has no drive whose reads could be recorded.
                vm_state
                    .config
                    .image_disk_path
                    .as_deref()
                    .filter(|_| !vm_state.config.image_disk_pmem),
                &vmstate,
                overrides,
            );
            match started {
                Ok(reads) => Some(reads),
                Err(error) => {
                    cleanup_failed_clone_holder(
                        &mut substrate.holder_child,
                        "recording disk reads",
                    )
                    .await;
                    return Err(error);
                }
            }
        }
        _ => None,
    };
    let holder_pid_for_post_start = substrate.holder_pid_for_post_start;

    let firecracker_log_path = firecracker_log.path.clone();
    let mut vm_manager = VmManager::with_log(
        vm_id.to_string(),
        socket_path.to_path_buf(),
        firecracker_log,
        decision.clone(),
    );
    if let Some(reads) = disk_reads {
        vm_manager.record_disk_reads(reads);
    }
    vm_manager.set_vm_name(vm_name.to_string());
    // Apply the substrate's namespace/mount isolation to the Firecracker VmManager (the
    // #608 coverage check ran at the top of this function, before any side effects).
    let ns = &substrate.namespace;
    if let Some(id) = &ns.namespace_id {
        vm_manager.set_namespace(id.clone());
    }
    if let Some(p) = &ns.user_namespace_path {
        vm_manager.set_user_namespace_path(p.clone());
    }
    if let Some(p) = &ns.net_namespace_path {
        vm_manager.set_net_namespace_path(p.clone());
    }
    vm_manager.set_keep_fds(ns.keep_fds.clone());
    // A confined clone never runs in a pooled namespace (`clone_may_pool`), so this TAP is
    // its own.
    vm_manager.set_tap_owner(
        decision
            .confinement()
            .map(|_| network.tap_device().to_string()),
    );
    if let Some(redirects) = &ns.mount_redirects {
        vm_manager.set_mount_redirects(redirects.clone());
    }

    // failpoint: before the VMM is spawned, which is when the host creates any missing
    // mountpoint of the mount redirect and the child binds over it.
    failpoint::hit_async("restore.pre_spawn_vmm").await;
    if let Err(error) = vm_manager
        .start(&firecracker_bin, None, firecracker_args.as_deref())
        .await
        .context("starting Firecracker")
    {
        // `start` can fail after spawning; ask the manager to reap any partial
        // child, then stop the independently-owned namespace holder.
        let _ = vm_manager.kill().await;
        cleanup_failed_clone_holder(&mut substrate.holder_child, "starting Firecracker clone")
            .await;
        return Err(error);
    }
    let mut holder_child = substrate.holder_child.take();

    // Everything after start() runs inside a fallible block so a failure
    // (network post-start, snapshot load — e.g. an incompatible snapshot —
    // drive patch, resume, crash check, state save) KILLS the Firecracker
    // process before the error propagates. Callers may continue past a
    // restore failure (snapshot-cache invalidation falls back to a fresh
    // boot), so the process must not be left running; its parent-death
    // signal only fires when fcvm itself exits.
    let post_start = async {
        // For rootless mode with pasta: post_start starts pasta + bridge in the namespace
        let vm_pid = vm_manager.pid()?;
        let post_start_pid = holder_pid_for_post_start.unwrap_or(vm_pid);
        network
            .post_start(post_start_pid)
            .await
            .context("post-start network setup")?;

        // A File-backed restore maps the memory file in this VMM and starts no memory server,
        // so this VMM's manager marks the file in use (`uffd::release`) for as long as the
        // process runs. A memory server that starts for another snapshot then leaves its
        // page cache alone, and a create of another VM that would write its own pages into the
        // file, or give its blocks back, finds that it is read (`--consume-parent`). Without the
        // mark this VM could read another VM's memory, so the restore fails.
        if let MemoryBackend::File { memory_path, .. } = &restore_config.memory_backend {
            vm_manager.mark_memory_in_use(memory_path).await?;
            // One restore per memory file reads it into the page cache on a thread of its own
            // (`firecracker::file_warmup`); this restore does not wait for it. The manager holds the
            // read, so it ends with this VMM, a kill after a rejected load included. Its lock
            // directory is the store owner's, whoever makes it first.
            match crate::runtime_dir::make_store_dir(
                &crate::paths::data_dir(),
                &crate::paths::runtime_dir(),
                crate::runtime_dir::FILE_WARMUP_DIR,
            ) {
                Ok(lock_dir) => vm_manager.read_memory_ahead(memory_path, &lock_dir),
                Err(error) => warn!(
                    error = %format!("{error:#}"),
                    "could not make the read-ahead lock directory; the memory file is not read ahead"
                ),
            }
        }

        let client = vm_manager.client()?;

        // Load snapshot with configured memory backend and network override
        use crate::firecracker::api::{
            BalloonUpdate, DrivePatch, MemBackend, NetworkOverride, SnapshotLoad,
            VmState as ApiVmState,
        };

        let mem_backend = match &restore_config.memory_backend {
            MemoryBackend::File {
                memory_path,
                write_set,
                free_ranges,
            } => {
                info!(
                    memory = %memory_path.display(),
                    "loading snapshot with File backend"
                );
                let write_set = write_set.as_ref().filter(|p| p.is_file());
                if let Some(path) = write_set {
                    info!(write_set = %path.display(), "populating the recorded write set before resume");
                }
                MemBackend {
                    backend_type: "File".to_string(),
                    backend_path: memory_path.display().to_string(),
                    write_set_path: write_set.map(|p| p.display().to_string()),
                    free_ranges: free_ranges
                        .clone()
                        .filter(|_| firecracker_version.free_ranges),
                }
            }
            MemoryBackend::Uffd { socket_path } | MemoryBackend::Arriving { socket_path, .. } => {
                info!(
                    uffd_socket = %socket_path.display(),
                    "loading snapshot with UFFD backend"
                );
                MemBackend {
                    backend_type: "Uffd".to_string(),
                    backend_path: socket_path.display().to_string(),
                    write_set_path: None,
                    free_ranges: None,
                }
            }
            MemoryBackend::UffdMinor { socket_path, .. } => {
                info!(
                    uffd_socket = %socket_path.display(),
                    "loading snapshot with UFFD MINOR backend (shared memfd + UFFDIO_CONTINUE)"
                );
                MemBackend {
                    backend_type: "UffdMinor".to_string(),
                    backend_path: socket_path.display().to_string(),
                    write_set_path: None,
                    free_ranges: None,
                }
            }
            MemoryBackend::Prefilled { socket_path, .. } => {
                info!(
                    socket = %socket_path.display(),
                    "loading snapshot with prefilled hugepage memory"
                );
                MemBackend {
                    backend_type: "Prefilled".to_string(),
                    backend_path: socket_path.display().to_string(),
                    write_set_path: None,
                    free_ranges: None,
                }
            }
        };

        let prefault = match &restore_config.memory_backend {
            MemoryBackend::UffdMinor { prefault, .. } => prefault.as_ref(),
            _ => None,
        };
        let (prefault_list, prefault_map) = prefault_to_send(prefault, firecracker_version)?;
        let with_list = prefault_list.is_some();
        let listed = prefault.is_some_and(|prefault| prefault.listed);

        // Failpoint: the VMM runs in its mount namespace, its own directory bound over
        // the source VM's, and has not opened the disks the snapshot names. A harness
        // tears the source VM down in this window.
        failpoint::hit_async("restore.pre_load").await;

        // A prefilled backing is handed over when the load connects for it.
        let prefilled_sender = match &restore_config.memory_backend {
            MemoryBackend::Prefilled {
                socket_path,
                backing,
            } => Some(serve_prefilled_backing(socket_path, backing.clone())?),
            _ => None,
        };
        let huge_pages = load_huge_pages(
            &restore_config.memory_backend,
            GuestPages {
                tracked: track_dirty_pages,
                hugetlb: restore_config.hugepages,
                nv2: firecracker_args
                    .as_deref()
                    .is_some_and(crate::setup::firecracker_args_enable_nv2),
                host_thp: restore_config.host_thp,
                odd_mib: !restore_config.memory_mib.is_multiple_of(2),
            },
            firecracker_version,
        );

        // This VM's own snapshots hold the setting it is loaded with, and their restores have to
        // know it (`load_huge_pages`).
        let host_thp = huge_pages.as_deref() == Some(crate::firecracker::TRANSPARENT_HUGE_PAGES);

        // Timing instrumentation: measure snapshot load operation
        let load_start = std::time::Instant::now();
        let load_client = client.with_timeout(load_timeout(&restore_config.memory_backend, with_list));
        let load = load_client.load_snapshot(SnapshotLoad {
            snapshot_path: restore_config.vmstate_path.display().to_string(),
            mem_backend,
            track_dirty_pages: Some(track_dirty_pages),
            resume_vm: Some(false), // Update devices before resume
            network_overrides: Some(vec![NetworkOverride {
                iface_id: "eth0".to_string(),
                host_dev_name: network_config.tap_device.clone(),
                host_dev_fd: network_config.tap_fd,
            }]),
            vsock_override: vsock_override.clone(),
            drive_overrides: drive_overrides.clone(),
            device_passthrough: crate::firecracker::api::DevicePassthrough::for_gpus(gpus),
            huge_pages,
            prefault_list_path: prefault_list,
            prefault_list_map: prefault_map,
        });
        until_stopped(load, &restore_config.memory_backend)
            .await
            .context(LOADING_SNAPSHOT)
            .map_err(|error| {
                match firecracker_choice.load_failure_hint(&error, &firecracker_bin) {
                    Some(hint) => error.context(hint),
                    None => error,
                }
            })?;
        let load_duration = load_start.elapsed();
        vm_state.config.host_thp = host_thp;
        // The load built the VM and left it paused. A confined VMM's threads are checked
        // here, before the guest is resumed, so a clone never runs unfiltered: a failure
        // leaves this block, whose error path kills the VMM.
        vm_manager.check_confined().await?;
        if let Some(sender) = prefilled_sender {
            // The load returned, so Firecracker connected and mapped the backing: the sender
            // has finished, and a failure there already failed the load.
            sender
                .await
                .context("the prefilled memory sender panicked")?
                .context("handing the prefilled guest memory to Firecracker")?;
        }
        info!(
            duration_ms = load_duration.as_millis(),
            track_dirty_pages, "snapshot load completed"
        );
        if with_list && listed {
            super::snapshot_prefault::report(&firecracker_log_path).await;
        }
        // A load without drive overrides opened the rootfs at the snapshot's path; point
        // the drive at the clone's file by name, so the state and a later snapshot of
        // this clone name its own path.
        let patch_start = std::time::Instant::now();
        if drive_overrides.is_none() {
            client
                .patch_drive(
                    "rootfs",
                    DrivePatch {
                        drive_id: "rootfs".to_string(),
                        path_on_host: Some(rootfs_path.display().to_string()),
                        rate_limiter: None,
                    },
                )
                .await
                .context("retargeting rootfs drive")?;
            info!(
                duration_ms = patch_start.elapsed().as_millis(),
                "disk patch completed"
            );
        }
        let patch_duration = patch_start.elapsed();

        // The balloon. A snapshot key says whether a device exists and not its
        // target, so the loaded VM holds the target of the run that made the
        // snapshot. A caller that named a target has it set here, while the guest
        // is paused: Firecracker raises the device's config-change interrupt and
        // the guest acts on it when it first runs, so it never runs at the other
        // run's target. A target that cannot be set ends the run through the kill
        // below. It is not a snapshot load failure, so a cache hit does not fall
        // back to a cold boot.
        // The VM's state then records what the VMM reports, whether or not a
        // target was set. The VMM is the authority on its device: the target can
        // be changed on the API socket after boot and nothing writes that to a
        // state file, so the snapshot's record, copied from one, can differ from
        // the device that was saved. The record is what this VM's cold boots
        // attach, its relaunch after a guest reboot among them. The same read
        // gives the free page reporting switch, which is the saved device's:
        // nothing sets it on a restored VM.
        let balloon_start = std::time::Instant::now();
        if let Some(target_mib) = balloon_target_mib {
            client
                .patch_balloon(BalloonUpdate {
                    amount_mib: target_mib,
                })
                .await
                .map_err(|error| balloon_target_failure(error, target_mib))?;
        }
        let device = client
            .balloon_device()
            .await
            .context("reading the restored VM's balloon device")?;
        vm_state.config.record_balloon(device);
        info!(
            duration_us = balloon_start.elapsed().as_micros(),
            balloon_mib = ?vm_state.config.balloon_mib,
            free_page_reporting = vm_state.config.balloon_free_page_reporting,
            set_by_caller = balloon_target_mib.is_some(),
            "balloon target settled on the restored VM"
        );

        // Failpoint: snapshot loaded and paused, network post-start done (pasta
        // and its published-port listeners are live), guest not yet running, PID
        // not yet published. This is the adversarial window a client can reach
        // the host listener in while nothing behind it can serve — held here so
        // a harness can drive that connect deterministically. The CH restore
        // path holds at the mirror-image point (post_start, pre resume).
        failpoint::hit_async("restore.post_network_pre_resume").await;

        // FCVM_KVM_TRACE: enable KVM ftrace around VM resume for debugging snapshot restore.
        let kvm_trace = if std::env::var("FCVM_KVM_TRACE").is_ok() {
            match crate::kvm_trace::KvmTrace::start(&vm_state.vm_id) {
                Ok(t) => {
                    info!("KVM trace started for VM resume");
                    Some(t)
                }
                Err(e) => {
                    warn!("FCVM_KVM_TRACE: could not start KVM trace: {}", e);
                    None
                }
            }
        } else {
            None
        };

        network.before_resume().await?;
        // Timing instrumentation: measure VM resume operation
        let resume_start = std::time::Instant::now();
        client
            .patch_vm_state(ApiVmState {
                state: "Resumed".to_string(),
            })
            .await
            .context("resuming VM after snapshot load")?;
        let resume_duration = resume_start.elapsed();
        info!(
            duration_ms = resume_duration.as_millis(),
            total_snapshot_ms = (load_duration + patch_duration + resume_duration).as_millis(),
            "VM resume completed"
        );

        // Mirror the exact restore-only vsock epoch into MMDS. The guest latches
        // the vsock generation that performed cookie cleanup and ignores the
        // snapshot-old MMDS value until this acknowledgement arrives. MUST be
        // after VM resume — Firecracker accepts PUT /mmds while paused but the
        // guest-visible MMDS data isn't updated until after resume.
        // A harness ends the VMM here, before the MMDS request.
        failpoint::hit_async("restore.post_resume_pre_mmds").await;
        // First, so that the clock below is the one of the put.
        let late_dns = match late_dns {
            Some(late) => late.await,
            None => None,
        };
        let mut mmds_latest = serde_json::json!({
            "restore-epoch": restore_epoch
        });
        for (key, value) in crate::utils::host_clock_fields(crate::utils::host_clock_now()) {
            mmds_latest[key] = serde_json::Value::String(value);
        }
        if let Some(ref ipv6) = clone_ipv6 {
            mmds_latest["clone-ipv6"] = serde_json::Value::String(ipv6.clone());
        }
        // The same eth0 MTU the restore-only vsock document carries.
        if let Some(mtu) = network_config.guest_mtu {
            mmds_latest["guest-mtu"] = serde_json::json!(mtu);
        }
        // The same gateway route the restore-only vsock document carries.
        if let Some(through_proxy) = network_config.gateway_through_egress_proxy {
            mmds_latest["gateway-through-egress-proxy"] = serde_json::json!(through_proxy);
        }
        // Read after `post_start`, which is what decides it.
        mmds_latest[GUEST_TCP_DIRECT_KEY] = serde_json::json!(network_config
            .guest_tcp_direct
            .load(std::sync::atomic::Ordering::Acquire));
        // The command the guest runs in the container before the restored VM is
        // published (`--on-restore`). The guest skips it when its container has not
        // started yet, which is every restore of a pre-start snapshot.
        if let Some(ref hook) = vm_state.config.restore_hook {
            mmds_latest["restore-hook"] = serde_json::Value::String(hook.clone());
        }
        // The same GPU list the restore-only vsock document carries.
        if !gpus.is_empty() {
            mmds_latest["gpus"] = serde_json::json!(gpus);
        }
        // The same huge page mode the restore-only vsock document carries.
        mmds_latest["transparent-hugepage"] = serde_json::Value::String(
            crate::commands::snapshot::restore_thp_mode(&vm_state.config.guest_thp),
        );
        // The same hold of the wall clock the restore-only vsock document carries.
        if hold_wall_clock {
            mmds_latest["hold-wall-clock"] = serde_json::json!(true);
        }
        // The same restoring-host identity the restore-only vsock document carries.
        identity.write_into(&mut mmds_latest);
        if let Some(dns) = late_dns {
            mmds_latest[GUEST_DNS_KEY] = guest_dns_field(&dns);
        }
        client
            .put_mmds(serde_json::json!({ "latest": mmds_latest }))
            .await
            .context("updating MMDS with restore-epoch")?;
        info!(
            restore_epoch = %restore_epoch,
            clone_ipv6 = ?clone_ipv6,
            "signaled fc-agent via MMDS"
        );

        // Stop KVM trace and dump results (captures resume + early VM execution)
        if let Some(trace) = kvm_trace {
            // Brief delay to capture initial KVM exits after resume
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            match trace.stop_and_dump() {
                Ok(path) => info!("KVM trace saved to {}", path),
                Err(e) => warn!("FCVM_KVM_TRACE: failed to save: {}", e),
            }
        }

        // Store fcvm process PID (not Firecracker PID)
        vm_state.pid = Some(std::process::id());

        // Track original vsock vm_id for future snapshots
        // When this VM is later snapshotted, clones need to use this original_vm_id
        // for the path redirect because vmstate.bin stores paths from this vm (the
        // vsock path among them only when the load could not override it)
        vm_state.config.original_vsock_vm_id = Some(restore_config.original_vm_id.clone());
        vm_state.config.source_vsock_socket_path = Some(restored_vsock_source_path(
            vsock_override.as_ref(),
            &restore_config.source_vsock_socket_path,
        ));

        // Update extra_disks in clone state with clone-local paths
        if !restore_config.extra_disks.is_empty() {
            vm_state.config.extra_disks = restore_config
                .extra_disks
                .iter()
                .map(|d| crate::state::types::ExtraDisk {
                    path: vm_dir.join(&d.filename).display().to_string(),
                    mount_path: d.mount_path.clone(),
                    read_only: d.read_only,
                })
                .collect();
        }

        // Post-resume liveness check (non-blocking): catch a Firecracker process that
        // already died during load/patch/resume. This used to be `sleep(200ms)` +
        // try_wait (fe4376b0) to detect restores of corrupt diff snapshots, but the
        // sleep could never catch what it aimed for: a panicking guest reboots (and
        // Firecracker exits) only ~1s after resume (`panic=1` boot arg), outside any
        // 200ms window — and since #630 narrowed cached-snapshot fallback to
        // Firecracker "Load snapshot error"s, this error is a hard failure anyway
        // (corrupt diffs are caught at CREATE time by the diff-size validation).
        // Delayed guest crashes are detected event-driven by every caller's positive
        // readiness gate: the output-connect wait (with its try_wait liveness poll)
        // in cmd_snapshot_run, --exec's vsock connect probe, and
        // verify_port_forwarding. Sleeping here bought nothing but 200ms per clone.
        if let Some(status) = vm_manager.try_wait()? {
            return Err(anyhow::Error::new(crate::uffd::failure::VmmExited(status)).context(
                "VM crashed immediately after snapshot restore. \
                 This can happen under heavy I/O load due to memory corruption during restore.",
            ));
        }

        // Persist process/network identity now; cmd_snapshot_run publishes the separate
        // lifecycle-ready barrier after it has transferred every setup owner and installed
        // the path-specific supervision resources.
        save_vm_state_with_network(state_manager, vm_state, network_config).await?;

        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(e) = post_start {
        // Before the kill: a VMM that is ending answers no request, and its own exit status
        // says whether its memory server's reason is still on the way (#3243).
        let e = with_a_failed_restores_vmm_exit(e, vm_manager.wait()).await;
        warn!(error = %format!("{e:#}"), "restore failed after Firecracker start; killing the process");
        if let Err(kill_err) = vm_manager.kill().await {
            warn!(error = %kill_err, "failed to kill Firecracker after restore failure");
        }
        cleanup_failed_clone_holder(&mut holder_child, "Firecracker restore failure").await;
        return Err(e);
    }

    // Wrap the fully-restored, resumed VmManager as the Firecracker backend. The restore
    // path is Firecracker-specific (snapshot format, external UFFD, patch_drive, MMDS
    // restore-epoch) and operates on the raw VmManager above; the caller holds it through
    // the hypervisor trait.
    Ok((
        FirecrackerBackend::from_vm_manager(vm_manager),
        holder_child,
    ))
}

/// `error` of a restore whose VMM had started, holding the VMM's exit when the VMM has ended
/// ([`crate::commands::snapshot::with_the_vmms_exit`]). A request the VMM answered with a
/// refusal came from a VMM that runs, so it is not waited for.
async fn with_a_failed_restores_vmm_exit(
    error: anyhow::Error,
    exit: impl std::future::Future<Output = Result<std::process::ExitStatus>>,
) -> anyhow::Error {
    let answered = error
        .chain()
        .any(|cause| cause.is::<crate::firecracker::api::ApiRefusal>());
    if answered {
        return error;
    }
    crate::commands::snapshot::with_the_vmms_exit(error, exit).await
}

/// Cloud Hypervisor's memory file in its snapshot directory (`memory-ranges`).
pub const CH_MEMORY_FILE: &str = "memory-ranges";

/// Fill a clone's Cloud Hypervisor restore directory from the snapshot's `ch/`, all but
/// `config.json`, which the caller rewrites.
///
/// The memory file is a symbolic link to the snapshot's, not a copy: the restore maps it
/// `MAP_PRIVATE` (`memory_restore_mode=copyonwrite`), and clones share its clean pages only when
/// they map the same inode. A reflink is a new inode with a page cache of its own, so every
/// clone would read every page from disk again (measured: a reflinked memory file answered
/// RDP 1.0 to 1.2 s after launch for one Windows clone, a shared one in 74 to 76 ms;
/// docs/fleet/windows-sandboxes.md, "Measurements"). A hard link cannot be used: the
/// snapshot directory is a btrfs subvolume and the clone's directory is not, and a link
/// across subvolumes is refused. The link is resolved once, when Cloud Hypervisor opens the
/// file during the restore, while the caller holds the snapshot's generation lock shared,
/// so it names the generation whose config and state were copied beside it; the mapping
/// then keeps that inode for the clone's life, whatever happens to the tag. The other files
/// (`state.json`) are small and reflinked.
async fn prepare_ch_restore_files(ch_dir: &Path, clone_ch_dir: &Path) -> Result<()> {
    let mut entries = tokio::fs::read_dir(ch_dir)
        .await
        .with_context(|| format!("reading CH snapshot dir {}", ch_dir.display()))?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let (src, dst) = (ch_dir.join(&name), clone_ch_dir.join(&name));
        if name == std::ffi::OsStr::new("config.json") {
            continue;
        }
        if name == std::ffi::OsStr::new(CH_MEMORY_FILE) {
            let src = std::path::absolute(&src)
                .with_context(|| format!("resolving {}", src.display()))?;
            tokio::fs::symlink(&src, &dst)
                .await
                .with_context(|| format!("linking {} to {}", dst.display(), src.display()))?;
            continue;
        }
        reflink_copy(&src, &dst)
            .await
            .with_context(|| format!("reflinking CH snapshot file {name:?}"))?;
    }
    Ok(())
}

/// The `--restore` argument of a clone: `clone_ch_dir` holds the snapshot's Cloud Hypervisor
/// files with the clone's own `config.json`.
///
/// - `memory_restore_mode=copyonwrite` maps the snapshot's memory file `MAP_PRIVATE` over
///   guest RAM, so nothing is read before the guest resumes and clones of one snapshot share
///   its clean pages through the page cache, as Firecracker's File backend does.
/// - `clock_restore_mode=preserve` resumes the guest's clock from its value at the snapshot.
///   Cloud Hypervisor's default (`advance`) adds the wall time since the snapshot, so a clone
///   of a day-old snapshot would start with CLOCK_MONOTONIC a day ahead and every armed timer
///   expired. fcvm sets a restored guest's wall clock itself (the restore epoch for a guest
///   with fc-agent, the namespace's clock line for a raw guest).
/// - `resume=false` restores paused, so the network post-start runs before the guest does.
fn ch_restore_args(clone_ch_dir: &Path) -> String {
    format!(
        "--restore source_url=file://{},memory_restore_mode=copyonwrite,\
         clock_restore_mode=preserve,resume=false",
        clone_ch_dir.display()
    )
}

/// What a failed `--restore` launch says. A Cloud Hypervisor without one of the options (a
/// release before v54.0 has no `copyonwrite`, and no release up to v55.0 has
/// `clock_restore_mode`) rejects it while it parses its arguments ("Error parsing
/// --restore"), before any VM exists, so that failure names the fix. Only a build named by
/// `FCVM_CLOUD_HYPERVISOR_BIN` or found on PATH can be one.
fn ch_restore_launch_error(error: anyhow::Error, ch_bin: &std::path::Path) -> anyhow::Error {
    if format!("{error:#}").contains("Error parsing --restore") {
        error.context(format!(
            "{} does not take the restore options fcvm passes (memory_restore_mode=copyonwrite, \
             clock_restore_mode=preserve); run `fcvm setup --cloud-hypervisor` to build the \
             pinned commit (rootfs-config.toml [cloud_hypervisor]), or set \
             FCVM_CLOUD_HYPERVISOR_BIN to such a build",
            ch_bin.display()
        ))
    } else {
        error
    }
}

/// Refuse a snapshot another Cloud Hypervisor build wrote.
///
/// Cloud Hypervisor's `state.json` is the serialized state of that build's devices, and
/// upstream promises compatibility only for live migration from the two previous releases.
/// `recorded` is what the VMM that wrote the snapshot printed for
/// `--version` ([`SnapshotMetadata::cloud_hypervisor_version`]), and `None` for a snapshot
/// from before fcvm recorded it, which one of the v52-based fork builds fcvm pinned
/// earlier wrote (a create that cannot name its VMM's build fails,
/// [`snapshot_cloud_hypervisor_version`]). Whether another build's state loads, and loads
/// correctly, is not something fcvm can tell from the file, so it restores a snapshot only
/// on the build that wrote it. `podman run` treats the refusal of a cached snapshot as an
/// unusable entry: it deletes it and boots fresh ([`CH_SNAPSHOT_OF_ANOTHER_BUILD`]).
///
/// [`SnapshotMetadata::cloud_hypervisor_version`]: crate::storage::SnapshotMetadata
pub(crate) const CH_SNAPSHOT_OF_ANOTHER_BUILD: &str =
    "a Cloud Hypervisor snapshot restores only on the build that wrote it";

pub(crate) fn ensure_ch_snapshot_written_by(
    recorded: Option<&str>,
    running: &str,
    ch_bin: &std::path::Path,
) -> Result<()> {
    match recorded {
        Some(recorded) if recorded == running => Ok(()),
        Some(recorded) => bail!(
            "this snapshot was written by `{recorded}` and this host runs `{running}` ({}): \
             {CH_SNAPSHOT_OF_ANOTHER_BUILD}. Create the snapshot again, or set \
             FCVM_CLOUD_HYPERVISOR_BIN to the build that wrote it",
            ch_bin.display()
        ),
        None => bail!(
            "this snapshot records no Cloud Hypervisor build, so an earlier Cloud Hypervisor \
             than `{running}` ({}) wrote it: {CH_SNAPSHOT_OF_ANOTHER_BUILD}. Create the \
             snapshot again",
            ch_bin.display()
        ),
    }
}

/// This host's Cloud Hypervisor, or an error when it is not the build that wrote the snapshot
/// (`recorded`, see [`ensure_ch_snapshot_written_by`]).
pub(crate) fn cloud_hypervisor_for_snapshot(recorded: Option<&str>) -> Result<std::path::PathBuf> {
    let ch_bin = find_cloud_hypervisor()?;
    let running = cloud_hypervisor_version(&ch_bin)
        .with_context(|| format!("{} failed `--version`", ch_bin.display()))?;
    ensure_ch_snapshot_written_by(recorded, &running, &ch_bin)?;
    Ok(ch_bin)
}

/// Whether `maps` (the text of a `/proc/<pid>/maps`) has a mapping of the file with inode
/// `ino` whose path ends in `file_name`. A file replaced after it was mapped reads back as
/// "<path> (deleted)".
fn maps_names_file(maps: &str, ino: u64, file_name: &str) -> bool {
    maps.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let inode = fields.nth(4).and_then(|inode| inode.parse::<u64>().ok());
        let path = line.trim_end();
        let path = path.strip_suffix(" (deleted)").unwrap_or(path);
        inode == Some(ino) && path.ends_with(file_name)
    })
}

/// Fail a restore whose VMM did not map the snapshot's memory file.
///
/// `memory_restore_mode=copyonwrite` falls back to reading the whole file into anonymous
/// memory, with one line in the VMM's log, when it judges the guest's RAM unsuitable (shared
/// or huge pages, hotplug, a passthrough device). The restored guest runs the same, but
/// every clone then holds a private copy of the whole guest (4,097 MiB against 840 MiB for
/// eight 4 GiB Windows clones) and reads it before it runs. fcvm configures none of those,
/// so a fallback is a defect to see at the restore, not in a host's memory a day later.
///
/// `memory_ino` is the file's inode as the caller read it before the VMM started
/// ([`memory_file_inode`]): the clone's memory file is a link into the snapshot, and a
/// snapshot replaced under its tag after the VMM mapped it would otherwise be compared with
/// the new file's inode.
fn ensure_ch_mapped_the_memory_file(
    vmm_pid: u32,
    memory_ino: u64,
    memory_file: &Path,
) -> Result<()> {
    let maps_path = format!("/proc/{vmm_pid}/maps");
    let maps = std::fs::read_to_string(&maps_path)
        .with_context(|| format!("reading {maps_path} to check the restored memory mapping"))?;
    if !maps_names_file(&maps, memory_ino, CH_MEMORY_FILE) {
        bail!(
            "Cloud Hypervisor (pid {vmm_pid}) restored without mapping {}: it copied the \
             guest's memory instead (its log says why, at \"falling back to copy\"), which \
             costs every clone a private copy of the whole guest",
            memory_file.display()
        );
    }
    Ok(())
}

/// The inode of the file `path` names, following a link.
fn memory_file_inode(path: &Path) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(path)
        .with_context(|| format!("reading {}", path.display()))?
        .ino())
}

/// Restore a Cloud Hypervisor VM from a snapshot (#632 P2).
///
/// The Cloud Hypervisor analogue of [`restore_from_snapshot`]. It reuses the shared clone
/// substrate (network/namespace/CoW disk/mount-redirect via [`prepare_clone_substrate`]),
/// then — instead of Firecracker's `LoadSnapshot` + `patch_drive` — launches
/// `cloud-hypervisor --restore` with [`ch_restore_args`], which says what each option is for.
/// CH reads its own `config.json`/`state.json`/memory ranges from that subdir; the disk
/// paths it embeds are redirected to the clone's CoW disk by the mount namespace (CH has no
/// `patch_drive`). The VM restores PAUSED (`resume=false`) so the network post-start runs
/// before [`Hypervisor::resume`], mirroring Firecracker.
///
/// A snapshot restores only on the Cloud Hypervisor build that wrote it
/// ([`cloud_hypervisor_for_snapshot`]), and the restore fails if the VMM copied the memory
/// file instead of mapping it ([`ensure_ch_mapped_the_memory_file`]). Mapped against copied,
/// measured on 4 GiB Windows clones: first desktop frame 2.2 to 2.6 s against 4.2 to 4.6 s
/// for one, 3.0 s against 8.7 s for eight at once, 845 MiB PSS each against 4,097 MiB.
/// The restored guest reconnects its
/// vsock channels and syncs its clock when the CALLER serves a restore-epoch over the
/// boot-plan vsock port (its restore-epoch watcher triggers `handle_clone_restore`).
pub async fn restore_from_snapshot_ch(
    params: RestoreParams<'_>,
    network: &mut dyn NetworkManager,
    state_manager: &StateManager,
    vm_state: &mut VmState,
) -> Result<RestoredVmm<crate::hypervisor::cloud_hypervisor::CloudHypervisorBackend>> {
    anyhow::ensure!(
        params.decision.confinement().is_none(),
        "confinement supports the Firecracker backend only"
    );
    use crate::hypervisor::cloud_hypervisor::CloudHypervisorBackend;
    use crate::hypervisor::{Hypervisor, ProcessSpec};

    let RestoreParams {
        decision,
        vm_id,
        vm_name,
        data_dir,
        disk_dir,
        socket_path,
        runtime_config: _, // the binary is find_cloud_hypervisor's: the configured build
        restore_config,
        network_config,
        restore_epoch: _,      // delivered by the caller's boot-plan vsock listener
        clone_ipv6: _,         // delivered to the guest via the boot-plan restore-epoch (caller)
        track_dirty_pages: _,  // CH has no dirty-page tracking
        firecracker_choice: _, // CH restores run find_cloud_hypervisor's binary
        balloon_target_mib,
        gpus,
        hold_wall_clock: _, // delivered by the caller's boot-plan vsock listener
        identity: _,        // delivered by the caller's boot-plan vsock listener
        late_dns: _,        // the same
        raw_ns_helper,
        record_disk_reads,
    } = params;
    if record_disk_reads.is_some() {
        bail!("only a Firecracker VM's disk reads can be recorded, and this one is Cloud Hypervisor's");
    }
    // Only the Firecracker restore attaches passthrough devices; `snapshot run` and
    // `podman run` refuse --gpu for this backend before getting here.
    if !gpus.is_empty() {
        bail!("a Cloud Hypervisor restore cannot attach passthrough devices ({gpus:?})");
    }
    arriving_disk_needs_a_vmm_that_waits(
        &restore_config.source_disk_path,
        vm_state.config.image_disk_path.as_deref(),
        false,
    )?;
    let vm_dir = disk_dir.join("disks");

    // CH's own snapshot files live in the `ch/` subdir (written by create_snapshot_ch).
    let snapshot_dir = restore_config
        .snapshot_dir
        .as_ref()
        .context("Cloud Hypervisor restore requires the snapshot directory")?;
    let ch_dir = snapshot_dir.join(CH_SNAPSHOT_SUBDIR);
    if !ch_dir.join("config.json").exists() {
        bail!(
            "Cloud Hypervisor snapshot incomplete: {} has no config.json",
            ch_dir.display()
        );
    }
    // Before any side effect: a snapshot another build wrote is refused, not loaded.
    let ch_bin = cloud_hypervisor_for_snapshot(restore_config.cloud_hypervisor_version.as_deref())?;

    // #608 guard (CH analogue of assert_vmstate_rootfs_covered): CH opens the disk paths
    // embedded in config.json directly (no patch_drive), so validate they are covered by the
    // mount redirect BEFORE prepare_clone_substrate's holder/disk side effects — an uncovered
    // writable path would be opened read-write against a sibling VM's disk and corrupt it.
    // Parsed once here and reused for the net-TAP rewrite below.
    let cfg_bytes = tokio::fs::read(ch_dir.join("config.json"))
        .await
        .context("reading CH snapshot config.json")?;
    let mut cfg: serde_json::Value =
        serde_json::from_slice(&cfg_bytes).context("parsing CH snapshot config.json")?;
    let source_dirs = assert_ch_config_disks_covered(
        &cfg,
        &restore_config.original_vm_id,
        restore_config.snapshot_vm_id.as_deref(),
    )?;
    assert_ch_config_vsock_source_matches(
        &cfg,
        &restore_config.source_vsock_socket_path,
        vm_state.config.guest,
    )?;

    // The clone's vsock base, which its copied config names (`point_ch_vsock_at`), so the
    // vsock path is overridden as a Firecracker load overrides it. A raw guest has none.
    let clone_vsock =
        if vm_state.config.guest.runs_fc_agent() {
            Some(vm_state.config.vsock_socket_path.clone().ok_or_else(|| {
                anyhow::anyhow!("clone {vm_id} has no recorded vsock socket path")
            })?)
        } else {
            None
        };

    // Shared substrate: network namespace / CoW disk / mount-redirect / extra disks.
    let mut substrate = prepare_clone_substrate(
        network,
        restore_config,
        &source_dirs,
        vm_id,
        data_dir,
        disk_dir,
        vm_state,
        LoadOverrides::Vsock,
        &decision,
    )
    .await?;

    // Cloud Hypervisor reads its restore config (disk/vsock/net) from the snapshot's `ch/`
    // dir. Disk + vsock paths are the source VM's and are redirected to the clone's by the
    // mount namespace, but a network TAP is a device NAME, not a path — the redirect can't
    // fix it, and the source's TAP doesn't exist in the clone's namespace. So copy `ch/`
    // into a clone-local dir (reflink: instant, shares blocks) and rewrite each net device
    // to the clone's TAP before restoring (the FC path does the equivalent via
    // LoadSnapshot's `network_overrides`). Copying also avoids mutating the shared snapshot,
    // which concurrent clones restore from.
    let clone_prepare: Result<(PathBuf, u64)> = async {
        // On the store: a reflink copy of the snapshot's files, its memory file among them.
        let clone_ch_dir = disk_dir.join("ch-restore");
        let _ = tokio::fs::remove_dir_all(&clone_ch_dir).await;
        crate::paths::ensure_dir_async(&clone_ch_dir)
            .await
            .context("creating CH restore directory")?;
        prepare_ch_restore_files(&ch_dir, &clone_ch_dir).await?;
        // `cfg` was read, parsed, and #608-validated above (before the substrate side effects).
        if let Some(socket) = clone_vsock.as_deref() {
            point_ch_vsock_at(&mut cfg, socket);
        }
        if let Some(nets) = cfg.get_mut("net").and_then(|v| v.as_array_mut()) {
            for net in nets.iter_mut() {
                if let Some(obj) = net.as_object_mut() {
                    obj.insert(
                        "tap".to_string(),
                        serde_json::Value::String(network_config.tap_device.clone()),
                    );
                }
            }
        }
        tokio::fs::write(
            clone_ch_dir.join("config.json"),
            serde_json::to_vec_pretty(&cfg).context("serializing CH restore config.json")?,
        )
        .await
        .context("writing CH restore config.json")?;

        // Read before the VMM starts, for the mapping check after the resume.
        let memory_ino = memory_file_inode(&clone_ch_dir.join(CH_MEMORY_FILE))?;
        Ok((clone_ch_dir, memory_ino))
    }
    .await;
    let (clone_ch_dir, memory_ino) = match clone_prepare {
        Ok(prepared) => prepared,
        Err(error) => {
            cleanup_failed_clone_holder(
                &mut substrate.holder_child,
                "preparing Cloud Hypervisor restore",
            )
            .await;
            return Err(error);
        }
    };
    let log_path = disk_dir.join("firecracker.log");
    let mut backend = CloudHypervisorBackend::new(
        vm_id.to_string(),
        socket_path.to_path_buf(),
        Some(log_path),
        decision.clone(),
    );

    // Restore paused, then resume after network post-start (mirrors the FC load/resume split).
    let restore_args = ch_restore_args(&clone_ch_dir);
    let ch_bin_shown = ch_bin.clone();
    let spec = ProcessSpec {
        binary: ch_bin,
        extra_args: Some(restore_args),
        vm_name: Some(vm_name.to_string()),
        namespace_id: substrate.namespace.namespace_id.clone(),
        holder_pid: substrate.holder_pid_for_post_start,
        user_namespace_path: substrate.namespace.user_namespace_path.clone(),
        net_namespace_path: substrate.namespace.net_namespace_path.clone(),
        mount_redirects: substrate.namespace.mount_redirects.clone(),
        keep_fds: substrate.namespace.keep_fds.clone(),
        tap_owner: None,
    };
    if let Err(error) = backend
        .spawn(&spec)
        .await
        .context("launching Cloud Hypervisor --restore")
    {
        let error = ch_restore_launch_error(error, &ch_bin_shown);
        let _ = backend.kill().await;
        cleanup_failed_clone_holder(
            &mut substrate.holder_child,
            "launching Cloud Hypervisor restore",
        )
        .await;
        return Err(error);
    }

    let mut holder_child = substrate.holder_child.take();
    // Everything after spawn runs in a fallible block so a failure kills the CH process
    // (callers may fall back to a fresh boot, so a half-restored process must not leak).
    let post_start = async {
        let vm_pid = backend.pid()?;
        let post_start_pid = substrate.holder_pid_for_post_start.unwrap_or(vm_pid);
        network
            .post_start(post_start_pid)
            .await
            .context("post-start network setup")?;

        // Mirror of the Firecracker restore hold: snapshot loaded and paused,
        // pasta's published-port listeners live, guest not yet running, PID not
        // yet published. See the Firecracker path for the full rationale.
        failpoint::hit_async("restore.post_network_pre_resume").await;

        // A raw guest learns it was restored, and the host's time, from the clock line its
        // namespace helper serves, which needs the namespace's 10.0.2.1 (added by
        // post_start) and has to be answering before the guest runs, whose agent polls it.
        if let Some(slot) = raw_ns_helper {
            let (user_ns, net_ns) = substrate
                .namespace
                .user_namespace_path
                .as_deref()
                .zip(substrate.namespace.net_namespace_path.as_deref())
                .context("a raw VM's namespace helper needs its rootless namespace")?;
            let rdp_port = vm_state
                .config
                .health_port
                .context("a raw VM's state names no health port")?;
            *slot = Some(
                crate::commands::vm::NsHelper::start(
                    user_ns, net_ns, vm_id, data_dir, rdp_port, &decision,
                )
                .await?,
            );
        }

        // The run's own balloon target, set while the VM is paused, as a Firecracker restore
        // sets it on the loaded VM: a pre-start snapshot is shared between targets.
        if let Some(target_mib) = balloon_target_mib {
            backend.set_balloon_target(target_mib).await?;
            // A Cloud Hypervisor clone's state is its balloon record (a Firecracker restore
            // reads its VMM's instead), and a snapshot of this clone copies it, so it must
            // name the target the clone runs at, not the one the snapshot recorded.
            vm_state.config.balloon_mib = Some(target_mib);
        }

        network.before_resume().await?;
        backend
            .resume()
            .await
            .context("resuming Cloud Hypervisor after restore")?;
        // Cloud Hypervisor raises no vsock transport reset on a restore, so the agent
        // learns of it from this connection instead of its poll (#2191). The restore
        // document is already on the host's boot-plan listener.
        match vm_state.config.vsock_socket_path.clone() {
            Some(vsock_socket) => {
                let nudged =
                    tokio::task::spawn_blocking(move || nudge_restored_guest(&vsock_socket)).await;
                match nudged {
                    Ok(Ok(())) => debug!(vm_id = %vm_id, "nudged the restored guest"),
                    Ok(Err(error)) => warn!(
                        vm_id = %vm_id,
                        error = %format!("{error:#}"),
                        "the restore nudge failed; the agent's backstop poll finds the restore"
                    ),
                    Err(error) => warn!(vm_id = %vm_id, %error, "the restore nudge task failed"),
                }
            }
            None => warn!(vm_id = %vm_id, "no vsock socket recorded; the restore is not nudged"),
        }
        // The resume is answered once the restore has finished, so the mapping is there now
        // if it ever will be.
        ensure_ch_mapped_the_memory_file(vm_pid, memory_ino, &clone_ch_dir.join(CH_MEMORY_FILE))?;

        vm_state.pid = Some(std::process::id());
        // Future snapshots of this clone must redirect using the original vsock vm_id.
        vm_state.config.original_vsock_vm_id = Some(restore_config.original_vm_id.clone());
        // A snapshot of this clone names the socket its config names: its own.
        vm_state.config.source_vsock_socket_path = Some(
            clone_vsock
                .clone()
                .unwrap_or_else(|| restore_config.source_vsock_socket_path.clone()),
        );
        if !restore_config.extra_disks.is_empty() {
            vm_state.config.extra_disks = restore_config
                .extra_disks
                .iter()
                .map(|d| crate::state::types::ExtraDisk {
                    path: vm_dir.join(&d.filename).display().to_string(),
                    mount_path: d.mount_path.clone(),
                    read_only: d.read_only,
                })
                .collect();
        }

        // Liveness (non-blocking): catch a CH process that already died during
        // restore/resume. Same rationale as the Firecracker path above — delayed
        // guest crashes are detected event-driven by the caller's readiness gates,
        // so there is nothing a fixed post-resume sleep can catch that they don't.
        if let Some(status) = backend.try_wait()? {
            bail!(
                "Cloud Hypervisor crashed immediately after snapshot restore (exit status: {:?})",
                status
            );
        }

        // Lifecycle readiness is published by cmd_snapshot_run after setup ownership and
        // supervision are complete, not by this lower-level restore primitive.
        save_vm_state_with_network(state_manager, vm_state, network_config).await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(e) = post_start {
        warn!(error = %format!("{e:#}"), "CH restore failed after launch; killing the process");
        if let Err(kill_err) = backend.kill().await {
            warn!(error = %kill_err, "failed to kill Cloud Hypervisor after restore failure");
        }
        cleanup_failed_clone_holder(&mut holder_child, "Cloud Hypervisor restore failure").await;
        return Err(e);
    }

    Ok((backend, holder_child))
}

/// Core snapshot creation logic with automatic diff snapshot support.
///
/// This handles the common operations for both user snapshots (`fcvm snapshot create`)
/// and system snapshots (podman cache). The caller is responsible for:
/// - Getting the Firecracker client
/// - Building the SnapshotConfig with correct metadata
/// - Lock handling (if needed)
///
/// **Diff Snapshot Behavior:**
/// - If no base exists and no parent provided: Full snapshot
/// - If no base exists but parent provided: Copy parent's memory.bin (reflink), then Diff
/// - If base exists: Diff snapshot, merge onto existing base
/// - Result is always a complete memory.bin
///
/// Make `dest`, which must not exist, a reflink of `source`. btrfs refuses a clone between a
/// nodatacow file and a copy-on-write one, so `dest` takes the source's flag, whatever its
/// directory gives new files.
pub(crate) async fn reflink_copy(source: &Path, dest: &Path) -> Result<()> {
    let (from, to) = (source.to_path_buf(), dest.to_path_buf());
    // The ioctl walks every extent of the source.
    let result =
        tokio::task::spawn_blocking(move || crate::storage::disk::reflink_file(&from, &to))
            .await
            .context("reflink copy task panicked")?;
    result.with_context(|| {
        let why = if std::fs::symlink_metadata(source).is_err() {
            ": reading its source"
        } else {
            " - a filesystem that can share blocks between files (btrfs) is required"
        };
        format!(
            "Reflink copy failed ({} -> {}){why}",
            source.display(),
            dest.display()
        )
    })
}

/// The `disks` directory of the VM being snapshotted, from its rootfs path: the VM's own
/// record of where its disks are (`<disk dir>/disks/<rootfs>`), so a VM an older build
/// started under another layout is found. A rootfs outside a `disks` directory named by the
/// VM's id falls back to where this build puts a VM's disks (`paths::vm_disk_dir`).
fn runtime_disks_of(disk_path: &Path, vm_id: &str) -> PathBuf {
    disk_path
        .parent()
        .filter(|disks| disks.file_name().is_some_and(|name| name == "disks"))
        .filter(|disks| {
            disks
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == vm_id)
        })
        .map_or_else(
            || paths::vm_disk_dir(vm_id).join("disks"),
            Path::to_path_buf,
        )
}

/// Reflink the rootfs + any extra disks into the temp snapshot dir (instant btrfs CoW).
/// Shared by the Firecracker and Cloud Hypervisor snapshot-create paths; the caller must
/// have the VM paused so the disk image matches the captured memory.
async fn reflink_disks_to_snapshot(
    disk_path: &Path,
    snapshot_config: &crate::storage::snapshot::SnapshotConfig,
    temp_snapshot_dir: &Path,
    commit_free: bool,
) -> Result<()> {
    failpoint::fails("snapshot.disk_copy")?;
    let disk_dir = crate::storage::snapshot::snapshot_disk_dir(temp_snapshot_dir);
    let runtime_disks = runtime_disks_of(disk_path, &snapshot_config.vm_id);
    // `commit_free` (--memory-dir): disks with few extents are reflinked into an ordinary
    // directory, which commits no transaction (REFLINK_MAX_EXTENTS), and a clone of the
    // snapshot reflinks them again, since an ordinary directory cannot be snapshotted.
    let reflink_into_dir = commit_free && {
        let mut files = vec![disk_path.to_path_buf()];
        files.extend(
            snapshot_config
                .metadata
                .extra_disks
                .iter()
                .map(|d| runtime_disks.join(&d.filename)),
        );
        tokio::task::spawn_blocking(move || {
            crate::storage::disk::files_are_cheaper_to_reflink(&files)
        })
        .await
        .context("extent count task panicked")?
    };
    // A VM whose disk directory is a subvolume (a restored clone's is a snapshot of its snapshot's
    // disk/) has it snapshotted whole: one transaction commit, while the VM is paused, where a
    // reflink of the root disk costs one reference per extent.
    if let (Some(src), Some(root_name)) = (disk_path.parent(), disk_path.file_name()) {
        if src == runtime_disks && !reflink_into_dir {
            let keep: Vec<String> = snapshot_config
                .metadata
                .extra_disks
                .iter()
                .map(|d| d.filename.clone())
                .collect();
            let started = std::time::Instant::now();
            if crate::storage::disk::snapshot_disk_subvolume(src, &disk_dir, root_name, &keep)
                .await?
            {
                info!(snapshot = %snapshot_config.name, snapshot_ms = started.elapsed().as_millis() as u64,
                    "snapshotted the VM's disk subvolume");
                return Ok(());
            }
        }
    }
    if reflink_into_dir {
        crate::paths::ensure_dir_async(&disk_dir)
            .await
            .context("creating the snapshot's disk directory")?;
    } else {
        crate::storage::disk::create_dir_or_subvolume(&disk_dir)
            .await
            .context("creating the snapshot's disk directory")?;
    }
    reflink_copy(disk_path, &disk_dir.join("disk.raw")).await?;
    for extra_disk in &snapshot_config.metadata.extra_disks {
        let source = runtime_disks.join(&extra_disk.filename);
        let dest = disk_dir.join(&extra_disk.filename);
        reflink_copy(&source, &dest)
            .await
            .with_context(|| format!("copying extra disk {}", extra_disk.filename))?;
    }
    Ok(())
}

/// Give `temp_dir` the name `final_dir` in one step. A directory that had the name is at
/// `temp_dir` then, under the staging record of the create, and is removed from there. Killed
/// anywhere, a create leaves `final_dir` the generation before or the one after, whole, and
/// at most a staging directory that the next sweep removes.
pub(crate) async fn atomic_replace_dir(temp_dir: &Path, final_dir: &Path) -> Result<()> {
    failpoint::hit_async("snapshot.install.pre_rename").await;
    replace_dir(temp_dir, final_dir).await
}

/// Whether the snapshot directory `dir` is an incomplete one. One whose config cannot be looked
/// up is not: a create would remove a whole snapshot.
fn has_no_config(dir: &Path) -> bool {
    matches!(dir.join("config.json").try_exists(), Ok(false))
}

/// Root's snapshot in a store another user owns is that user's before it has its name
/// (#2839, `storage::handover`).
pub(crate) async fn hand_over_staged(temp_dir: &Path, final_dir: &Path) -> Result<()> {
    let (temp_dir, final_dir) = (temp_dir.to_path_buf(), final_dir.to_path_buf());
    tokio::task::spawn_blocking(move || {
        crate::storage::handover::hand_staged_dir(&temp_dir, &final_dir)
    })
    .await
    .context("the snapshot hand-over task panicked")?
}

/// The rename, and nothing else that can fail: a VM that moves has ended. Whoever calls it has
/// called [`hand_over_staged`].
async fn replace_dir(temp_dir: &Path, final_dir: &Path) -> Result<()> {
    if final_dir.exists() {
        crate::utils::rename_exchange(temp_dir, final_dir)
            .context("putting the snapshot in the place of the one before it")?;
        failpoint::hit_async("snapshot.install.post_rename").await;
        if let Err(error) = crate::storage::disk::remove_snapshot_dir(temp_dir).await {
            warn!(path = %temp_dir.display(), %error, "the replaced snapshot was not removed; the next launch removes it");
        }
    } else {
        tokio::fs::rename(temp_dir, final_dir)
            .await
            .context("renaming temp snapshot to final location")?;
        failpoint::hit_async("snapshot.install.post_rename").await;
    }
    Ok(())
}

/// Mark a snapshot create running in the directory that holds `snapshot_dir`, for as long
/// as the returned value lives: a clone that starts meanwhile reflinks a small disk rather
/// than take a subvolume snapshot whose commit waits out this create's (#2301,
/// `storage::creates_in_flight`). A mark that cannot be made only costs those clones the
/// wait, so it is logged and the create goes on.
fn mark_create_in_flight(
    snapshot_dir: &Path,
) -> Option<crate::storage::creates_in_flight::CreateInFlight> {
    let snapshots_dir = snapshot_dir.parent()?;
    // The first create of a store makes the directory that holds the snapshots.
    let _ = crate::paths::ensure_dir(snapshots_dir);
    crate::storage::creates_in_flight::mark_create_in_flight(snapshots_dir)
        .map_err(|error| {
            debug!(dir = %snapshots_dir.display(), %error, "could not mark the snapshot create in flight")
        })
        .ok()
}

/// Limit concurrent snapshot creation to prevent dirty_ratio writeback throttling.
///
/// Each full snapshot writes the VM's memory to page cache, up to its configured size (default
/// 1 GiB). The default Firecracker build leaves all-zero pages as holes and writes only the rest.
/// The Linux kernel throttles ALL writers when dirty pages exceed `dirty_ratio` (typically
/// 20% of RAM). On a 125GB machine with default dirty_ratio=20%, that's 25GB.
/// When 150 VMs snapshot simultaneously (CI SnapshotEnabled mode), total dirty pages
/// cause the kernel to force synchronous writeback, stalling each snapshot for 100+ seconds.
///
/// With a semaphore of 10, peak dirty pages stay low enough that snapshots complete
/// at memory speed (~1s each) without triggering kernel writeback throttling.
static SNAPSHOT_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();

fn snapshot_semaphore() -> &'static Semaphore {
    SNAPSHOT_SEMAPHORE.get_or_init(|| {
        let permits = std::env::var("FCVM_SNAPSHOT_CONCURRENCY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(10);
        Semaphore::new(permits)
    })
}

/// Build a SnapshotConfig from VmState. Single source of truth for snapshot metadata.
///
/// Both user-triggered snapshots (`fcvm snapshot create`) and cache snapshots
/// (pre-start/startup) use this to ensure consistent metadata. The key fields
/// that must stay in sync — `original_vsock_vm_id`, network config, health check
/// URL, etc. — all come from VmState.
///
/// Callers provide volume and extra_disk configs because those are stored in
/// different formats (VolumeConfig vs SnapshotVolumeConfig, ExtraDisk vs
/// SnapshotExtraDisk) and the conversion depends on context.
///
/// `firecracker_pid` is the VM's VMM process, when the caller can name it; the snapshot
/// records the executable it runs (see [`snapshot_firecracker_bin`]) or, for Cloud
/// Hypervisor, the build that executable is (see [`snapshot_cloud_hypervisor_version`]).
pub fn build_snapshot_config(
    vm_state: &VmState,
    snapshot_key: &str,
    snapshot_type: crate::storage::SnapshotType,
    snapshot_dir: &std::path::Path,
    volumes: Vec<crate::storage::SnapshotVolumeConfig>,
    extra_disks: Vec<crate::storage::SnapshotExtraDisk>,
    firecracker_pid: Option<u32>,
) -> Result<crate::storage::SnapshotConfig> {
    let original_vsock_vm_id = vm_state
        .config
        .original_vsock_vm_id
        .clone()
        .unwrap_or_else(|| vm_state.vm_id.clone());
    let source_vsock_socket_path = vm_state
        .config
        .source_vsock_socket_path
        .as_ref()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "running VM {} has no recorded VMM source vsock socket path",
                vm_state.vm_id
            )
        })?
        .clone();
    anyhow::ensure!(
        source_vsock_socket_path.is_absolute(),
        "running VM {} has non-absolute VMM source vsock socket path {}",
        vm_state.vm_id,
        source_vsock_socket_path.display()
    );
    anyhow::ensure!(
        source_vsock_socket_path.file_name() == Some(std::ffi::OsStr::new("vsock.sock"))
            && source_vsock_socket_path.parent().is_some()
            && source_vsock_socket_path.parent() != Some(Path::new("/")),
        "running VM {} has invalid VMM source vsock socket path {}; expected an absolute \
         path named vsock.sock under a dedicated directory",
        vm_state.vm_id,
        source_vsock_socket_path.display()
    );

    // A VM started by an fcvm from before the container start notification has an
    // fc-agent that never reports its container's start after a restore. Its snapshot
    // would restore clones that are never healthy, and loading it would be refused.
    // A limited VM's state records its limit in place of the version, so one with neither
    // may also be a limited VM's that an older fcvm rewrote without the limit.
    let container_start_version = match (
        &vm_state.config.host_loopback_ports,
        vm_state.config.container_start_version,
    ) {
        (Some(_), _) => crate::storage::snapshot::SNAPSHOT_LIMITED_CONTAINER_START_VERSION,
        (None, Some(version)) => version,
        (None, None) => anyhow::bail!(
            "VM {} was started by an fcvm whose fc-agent does not report its container's \
             start, so clones restored from a snapshot of it would never be reported \
             healthy, or an older fcvm rewrote its state and dropped its \
             --host-loopback-ports; restart it with this fcvm and snapshot it then",
            vm_state.vm_id
        ),
    };

    let firecracker_bin = snapshot_firecracker_bin(vm_state, firecracker_pid);
    Ok(crate::storage::SnapshotConfig {
        name: snapshot_key.to_string(),
        vm_id: vm_state.vm_id.clone(),
        generation_id: uuid::Uuid::new_v4(),
        network_boundary_version: crate::storage::snapshot::SNAPSHOT_NETWORK_BOUNDARY_VERSION,
        container_start_version,
        guest_protocols: vm_state.config.guest_protocols.clone(),
        original_vsock_vm_id: Some(original_vsock_vm_id),
        source_vsock_socket_path,
        parent_snapshot: None, // Set by create_snapshot_core after determining diff base
        overlay_of: None,
        // Set by create_podman_snapshot, the only caller whose snapshot holds the
        // content of a cache key. `snapshot create` captures a live VM, not a config.
        content_key: None,
        memory_path: snapshot_dir.join("memory.bin"),
        vmstate_path: snapshot_dir.join("vmstate.bin"),
        disk_path: crate::storage::snapshot::snapshot_disk_dir(snapshot_dir).join("disk.raw"),
        disk_extents: None,
        free_ranges: None,
        created_at: jiff::Timestamp::now(),
        snapshot_type,
        // Prod builder always produces Full snapshots; the disk-only path (P2)
        // sets DiskOnly in create_disk_only_snapshot_core.
        kind: crate::storage::SnapshotKind::Full,
        metadata: crate::storage::SnapshotMetadata {
            image: vm_state.config.image.clone(),
            vcpu: vm_state.config.vcpu,
            memory_mib: vm_state.config.memory_mib,
            // The proxies are not recorded: each restore gives the guest its own run's
            // (`RestoreIdentity::proxy`), and a snapshot is a cache entry other callers
            // restore, which must not hold one caller's proxy URL.
            // Its place at a proxy is recorded by the one create that leaves it to a restore
            // (`snapshot create --move`).
            network_config: crate::network::NetworkConfig {
                http_proxy: None,
                https_proxy: None,
                proxy: None,
                ..vm_state.config.network.clone()
            },
            volumes,
            health_check_url: vm_state.config.health_check_url.clone(),
            health_check_timeout: vm_state.config.health_check_timeout,
            restore_hook: vm_state.config.restore_hook.clone(),
            guest_thp: vm_state.config.guest_thp.clone(),
            guest_thp_restore: vm_state.config.guest_thp_restore,
            clock_hold_restore: vm_state.config.clock_hold_restore,
            dns_override: vm_state.config.dns_override.clone(),
            hugepages: vm_state.config.hugepages,
            host_thp: vm_state.config.host_thp,
            extra_disks,
            pmem_devices: vm_state.config.pmem_devices.clone(),
            nfs_shares: vm_state.config.nfs_shares.clone(),
            username: vm_state.config.username.clone(),
            user: vm_state.config.user.clone(),
            port_mappings: vm_state.config.port_mappings.clone(),
            published_guest_ports: Some(vm_state.config.guest_ports()),
            forward_localhost: vm_state.config.forward_localhost.clone(),
            host_loopback_ports: vm_state.config.host_loopback_ports.clone(),
            network_mode: vm_state.config.network_mode,
            ipv6_prefix: vm_state.config.ipv6_prefix.clone(),
            tty: vm_state.config.tty,
            interactive: vm_state.config.interactive,
            kernel_profile: vm_state.config.kernel_profile.clone(),
            host_kernel: crate::setup::rootfs::guest_kvm_host_kernel(
                vm_state.config.kernel_profile.as_deref(),
            )?,
            host_cpu: crate::utils::amd_host_cpu(),
            image_mode: vm_state.config.image_mode.clone(),
            image_disk_path: vm_state.config.image_disk_path.clone(),
            image_disk_identity: vm_state.config.image_disk_identity.clone(),
            image_disk_pmem: vm_state.config.image_disk_pmem,
            hypervisor: vm_state.config.hypervisor,
            firecracker_version: firecracker_bin
                .as_deref()
                .and_then(firecracker_version_line),
            firecracker_bin,
            cloud_hypervisor_version: snapshot_cloud_hypervisor_version(vm_state, firecracker_pid)?,
            balloon_mib: vm_state.config.balloon_mib,
            balloon_free_page_reporting: vm_state.config.balloon_free_page_reporting,
            drive_queues: vm_state.config.drive_queues,
            // Read from the guest by `create_snapshot_core`, just before the pause.
            page_reporting_order: None,
            parked_gpus: 0,
            guest: vm_state.config.guest,
            health_port: vm_state.config.health_port,
            firmware: vm_state.config.firmware.clone(),
        },
    })
}

/// The Firecracker binary a snapshot of `vm_state` records.
///
/// The executable the VM's Firecracker process runs comes first: it is the binary
/// that writes the snapshot, and it covers VMs booted before VmConfig recorded a
/// binary. When that executable was deleted or replaced after the process started,
/// no path names it any more, and the path the state recorded at launch now names a
/// different file, so nothing is recorded. The launch path is used only when the
/// process's executable cannot be read at all. Cloud Hypervisor VMs record none.
fn snapshot_firecracker_bin(vm_state: &VmState, firecracker_pid: Option<u32>) -> Option<PathBuf> {
    if vm_state.config.hypervisor != crate::hypervisor::Backend::Firecracker {
        return None;
    }
    match firecracker_pid.map(running_executable) {
        Some(RunningExecutable::Path(exe)) => Some(exe),
        Some(RunningExecutable::Replaced) => None,
        Some(RunningExecutable::Unreadable) | None => vm_state.config.firecracker_bin.clone(),
    }
}

/// The first line `bin` prints for `--version`. It is recorded for `fcvm snapshot check`, and
/// no restore reads it, so a build that does not answer leaves it out.
fn firecracker_version_line(bin: &Path) -> Option<String> {
    let output = crate::version_cache::version_output(bin)
        .inspect_err(|error| warn!(bin = %bin.display(), error = %format!("{error:#}"), "the snapshot does not record its Firecracker's version"))
        .ok()?;
    output.lines().next().map(|line| line.trim().to_string())
}

/// The Cloud Hypervisor build a snapshot of `vm_state` records: what the executable of the
/// VM's VMM process prints for `--version`, which a restore compares with its own build
/// ([`ensure_ch_snapshot_written_by`]). Without a process to ask, it is the build this host
/// resolves. Firecracker VMs record none.
///
/// A Cloud Hypervisor VM whose build cannot be named fails the create, before anything is
/// paused: its executable was replaced after it started (so no path names the build that is
/// running), or does not answer `--version`. A snapshot written without the record would be
/// one no restore accepts.
fn snapshot_cloud_hypervisor_version(
    vm_state: &VmState,
    vmm_pid: Option<u32>,
) -> Result<Option<String>> {
    if vm_state.config.hypervisor != crate::hypervisor::Backend::CloudHypervisor {
        return Ok(None);
    }
    let bin = match vmm_pid.map(running_executable) {
        Some(RunningExecutable::Path(exe)) => exe,
        Some(RunningExecutable::Unreadable) | None => find_cloud_hypervisor()
            .context("finding the Cloud Hypervisor build to record in the snapshot")?,
        Some(RunningExecutable::Replaced) => bail!(
            "VM {} runs a Cloud Hypervisor whose binary was replaced after it started, so the \
             build that would write this snapshot cannot be named and no restore would \
             accept it; restart the VM on the current build, then snapshot it",
            vm_state.vm_id
        ),
    };
    ch_version_for_snapshot(&bin, cloud_hypervisor_version(&bin)).map(Some)
}

/// The version to record, or why there is none.
fn ch_version_for_snapshot(bin: &Path, version: Option<String>) -> Result<String> {
    version.with_context(|| {
        format!(
            "{} failed `--version`, so the build that would write this snapshot cannot be \
             named and no restore would accept it",
            bin.display()
        )
    })
}

/// What /proc/<pid>/exe says about the executable a process runs.
enum RunningExecutable {
    /// The file the process runs, still at this path.
    Path(PathBuf),
    /// Deleted or replaced after the process started; the link reads back as
    /// "<path> (deleted)".
    Replaced,
    /// The link could not be read (no such process, or no permission).
    Unreadable,
}

fn running_executable(pid: u32) -> RunningExecutable {
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(exe) if exe.to_string_lossy().ends_with(" (deleted)") => RunningExecutable::Replaced,
        Ok(exe) => RunningExecutable::Path(exe),
        Err(_) => RunningExecutable::Unreadable,
    }
}

/// PID of the process listening on a VMM API socket, as seen from this process.
pub(crate) async fn api_socket_peer_pid(socket_path: &Path) -> Option<u32> {
    let stream = tokio::net::UnixStream::connect(socket_path).await.ok()?;
    let pid = stream.peer_cred().ok()?.pid()?;
    u32::try_from(pid).ok().filter(|pid| *pid > 0)
}

/// Convert VolumeConfig objects to SnapshotVolumeConfig for snapshot metadata.
pub fn volume_configs_to_snapshot(
    volume_configs: &[crate::volume::VolumeConfig],
) -> Vec<crate::storage::SnapshotVolumeConfig> {
    volume_configs
        .iter()
        .map(|v| crate::storage::SnapshotVolumeConfig {
            host_path: v.host_path.clone(),
            guest_path: v.guest_path.to_string_lossy().to_string(),
            read_only: v.read_only,
            vsock_port: v.port,
            portable: v.portable,
        })
        .collect()
}

/// Convert VmState extra_disks to SnapshotExtraDisk for snapshot metadata.
///
/// Only includes disks inside the VM's disk directory (disk-dir disks).
/// External --disk files are at arbitrary host paths and don't need copying
/// into the snapshot — clones access them directly.
pub fn extra_disks_to_snapshot(vm_state: &VmState) -> Vec<crate::storage::SnapshotExtraDisk> {
    let vm_data_dir = vm_state.vm_disk_dir();
    let vm_data_prefix = vm_data_dir.to_string_lossy().to_string();
    vm_state
        .config
        .extra_disks
        .iter()
        .filter(|disk| disk.path.starts_with(&vm_data_prefix))
        .filter_map(|disk| {
            let filename = std::path::Path::new(&disk.path)
                .file_name()?
                .to_str()?
                .to_string();
            let index = filename
                .strip_prefix("disk-dir-")
                .and_then(|s| s.strip_suffix(".raw"))
                .unwrap_or("0");
            let drive_id = format!("disk{}", index);
            Some(crate::storage::SnapshotExtraDisk {
                filename,
                mount_path: disk.mount_path.clone(),
                read_only: disk.read_only,
                drive_id,
            })
        })
        .collect()
}

/// Acquire per-VM snapshot lock.
///
/// Serializes all snapshot operations on the same Firecracker VM.
/// Callers MUST hold this lock across the entire snapshot operation (including
/// reading the VM state to determine the parent snapshot key — otherwise a
/// concurrent startup snapshot can reset the KVM dirty bitmap while we hold
/// a stale parent reference, producing a corrupt merged snapshot).
///
/// disk_path is like `.../vm-disks/{vm_id}/disks/rootfs.raw` — lock is placed
/// in the vm_id directory.
///
/// A snapshot holds it from its read of the VM's balloon to its save, and
/// `fcvm balloon` takes it to set a target, so the target cannot change in between.
/// Await a lock wait unless `cancel` fires first, which fails with an error naming `what`.
///
/// A dropped lock wait holds nothing: each lock is an open `File` the future owns, so
/// dropping it gives back whatever it had taken.
pub async fn unless_cancelled<T>(
    cancel: Option<&tokio_util::sync::CancellationToken>,
    what: &str,
    wait: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let Some(cancel) = cancel else {
        return wait.await;
    };
    tokio::select! {
        result = wait => result,
        _ = cancel.cancelled() => anyhow::bail!("cancelled while waiting for {what}"),
    }
}

/// The per-VM snapshot lock of the VM whose runtime directory is `vm_runtime_dir`, waiting
/// for it. Every taker passes the directory the VM's state records
/// ([`crate::state::VmState::vm_runtime_dir`]), which is the one the VM's own fcvm started
/// it in, so all of them open one file ([`vm_snapshot_lock_path`]).
pub async fn acquire_vm_snapshot_lock(vm_runtime_dir: &Path) -> Result<std::fs::File> {
    lock_vm_snapshots(vm_runtime_dir, None)
        .await?
        .context("the wait for the per-VM snapshot lock ended without the lock")
}

/// The per-VM snapshot lock for a caller that must not wait out a long snapshot:
/// None when another holder still has it after `wait`.
///
/// `fcvm balloon` takes it to set a target, and a snapshot of a large VM holds
/// the lock for minutes.
pub async fn acquire_vm_snapshot_lock_within(
    vm_runtime_dir: &Path,
    wait: std::time::Duration,
) -> Result<Option<std::fs::File>> {
    lock_vm_snapshots(vm_runtime_dir, Some(std::time::Instant::now() + wait)).await
}

/// The per-VM snapshot lock's file: `snapshot.lock` in the VM's runtime directory.
///
/// It was in the VM's disk directory, `vm-disks/<bucket>/<vm_id>` on the store, where its
/// create at every start joined the running btrfs transaction and waited for the commit a
/// clone's subvolume snapshot starts. In the runtime directory (tmpfs) nothing waits. The
/// lock lives as long as the VM: teardown removes the runtime directory with the VM.
pub fn vm_snapshot_lock_path(vm_runtime_dir: &Path) -> PathBuf {
    vm_runtime_dir.join("snapshot.lock")
}

async fn lock_vm_snapshots(
    vm_runtime_dir: &Path,
    give_up_at: Option<std::time::Instant>,
) -> Result<Option<std::fs::File>> {
    let lock_path = vm_snapshot_lock_path(vm_runtime_dir);
    let lock_file = open_lock_file(&lock_path)
        .with_context(|| format!("creating snapshot lock: {}", lock_path.display()))?;
    let mut noted_wait = false;
    // A holder that is about to let go (a restore publishing its clone holds this for a
    // few milliseconds) is not waited out in 100 ms steps: the wait starts short and
    // doubles up to that.
    let mut pause = std::time::Duration::from_millis(2);
    loop {
        match lock_file.try_lock().map_err(std::io::Error::from) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if give_up_at.is_some_and(|at| std::time::Instant::now() >= at) {
                    return Ok(None);
                }
                if !noted_wait {
                    failpoint::note("lock.wait", lock_path.display());
                    noted_wait = true;
                }
                debug!("waiting for per-VM snapshot lock");
                let left = give_up_at
                    .map(|at| at.saturating_duration_since(std::time::Instant::now()))
                    .unwrap_or(pause);
                tokio::time::sleep(pause.min(left)).await;
                pause = (pause * 2).min(std::time::Duration::from_millis(100));
            }
            Err(e) => {
                return Err(anyhow::anyhow!("acquiring per-VM snapshot lock: {}", e));
            }
        }
    }
    debug!(lock = %lock_path.display(), "acquired per-VM snapshot lock");
    Ok(Some(lock_file))
}

/// How long `snapshot create` waits for the per-VM snapshot lock of a restored clone whose
/// owner has the acknowledgement and has not published the lifecycle.
///
/// The owner holds the lock for exactly that stretch (`cmd_snapshot_run_inner`), through
/// its output handshake and its port check, so that a snapshot does not pause the guest
/// under them. The port check is bounded (about 5 s per port) and the stretch measured
/// 7 ms on a 1 GiB guest, but the output handshake has no bound of its own: it ends when
/// the guest reconnects its output, the VMM exits or the owner is signalled. A guest that
/// stays up and never reconnects would hold a create for ever, so the create gives up here
/// with an error that says what it was waiting for.
pub(crate) const RESTORE_PUBLICATION_LIMIT: std::time::Duration =
    std::time::Duration::from_secs(60);

/// Whether the owner of this restored VM is between the acknowledgement and its lifecycle
/// publication, which is when it holds the per-VM snapshot lock.
fn restore_publication_pending(state: &VmState) -> bool {
    state.config.process_type == Some(crate::state::ProcessType::Clone)
        && state.restore_acknowledged
        && !state.lifecycle_ready
        && !matches!(state.status, VmStatus::Failed)
}

/// The per-VM snapshot lock for `snapshot create`.
///
/// A create asked for when a clone's restored record appears finds the lock held by the
/// clone's owner and waits for it, up to `publication_limit`
/// ([`RESTORE_PUBLICATION_LIMIT`]). Behind any other holder (another snapshot of the VM, a
/// balloon command) it waits as long as that takes, as it always did. Which of the two it
/// is waiting behind is read from the VM's state, once a second.
pub(crate) async fn acquire_vm_snapshot_lock_for_create(
    vm_runtime_dir: &Path,
    state_manager: &StateManager,
    vm_id: &str,
    publication_limit: std::time::Duration,
) -> Result<std::fs::File> {
    const LOOK: std::time::Duration = std::time::Duration::from_secs(1);
    let started = std::time::Instant::now();
    let mut said = false;
    loop {
        let slice = LOOK.min(publication_limit.max(std::time::Duration::from_millis(1)));
        if let Some(lock) = acquire_vm_snapshot_lock_within(vm_runtime_dir, slice).await? {
            return Ok(lock);
        }
        let Ok(state) = state_manager.load_state(vm_id).await else {
            continue;
        };
        if !restore_publication_pending(&state) {
            continue;
        }
        if !said {
            info!(
                vm_id,
                "waiting for the VM's fcvm to publish its restored clone before snapshotting it"
            );
            said = true;
        }
        anyhow::ensure!(
            started.elapsed() < publication_limit,
            "cannot snapshot VM '{}' yet: its restore was acknowledged {} s or more ago and \
             its fcvm process{} has not finished its own checks of the clone (the guest's \
             output connection, the port check), during which it holds the VM's snapshot \
             lock. `fcvm ls --json` shows \"lifecycle_ready\": true once it has.",
            state.name.as_deref().unwrap_or(vm_id),
            publication_limit.as_secs(),
            state.pid.map(|pid| format!(" {pid}")).unwrap_or_default()
        );
    }
}

/// Sibling path for a snapshot directory's auxiliary files (lock, .creating,
/// .old): APPENDS `.suffix` to the directory name. `Path::with_extension` would
/// REPLACE everything after the last dot, so a tag like "app.v1" would map onto
/// "app.creating"/"app.old"/"app.lock" — colliding with (and deleting) files of
/// an unrelated tag.
pub(crate) fn snapshot_sibling(dir: &Path, suffix: &str) -> std::path::PathBuf {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    dir.with_file_name(format!("{name}.{suffix}"))
}

/// Record the staging directory of `snapshot_dir` (`<snapshot_dir>.creating`) for reclaim,
/// before making it: a SIGKILLed create leaves it, with a memory image inside, and the next
/// launch removes it (`crate::reclaim::Resource::SnapshotStaging`).
///
/// The caller holds the snapshot's lock exclusively ([`acquire_snapshot_dir_lock`]), which is
/// what keeps a reclaim pass from removing the directory under it, and keeps the returned
/// record until it has renamed the staging directory into place or removed it. Every path
/// that stages a snapshot directory goes through here.
pub(crate) fn record_snapshot_staging(
    snapshot_dir: &Path,
) -> Result<crate::reclaim::SnapshotStagingRecord> {
    let owners = crate::reclaim::owner_dir().context("recording the snapshot staging directory")?;
    record_snapshot_staging_in(&owners, snapshot_dir)
}

/// [`record_snapshot_staging`] with its record in the owner directory `owners`, for a
/// caller that is told where its data directory is (`snapshot import`).
pub(crate) fn record_snapshot_staging_in(
    owners: &Path,
    snapshot_dir: &Path,
) -> Result<crate::reclaim::SnapshotStagingRecord> {
    crate::reclaim::record_snapshot_staging_in(
        owners,
        &snapshot_sibling(snapshot_dir, "creating"),
        &snapshot_sibling(snapshot_dir, "lock"),
    )
    .context("recording the snapshot staging directory")
}

/// Acquire the per-snapshot directory lock (`<snapshot_dir>.lock`).
///
/// Creators take it exclusively while writing or atomically replacing a snapshot
/// directory; restore paths take it shared so an in-flight restore never observes
/// the directory mid-swap (mixing one generation's disk.raw with another
/// generation's memory.bin/vmstate.bin) or mid-removal.
pub async fn acquire_snapshot_dir_lock(
    snapshot_dir: &Path,
    exclusive: bool,
) -> Result<std::fs::File> {
    acquire_flock(&snapshot_sibling(snapshot_dir, "lock"), exclusive).await
}

/// Open `lock_path` for an flock, created if missing and never truncated: every clone takes
/// its snapshot's lock, and an O_TRUNC open takes the inode lock for writing and changes the
/// file each time.
fn open_lock_file(lock_path: &Path) -> std::io::Result<std::fs::File> {
    crate::utils::open_shared_lock_file(lock_path)
}

/// Take an flock on `lock_path`, created if missing, waiting for it.
async fn acquire_flock(lock_path: &Path, exclusive: bool) -> Result<std::fs::File> {
    let lock_file = open_lock_file(lock_path)
        .with_context(|| format!("creating snapshot lock: {}", lock_path.display()))?;
    wait_for_flock(&lock_file, lock_path, exclusive).await?;
    debug!(lock = %lock_path.display(), exclusive, "acquired per-snapshot lock");
    Ok(lock_file)
}

/// Take an flock on `lock_file`, which is open from `lock_path`, waiting for it. The wait ends when
/// the future is dropped. A blocking `flock` cannot be ended that way, and takes a runtime thread.
pub(crate) async fn wait_for_flock(
    lock_file: &std::fs::File,
    lock_path: &Path,
    exclusive: bool,
) -> Result<()> {
    let wait_started = std::time::Instant::now();
    let mut next_info_log = std::time::Duration::from_secs(5);
    let mut noted_wait = false;
    loop {
        // As an io::Error, a held lock is ErrorKind::WouldBlock.
        let result = if exclusive {
            lock_file.try_lock().map_err(std::io::Error::from)
        } else {
            lock_file.try_lock_shared().map_err(std::io::Error::from)
        };
        match result {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if !noted_wait {
                    failpoint::note("lock.wait", lock_path.display());
                    noted_wait = true;
                }
                debug!(lock = %lock_path.display(), "waiting for a lock");
                let elapsed = wait_started.elapsed();
                if elapsed >= next_info_log {
                    info!(
                        lock = %lock_path.display(),
                        exclusive,
                        waited_ms = elapsed.as_millis(),
                        "still waiting for a lock held by another command"
                    );
                    next_info_log = elapsed + std::time::Duration::from_secs(5);
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("locking {}", lock_path.display()));
            }
        }
    }
}

/// Acquire a snapshot's stage lock (`<snapshot_dir>.stage-lock`).
///
/// A snapshot create holds it shared on its parent while the parent's memory file can come to
/// share extents with the new snapshot (a subvolume snapshot, a clone, or a merge's copy of
/// it). Rewriting a memory file to give it extents of its own (`storage::compact`) takes it
/// exclusively around its last check and rename, so the file cannot be staged from between
/// the check that it shares nothing and the rename.
pub async fn acquire_snapshot_stage_lock(
    snapshot_dir: &Path,
    exclusive: bool,
) -> Result<std::fs::File> {
    acquire_flock(&snapshot_sibling(snapshot_dir, "stage-lock"), exclusive).await
}

/// Locks that pin every snapshot generation read or replaced by one snapshot create.
///
/// The files stay locked until this value is dropped.  Callers acquire this before the
/// per-VM snapshot lock and keep it through the parent's memory file being cloned (for an
/// in-place diff, before the pause) or copied and merged, and the target's atomic replacement.
/// It also holds the parent's stage lock shared ([`acquire_snapshot_stage_lock`]).
pub struct SnapshotCreateGenerationLocks {
    _files: Vec<std::fs::File>,
    parent_is_exclusive: bool,
}

impl SnapshotCreateGenerationLocks {
    /// Whether the parent's generation is held exclusively, as the target's or for itself.
    pub fn parent_is_exclusive(&self) -> bool {
        self.parent_is_exclusive
    }
}

/// How a snapshot create locks the generation of its VM's parent snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentLock {
    /// The create reads the parent.
    Shared,
    /// The create changes the parent, and waits for everyone else to be done with it.
    Exclusive,
    /// The create would change the parent, and can do without: exclusive when nobody holds the
    /// lock, and shared otherwise. A `snapshot serve` holds it for as long as it runs.
    ExclusiveIfFree,
}

fn snapshot_create_lock_requests(
    target_dir: &Path,
    parent_dir: Option<&Path>,
    parent_lock: ParentLock,
) -> Vec<(PathBuf, ParentLock)> {
    let mut requests = vec![(target_dir.to_path_buf(), ParentLock::Exclusive)];
    if let Some(parent_dir) = parent_dir {
        // Re-creating the VM's current parent uses the target's exclusive lock for both
        // roles. Trying to flock the same inode through a second fd can self-deadlock.
        if parent_dir != target_dir {
            requests.push((parent_dir.to_path_buf(), parent_lock));
        }
    }
    // Two creates may have inverse target/parent relationships. A single canonical order
    // prevents each from holding one generation lock while waiting for the other.
    requests.sort_by(|(left, _), (right, _)| left.cmp(right));
    requests
}

/// Pin a snapshot create's target generation exclusively and its distinct parent generation
/// as `parent_lock` says. Locks are always acquired in canonical path order to prevent AB/BA
/// deadlocks.
pub async fn acquire_snapshot_create_generation_locks(
    target_dir: &Path,
    parent_dir: Option<&Path>,
    parent_lock: ParentLock,
) -> Result<SnapshotCreateGenerationLocks> {
    let mut files = Vec::new();
    let mut parent_is_exclusive = parent_dir.is_some();
    for (snapshot_dir, lock) in snapshot_create_lock_requests(target_dir, parent_dir, parent_lock) {
        let exclusive = match lock {
            ParentLock::Shared => false,
            ParentLock::Exclusive => true,
            ParentLock::ExclusiveIfFree => {
                let path = snapshot_sibling(&snapshot_dir, "lock");
                let file = open_lock_file(&path)
                    .with_context(|| format!("creating snapshot lock: {}", path.display()))?;
                match file.try_lock().map_err(std::io::Error::from) {
                    Ok(()) => {
                        files.push(file);
                        continue;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
                    Err(error) => {
                        return Err(error).with_context(|| format!("locking {}", path.display()))
                    }
                }
            }
        };
        parent_is_exclusive &= exclusive;
        files.push(acquire_snapshot_dir_lock(&snapshot_dir, exclusive).await?);
    }
    // After the generation locks, in the order a memory file rewrite takes them.
    if let Some(parent_dir) = parent_dir {
        files.push(acquire_snapshot_stage_lock(parent_dir, false).await?);
    }
    Ok(SnapshotCreateGenerationLocks {
        _files: files,
        parent_is_exclusive,
    })
}

/// Refuse a snapshot of a restored VM whose restore has not been acknowledged.
///
/// A VM restored from a memory snapshot resumes behind the network gate its snapshot was
/// taken behind, with its container frozen and its source's sockets still in it. Its guest
/// retires those sockets, runs the restore hook, opens the gate and only then acknowledges
/// the restore. A snapshot's guest one-shots know none of that: run in a guest that has not
/// got there, the resume one-shot (or a failed prepare's rollback) opens the gate with the
/// source's sockets alive, the container thawed and no hook run, and the image is of a
/// restore part way through (issue 2138).
///
/// The process that owns the VM (`snapshot run`, or `podman run` on a cache hit) writes
/// `restore_acknowledged` when it has the guest's acknowledgement, before it prints the
/// restored record ([`publish_restore_acknowledged`]), and never for a restore that failed
/// or for `podman prepare`'s disposable VM. So a caller that has read the restored record
/// may ask for a snapshot at once, and a restored VM without the flag is refused before
/// anything reaches its guest or its VMM. `lifecycle_ready`, which an owner writes later in
/// the same restore, admits the two restored VMs that have no such record: a raw guest's
/// clone, which has no agent to acknowledge anything and no gate, and a state written
/// before `restore_acknowledged` existed. A restored VM whose state says `failed` is
/// refused whatever else it says: a restore can fail after its acknowledgement (the
/// owner's port check, a memory server that died), and its owner is then tearing it down.
/// A VM that was booted has no inherited gate and is not checked.
///
/// Acknowledged is not yet published: the owner goes on to its output handshake and its
/// port check, and holds the per-VM snapshot lock from before it records the
/// acknowledgement until it has published the lifecycle or recorded the failure. A create
/// asked for in that stretch is taken and waits on that lock
/// ([`acquire_vm_snapshot_lock_for_create`]), so it never pauses the guest under those
/// checks, and it reads this state again once it has the lock.
///
/// The refusal itself needs no lock against the owner. The flag goes from false to
/// true once and `StateManager` never writes it back, and every restore runs under a VM id
/// of its own, so a state that reads acknowledged cannot go back to restoring. The create
/// checks the state it re-reads under the per-VM snapshot lock, after
/// [`validate_snapshot_vm_identity`] has tied that state to the process it is about to
/// snapshot. A check that reads false while the acknowledgement lands refuses a VM that is
/// acknowledged a moment later, which `--await-restore` waits for.
pub(crate) fn ensure_restore_acknowledged(state: &crate::state::VmState) -> Result<()> {
    let restored = state.config.process_type == Some(crate::state::ProcessType::Clone);
    if !restored {
        return Ok(());
    }
    let name = state.name.as_deref().unwrap_or(&state.vm_id);
    let owner = match state.pid {
        Some(pid) => format!("fcvm process {pid}"),
        None => "no fcvm process".to_string(),
    };
    // Failed before the acknowledgement or after it (the owner's port check, a memory
    // server that died): its owner is tearing it down either way.
    if matches!(state.status, VmStatus::Failed) {
        anyhow::bail!(
            "cannot snapshot VM '{name}' ({owner}): its restore failed and it is being \
             stopped. Its fcvm's output says why."
        );
    }
    if state.restore_acknowledged || state.lifecycle_ready {
        return Ok(());
    }
    let source = match state.config.snapshot_name.as_deref() {
        Some(snapshot) => format!("snapshot '{snapshot}'"),
        None => "a snapshot".to_string(),
    };
    let listing = match state.pid {
        Some(pid) => format!("fcvm ls --json --pid {pid}"),
        None => "fcvm ls --json".to_string(),
    };
    anyhow::bail!(
        "cannot snapshot VM '{name}' ({owner}): it was restored from {source} and its \
         restore has not been acknowledged. `{listing}` shows \"restore_acknowledged\": \
         true once it has, which is when `fcvm snapshot run` prints the restored record; \
         `fcvm snapshot create --await-restore SECONDS` waits for it."
    )
}

/// Record that the guest has acknowledged this VM's restore, so that `snapshot create`
/// takes it ([`ensure_restore_acknowledged`]).
///
/// The identity predicate is evaluated under the state lock, as in
/// [`publish_lifecycle_ready`]: a state that now belongs to another process is not marked.
pub async fn publish_restore_acknowledged(
    state_manager: &StateManager,
    vm_state: &mut VmState,
) -> Result<()> {
    let identity = (vm_state.pid, vm_state.pid_start_time);
    anyhow::ensure!(
        identity.0.is_some() && identity.1.is_some(),
        "cannot record a restore's acknowledgement for a state without a process identity"
    );
    let updated = state_manager
        .update_state(&vm_state.vm_id, move |state| {
            if (state.pid, state.pid_start_time) == identity {
                state.restore_acknowledged = true;
            }
        })
        .await
        .context("recording the restore's acknowledgement")?
        .context("VM state disappeared before the restore's acknowledgement could be recorded")?;
    anyhow::ensure!(
        (updated.pid, updated.pid_start_time) == identity,
        "VM state identity changed before the restore's acknowledgement could be recorded"
    );
    vm_state.restore_acknowledged = true;
    Ok(())
}

/// Record on the VM's state that its restore failed, so a `snapshot create` waiting for
/// its acknowledgement stops waiting and `fcvm ls` shows the failure while the VM is torn
/// down. Best-effort: the restore's own error is what the caller reports.
pub async fn record_restore_failed(state_manager: &StateManager, vm_id: &str) {
    let recorded = state_manager
        .update_state(vm_id, |state| {
            state.status = VmStatus::Failed;
            state.health_status = crate::state::HealthStatus::Unhealthy;
        })
        .await;
    if let Err(error) = recorded {
        warn!(vm_id, error = %format!("{error:#}"), "could not record the failed restore in state");
    }
}

/// How often `snapshot create --await-restore` re-reads the state of a clone it waits for
/// when nothing tells it of a change: the owner's death changes no file, and a watch can
/// fail to start.
const RESTORE_ACKNOWLEDGEMENT_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// [`ensure_restore_acknowledged`] for the VM `snapshot create` selected, waiting up to
/// `wait` (`--await-restore`) for the owner of a restored VM to record the acknowledgement.
/// Returns the state as last read, which is the acknowledged one after a wait.
///
/// The wait watches the state file, so it ends when the owner's write lands, not at the
/// next poll. It ends with the refusal as soon as there is nothing left to wait for: the
/// owner recorded the restore as failed, the owner is gone, or the state is gone or names
/// another process.
pub(crate) async fn await_restore_acknowledged(
    state_manager: &StateManager,
    selected: VmState,
    wait: std::time::Duration,
) -> Result<VmState> {
    await_restore_acknowledged_polling(state_manager, selected, wait, RESTORE_ACKNOWLEDGEMENT_POLL)
        .await
}

/// [`await_restore_acknowledged`] with its fallback poll interval given.
async fn await_restore_acknowledged_polling(
    state_manager: &StateManager,
    selected: VmState,
    wait: std::time::Duration,
    poll: std::time::Duration,
) -> Result<VmState> {
    if wait.is_zero() || ensure_restore_acknowledged(&selected).is_ok() {
        return ensure_restore_acknowledged(&selected).map(|()| selected);
    }
    let started = std::time::Instant::now();
    // The watch begins before the state is read again, so a write between the two is seen.
    let mut watch = match state_manager.watch_state(&selected.vm_id) {
        Ok(watch) => Some(watch),
        Err(error) => {
            debug!(error = %format!("{error:#}"), "waiting for the restore by polling its state");
            None
        }
    };
    let mut current = selected;
    loop {
        let refusal = match ensure_restore_acknowledged(&current) {
            Ok(()) => return Ok(current),
            Err(refusal) => refusal,
        };
        let reread = match state_manager.load_state(&current.vm_id).await {
            Ok(reread) => reread,
            Err(_) => return Err(refusal.context("the VM's state is gone")),
        };
        if (reread.pid, reread.pid_start_time) != (current.pid, current.pid_start_time) {
            return Err(refusal.context("the VM's state now names another fcvm process"));
        }
        current = reread;
        let refusal = match ensure_restore_acknowledged(&current) {
            Ok(()) => return Ok(current),
            Err(refusal) => refusal,
        };
        if matches!(current.status, VmStatus::Failed) {
            return Err(refusal.context("the VM's restore failed"));
        }
        if !crate::state::owner_is_live(&current) {
            return Err(refusal.context("the VM's fcvm process has exited"));
        }
        let left = wait.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(refusal.context(format!(
                "no acknowledgement of the VM's restore within the {} s of --await-restore",
                wait.as_secs()
            )));
        }
        let pause = tokio::time::sleep(left.min(poll));
        match watch.as_mut() {
            Some(watch) => tokio::select! {
                _ = watch.changed() => {}
                _ = pause => {}
            },
            None => pause.await,
        }
    }
}

/// Fail closed if the state selected before snapshot locking no longer identifies the same
/// live fcvm process after the locks are held.
///
/// A name can be reused by a new VM while `snapshot create` waits. Pairing the original
/// runtime paths with that replacement VM's lineage would capture or merge unrelated bytes.
pub(crate) fn validate_snapshot_vm_identity(
    expected: &crate::state::VmState,
    current: &crate::state::VmState,
) -> Result<()> {
    anyhow::ensure!(
        current.vm_id == expected.vm_id,
        "snapshot target changed while acquiring locks: expected VM {}, found {}",
        expected.vm_id,
        current.vm_id
    );

    let expected_pid = expected
        .pid
        .ok_or_else(|| anyhow::anyhow!("snapshot target {} has no process PID", expected.vm_id))?;
    let expected_start = expected.pid_start_time.ok_or_else(|| {
        anyhow::anyhow!(
            "snapshot target {} has no recorded process start time",
            expected.vm_id
        )
    })?;
    let current_pid = current.pid.ok_or_else(|| {
        anyhow::anyhow!(
            "snapshot target {} lost its process PID while acquiring locks",
            expected.vm_id
        )
    })?;
    let current_start = current.pid_start_time.ok_or_else(|| {
        anyhow::anyhow!(
            "snapshot target {} lost its process start time while acquiring locks",
            expected.vm_id
        )
    })?;

    anyhow::ensure!(
        (current_pid, current_start) == (expected_pid, expected_start),
        "snapshot target {} process identity changed while acquiring locks: \
         expected PID {} start {}, found PID {} start {}",
        expected.vm_id,
        expected_pid,
        expected_start,
        current_pid,
        current_start
    );

    let observed_start = crate::utils::process_start_time(current_pid).ok_or_else(|| {
        anyhow::anyhow!(
            "snapshot target {} process PID {} is no longer running",
            expected.vm_id,
            current_pid
        )
    })?;
    anyhow::ensure!(
        observed_start == current_start,
        "snapshot target {} process PID {} was reused: expected start {}, observed {}",
        expected.vm_id,
        current_pid,
        current_start,
        observed_start
    );

    Ok(())
}

/// Extra files to write into the snapshot directory before it is atomically finalized.
///
/// Every backend's creator calls it with the VM still paused, after its memory and disks are
/// captured ([`extra_files_while_paused`]), and calls what it returns once the VM runs again,
/// for (filename, contents) pairs. The volumes' inode tables must describe the inodes the saved
/// guest holds, and a resumed guest closes and forgets files at once (#1684), so the capture
/// happens inside the pause; reading each held inode's path takes a system call per inode, so
/// it happens after.
pub type SnapshotExtraFiles<'a> = Option<&'a (dyn Fn() -> Result<ExtraFilesReader> + Send + Sync)>;

/// Reads a snapshot's extra files after the VM resumed: what [`SnapshotExtraFiles`] returns.
pub type ExtraFilesReader = Box<dyn FnOnce() -> Result<Vec<(String, Vec<u8>)>> + Send>;

/// Capture the snapshot's extra files while the VM is paused, or nothing when the save or the
/// disk copy already failed.
fn extra_files_while_paused(
    extra_files: SnapshotExtraFiles<'_>,
    captured: bool,
) -> Result<Option<ExtraFilesReader>> {
    match extra_files {
        Some(extra_files) if captured => extra_files()
            .map(Some)
            .context("capturing snapshot extra files"),
        _ => Ok(None),
    }
}

/// Read the extra files [`extra_files_while_paused`] captured, after the resume.
fn read_extra_files(reader: Option<ExtraFilesReader>) -> Result<Vec<(String, Vec<u8>)>> {
    reader.map_or_else(
        || Ok(Vec::new()),
        |read| read().context("reading snapshot extra files"),
    )
}

/// Finish the snapshot staged in `temp_snapshot_dir`: write the caller's extra files (the
/// volumes' inode tables, gathered while the VM was paused) and fcvm's `config.json` into it.
/// [`publish_snapshot_dir`] then makes it the snapshot.
///
/// Every backend's creator writes its config through this, so no backend can finalize a
/// snapshot (config.json present) without its extra files: a clone restored without a volume's
/// inode table answers an error for every inode the guest held through it. A failure removes the
/// temp directory and fails the snapshot. `commit_free`: the snapshot's memory is in
/// --memory-dir. `memory_is_complete`: nothing more is written to the staged memory file, so what
/// is free in it can be recorded. A restore gives the guest zeros there without a look at the file.
async fn stage_snapshot_files(
    temp_snapshot_dir: &Path,
    snapshot_config: &crate::storage::snapshot::SnapshotConfig,
    extra_files: Vec<(String, Vec<u8>)>,
    commit_free: bool,
    memory_is_complete: bool,
) -> Result<()> {
    let written: Result<()> = async {
        for (filename, contents) in extra_files {
            tokio::fs::write(temp_snapshot_dir.join(&filename), &contents)
                .await
                .with_context(|| format!("writing snapshot extra file {}", filename))?;
        }
        let mut config_to_write = snapshot_config.clone();
        if config_to_write.disk_extents.is_none() {
            let snap_dir = temp_snapshot_dir.to_path_buf();
            let snap_dir_fd = crate::storage::disk::open_dir_fd(&snap_dir)
                .with_context(|| format!("opening staging snapshot dir {}", snap_dir.display()))?;
            struct CancelOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
            impl Drop for CancelOnDrop {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::Release);
                }
            }
            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let _cancel_guard = CancelOnDrop(std::sync::Arc::clone(&cancelled));
            config_to_write.disk_extents = tokio::task::spawn_blocking(move || {
                crate::storage::disk::prepare_snapshot_disk_extents_pinned(
                    &snap_dir_fd,
                    &snap_dir,
                    commit_free,
                    &cancelled,
                )
            })
            .await
            .context("disk extent preparation task panicked")?
            .context("preparing snapshot disk extents")?;
        }
        if memory_is_complete {
            let memory = temp_snapshot_dir.join("memory.bin");
            config_to_write.free_ranges =
                tokio::task::spawn_blocking(move || crate::uffd::free_ranges(&memory))
                    .await
                    .context("the search for free guest memory panicked")?;
        }
        let config_json = serde_json::to_string_pretty(&config_to_write)
            .context("serializing snapshot config")?;
        tokio::fs::write(temp_snapshot_dir.join("config.json"), &config_json)
            .await
            .context("writing snapshot config")
    }
    .await;
    if written.is_err() {
        let _ = crate::storage::disk::remove_snapshot_dir(temp_snapshot_dir).await;
    }
    written
}

/// Make the staged snapshot in `temp_snapshot_dir` ([`stage_snapshot_files`]) the one in
/// `snapshot_dir`. `memory_file` is the memory file in --memory-dir and its reclaim record.
/// `departure` ends the VM of a create that moves it: the staged snapshot is all there is of the
/// VM then, so whatever can fail but the rename itself comes before. A failure until then removes
/// the staging directory. `verify/TagVerify` has these steps.
async fn publish_snapshot_dir(
    temp_snapshot_dir: &Path,
    snapshot_dir: &Path,
    memory_file: Option<(&crate::reclaim::Owner, &Path)>,
    departure: Option<crate::proxy::Departure<'_>>,
) -> Result<()> {
    let ready = async {
        // A create killed between this and the rename leaves an older build's reclaim a record
        // that it cannot read, and it then leaves the memory file alone.
        if let Some((owner, target)) = memory_file {
            hand_memory_file_to_publication(owner, target, &snapshot_dir.join("memory.bin"))
                .context("recording the memory file for publication")?;
        }
        hand_over_staged(temp_snapshot_dir, snapshot_dir).await?;
        if let Some(departure) = departure {
            departure.leave().await?;
        }
        anyhow::Ok(())
    };
    if let Err(error) = ready.await {
        let _ = crate::storage::disk::remove_snapshot_dir(temp_snapshot_dir).await;
        return Err(error);
    }
    atomic_replace_dir(temp_snapshot_dir, snapshot_dir).await
}

/// What to do with the source VM after capturing its memory and disks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotSourceDisposition {
    /// The source is the caller's workload and must continue running.
    Resume,
    /// The source is disposable and remains paused until verified cleanup reaps it.
    LeavePaused,
}

/// Whose VM a memory snapshot is taken of, which decides what the guest's prepare may do
/// besides closing the network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceGuest {
    /// A VM in use (`fcvm snapshot create`), or one whose container has not started. The
    /// prepare does nothing to the guest that its resume does not undo.
    InUse,
    /// A VM that fcvm started and that is healthy for the first time: a startup snapshot.
    /// The prepare also has udevd retire its idle workers, which udevd does itself 3 s
    /// after the last device event. Snapshotted before that, their exits run in every clone.
    JustStarted,
    /// A VM that `snapshot create --move` stops: its connections stay in its memory for the
    /// guest that is restored from it, and their other ends at its proxy.
    Moving,
}

impl SourceGuest {
    /// What the prepare one-shot is given for this source (fc-agent/src/udev.rs).
    fn prepare_args(self) -> &'static [&'static str] {
        match self {
            SourceGuest::InUse => &[],
            SourceGuest::JustStarted => &["--retire-udev-workers"],
            SourceGuest::Moving => &["--keep-connections"],
        }
    }
}

/// The guest's podman container store: its own filesystem (a btrfs loopback backed by a
/// file on the rootfs), frozen before the rootfs by a disk-only create.
const GUEST_STORAGE_MOUNT: &str = "/var/lib/containers/storage";

/// A best-effort thaw of every filesystem a disk-only create freezes, in the order that
/// lets the storage mount's loop device write again (the rootfs first). A filesystem that
/// is not frozen is not an error. Run over exec by the create when its freeze or unfreeze
/// failed, and by its source guard when the create stopped while frozen (#1939), both
/// through [`thaw_guest_filesystems`].
///
/// With a `token` (one per disk-only create), the thaw first writes that create's cancel
/// mark and then waits for that create's freeze lock, so it unfreezes only once the freeze
/// exec has finished or is gone (see [`freeze_guest_filesystems_command`]). The mark is a
/// `c` appended to the freeze's lock file, which the freeze has already given a page, so a
/// thaw that comes after the freeze opened that file needs no new inode or block in `/run`
/// (#2351). The unfreezes run whatever came of the
/// mark and the wait. The script then exits 3 if the mark could not be written, and
/// [`THAW_FREEZE_STILL_LOCKED`] if the freeze still held its lock after
/// [`GUEST_FREEZE_LOCK_WAIT_SECS`].
pub(crate) fn thaw_guest_filesystems_command(token: Option<&str>) -> Vec<String> {
    thaw_guest_filesystems_command_in(GUEST_FREEZE_MARK_DIR, token, GUEST_FREEZE_LOCK_WAIT_SECS)
}

/// Where the guest keeps a disk-only create's freeze lock, which also carries the cancel
/// mark: tmpfs, so writing it needs nothing from the filesystems the create freezes.
const GUEST_FREEZE_MARK_DIR: &str = "/run/fcvm";

/// How long one thaw waits for its create's freeze to let go of the freeze lock. A freeze
/// whose exec was killed lets go when its last process dies, which for one killed inside
/// FIFREEZE is when the ioctl returns; one that runs to its end lets go as it exits. A
/// thaw that gives up exits [`THAW_FREEZE_STILL_LOCKED`], and [`thaw_guest_filesystems`]
/// runs it again within its caller's bound.
const GUEST_FREEZE_LOCK_WAIT_SECS: u32 = 60;

/// The thaw's exit status when it wrote its mark and unfroze, but its create's freeze still
/// held the freeze lock: a freeze still inside FIFREEZE can land after this thaw, so the
/// thaw has to be run again once the lock is free.
pub(crate) const THAW_FREEZE_STILL_LOCKED: i32 = 4;

fn thaw_guest_filesystems_command_in(
    mark_dir: &str,
    token: Option<&str>,
    lock_wait_secs: u32,
) -> Vec<String> {
    let ordered = match token {
        // The mark in a subshell: the unfreezes below must run whether or not it could be
        // written. The mark's directory is made by itself and only when missing: `mkdir -p`
        // also calls mkdir on each ancestor, and a mkdir of `/run` on the frozen rootfs
        // waits for the thaw (mnt_want_write takes the frozen superblock's write side before
        // the lookup). The lock is waited for whenever its file exists, the mark written or
        // not: a freeze that holds it is still to be outlasted. A missing file was not
        // made by a freeze, and `flock` would make it.
        Some(token) => format!(
            "L='{mark_dir}/freeze-lock.{token}'; \
             [ -d '{mark_dir}' ] || mkdir '{mark_dir}' 2>/dev/null; \
             ( printf c >> \"$L\" ) 2>/dev/null || \
             {{ echo \"could not write the cancel mark into $L\" >&2; s=3; }}; \
             if [ -e \"$L\" ]; then flock -w {lock_wait_secs} \"$L\" true 2>/dev/null || \
             {{ echo \"the freeze still held $L\" >&2; [ $s = 3 ] || s={locked}; }}; fi; ",
            locked = THAW_FREEZE_STILL_LOCKED
        ),
        None => String::new(),
    };
    outliving_script(format!(
        "s=0; {ordered}fsfreeze --unfreeze / 2>/dev/null; \
         fsfreeze --unfreeze {m} 2>/dev/null; exit $s",
        m = GUEST_STORAGE_MOUNT
    ))
}

/// `sh -c script` that a restarted fc-agent leaves running when the agent that ran it died
/// (`exec_proto::outlives_its_agent`): a freeze or thaw of the guest's filesystems, whose
/// lock and cancel mark order it against the other, and which must not be ended halfway.
///
/// The script ignores SIGPIPE. Its stdout and stderr are pipes the agent reads, and they
/// close with an agent that dies: a write to one then fails with EPIPE where SIGPIPE would
/// have ended the script, as it did a thaw that reported a failure on stderr before its
/// unfreezes.
fn outliving_script(script: String) -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        format!("{}trap '' PIPE; {script}", exec_proto::OUTLIVES_ITS_AGENT),
    ]
}

/// What a thaw try needs of its bound beyond its own lock wait: the exec around it. A try
/// cut off inside its wait would not get to its unfreezes, so no try starts without this
/// much and the wait left.
const THAW_TRY_MARGIN: std::time::Duration = std::time::Duration::from_secs(10);

/// Run [`thaw_guest_filesystems_command`] in the guest over exec, again for as long as it
/// reports [`THAW_FREEZE_STILL_LOCKED`] and `bound` leaves room for a whole try. A freeze
/// killed inside FIFREEZE keeps its lock until the ioctl returns, which can be after one
/// thaw's wait; the try after that returns unfreezes what it froze (#2351). A one-line
/// outcome: `ok`, or what the last try said.
pub(crate) async fn thaw_guest_filesystems(
    vsock: &Path,
    vm_id: &str,
    token: Option<&str>,
    bound: std::time::Duration,
) -> String {
    let thaw = thaw_guest_filesystems_command(token);
    let try_needs =
        std::time::Duration::from_secs(GUEST_FREEZE_LOCK_WAIT_SECS.into()) + THAW_TRY_MARGIN;
    thaw_until_the_freeze_lets_go(bound, try_needs, |limit| {
        let thaw = thaw.clone();
        async move {
            crate::commands::exec::run_exec_in_vm_captured_within(
                vsock,
                &thaw,
                false,
                vm_id,
                Some(limit),
            )
            .await
            .map(|out| (out.exit_code, out.stderr))
        }
    })
    .await
}

/// The tries of [`thaw_guest_filesystems`], over `run(limit)`, which runs one thaw within
/// `limit` and returns its exit status and stderr. A try after one that reported
/// [`THAW_FREEZE_STILL_LOCKED`] starts only with `try_needs` of `bound` left, and there are
/// at most `bound / try_needs` tries, so a guest that answers at once cannot make this spin.
async fn thaw_until_the_freeze_lets_go<F, Fut>(
    bound: std::time::Duration,
    try_needs: std::time::Duration,
    mut run: F,
) -> String
where
    F: FnMut(std::time::Duration) -> Fut,
    Fut: std::future::Future<Output = Result<(i32, String)>>,
{
    let deadline = std::time::Instant::now() + bound;
    let most = (bound.as_millis() / try_needs.as_millis().max(1)).max(1);
    let mut tries = 0u128;
    loop {
        tries += 1;
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let outcome = match tokio::time::timeout(left, run(left)).await {
            Ok(Ok((0, _))) => return "ok".to_string(),
            Ok(Ok((code, stderr))) => {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if code == THAW_FREEZE_STILL_LOCKED && tries < most && left >= try_needs {
                    continue;
                }
                format!("exit {code}: {}", stderr.trim())
            }
            Ok(Err(error)) => format!("{error:#}"),
            Err(_) => format!("no answer within {}s", left.as_secs_f64()),
        };
        return format!("{outcome} (try {tries} within {}s)", bound.as_secs());
    }
}

/// The disk-only create's freeze, storage mount first and then the rootfs, ordered against
/// [`thaw_guest_filesystems_command`] of the same `token`.
///
/// The create's guard can thaw while this exec is still running in the guest, because
/// fc-agent kills the exec only once it sees the connection close, and that kill can land
/// while `fsfreeze` is inside FIFREEZE, after which the freeze completes and the script
/// does not run another line. So the script holds the token's freeze lock from before its
/// first look for the cancel mark until it exits, on a descriptor its `fsfreeze` children
/// inherit, and the thaw writes the mark and then waits for the lock before it unfreezes:
/// a thaw that comes first leaves a mark this script finds before it freezes anything, and
/// one that comes later unfreezes after this script and its children are gone. The script
/// still looks for the mark after its last freeze and unfreezes itself if it is there, so a
/// thaw that gave up waiting is not needed. The mark is a `c` in the lock file: the script
/// appends an `f` before it takes the lock and exits if it cannot, so the page the thaw's
/// byte lands in is already the file's, and a thaw after that needs no new inode or block
/// in `/run` (#2351). A freeze that cannot make its lock file or write its byte freezes
/// nothing, so a thaw that could not write its mark (no inode or block for it) is not
/// followed by a freeze that could, short of space freed in between.
pub(crate) fn freeze_guest_filesystems_command(token: &str) -> Vec<String> {
    freeze_guest_filesystems_command_in(GUEST_FREEZE_MARK_DIR, token)
}

fn freeze_guest_filesystems_command_in(mark_dir: &str, token: &str) -> Vec<String> {
    let script = format!(
        "L='{dir}/freeze-lock.{token}'; \
         find '{dir}' -maxdepth 1 -name 'freeze-lock.*' -mmin +60 -delete 2>/dev/null; \
         [ -d '{dir}' ] || mkdir '{dir}' 2>/dev/null; \
         {{ exec 9>>\"$L\"; }} 2>/dev/null || exit 1; \
         printf f >&9 2>/dev/null || exit 1; \
         flock -w {wait} 9 || exit 1; \
         c() {{ IFS= read -r x < \"$L\"; case \"$x\" in *c*) return 0;; esac; return 1; }}; \
         if c; then exit 0; fi; \
         if findmnt -n {m} >/dev/null 2>&1; then fsfreeze --freeze {m} || exit 1; fi; \
         fsfreeze --freeze / || exit 1; \
         if c; then fsfreeze --unfreeze / 2>/dev/null; \
         fsfreeze --unfreeze {m} 2>/dev/null; fi; exit 0",
        dir = mark_dir,
        m = GUEST_STORAGE_MOUNT,
        wait = GUEST_FREEZE_LOCK_WAIT_SECS,
    );
    outliving_script(script)
}

/// Disk-only capture: quiesce the guest, reflink only the disk (no memory dump,
/// no vCPU pause — `fsfreeze` provides consistency), unfreeze, and finalize a
/// `DiskOnly` snapshot. Clones cold-boot from this disk. See
/// docs/disk-only-clone.html.
///
/// `snapshot_config.kind` must already be `DiskOnly`. `vsock_socket` is the VM's exact
/// recorded exec vsock (including a custom `--vsock-dir`), used to run the quiesce
/// commands in the guest. `api_socket` and `hypervisor` are the source's VMM, which the
/// source guard checks is still there before it thaws the guest.
///
/// # Locking
/// Caller holds the per-snapshot-dir + per-VM locks (same as `create_snapshot_core`), and
/// passes the per-VM lock as `vm_lock` for the source guard to hold.
pub async fn create_disk_only_snapshot_core(
    mut snapshot_config: crate::storage::snapshot::SnapshotConfig,
    disk_path: &Path,
    vsock_socket: &Path,
    api_socket: &Path,
    hypervisor: crate::cli::Hypervisor,
    vm_lock: &std::fs::File,
) -> Result<()> {
    use crate::commands::exec::run_exec_in_vm_captured;

    let image_disk = snapshot_config.metadata.image_disk_path.as_deref();
    ensure_the_vms_disks_are_whole(disk_path, image_disk)?;

    // One token per create: its freeze and the thaw of its guard order themselves by it.
    let freeze_token = uuid::Uuid::new_v4().simple().to_string();

    // memory_path's parent is the snapshot dir (the disk sits one level down, in `disk/`).
    let snapshot_dir = snapshot_config
        .memory_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid memory_path in snapshot config"))?
        .to_path_buf();
    let temp_snapshot_dir = snapshot_sibling(&snapshot_dir, "creating");
    let _create_in_flight = mark_create_in_flight(&snapshot_dir);

    let _staging = record_snapshot_staging(&snapshot_dir)?;
    crate::storage::disk::clear_staging(&temp_snapshot_dir).await?;
    crate::storage::disk::create_dir_or_subvolume(&temp_snapshot_dir)
        .await
        .context("creating temp snapshot directory")?;

    // The provisioned marker gates the clone's boot behavior: without it, a clone
    // of this disk would WIPE the captured container storage on boot. Refuse to
    // capture a disk that isn't marked (old fc-agent, or provisioning failed).
    let marker_cmd = vec![
        "test".to_string(),
        "-f".to_string(),
        "/var/lib/fcvm/provisioned".to_string(),
    ];
    let marker_out =
        run_exec_in_vm_captured(vsock_socket, &marker_cmd, false, &snapshot_config.vm_id)
            .await
            .context("checking provisioned marker in guest")?;
    if marker_out.exit_code != 0 {
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        anyhow::bail!(
            "source VM has no provisioned marker (/var/lib/fcvm/provisioned); a clone \
             of this disk would wipe its container storage on boot. The source must be \
             running a current fc-agent that completed provisioning."
        );
    }

    // The clone's boot arguments carry the order on (`run_args_from_snapshot_metadata`).
    if snapshot_config.metadata.balloon_free_page_reporting {
        snapshot_config.metadata.page_reporting_order =
            read_guest_page_reporting_order(vsock_socket, &snapshot_config.vm_id).await;
    }

    // Quiesce so the reflink captures a crash-consistent filesystem. No vCPU pause.
    // `sync` flushes dirty pages, then fsfreeze blocks new writes across the reflink.
    // The podman container store is its own filesystem (btrfs loopback mounted at
    // /var/lib/containers/storage, backed by a file on the rootfs) — it must be
    // frozen FIRST, then the rootfs: freezing it flushes its data through the loop
    // device into the backing file while the rootfs is still writable. (Freezing the
    // rootfs first would deadlock that flush.) Unfreeze happens in reverse order.
    let sync_cmd = vec!["sync".to_string()];
    let sync_out = run_exec_in_vm_captured(vsock_socket, &sync_cmd, false, &snapshot_config.vm_id)
        .await
        .context("guest sync before freeze")?;
    if sync_out.exit_code != 0 {
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        anyhow::bail!(
            "guest sync failed before disk capture (exit {}): {}",
            sync_out.exit_code,
            sync_out.stderr
        );
    }

    // The source keeps running, so it gets a guard before the freeze: a process that thaws
    // the guest if this create stops before its own unfreeze, SIGKILL included (#1939,
    // `snapshot_guard`).
    let spawned = super::snapshot_guard::SourceGuard::spawn(
        &super::snapshot_guard::GuardTarget {
            hypervisor,
            api_socket,
            vsock_socket: Some(vsock_socket),
            vm_id: &snapshot_config.vm_id,
            snapshot: &snapshot_config.name,
            resume_timeout: std::time::Duration::from_secs(30),
            create_token: Some(&freeze_token),
        },
        vm_lock,
    );
    let source_guard = match spawned {
        Ok(guard) => guard,
        Err(error) => {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(error);
        }
    };
    if let Err(error) = source_guard.mark(super::snapshot_guard::FREEZE).await {
        let _ = source_guard.disarm().await;
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        return Err(error).context("telling the snapshot source guard the freeze is next");
    }
    let captured: Result<()> = async {
        const STORAGE_MOUNT: &str = GUEST_STORAGE_MOUNT;
        let freeze_cmd = freeze_guest_filesystems_command(&freeze_token);
        // An exec-level error (vsock reset after the request was written) can leave the
        // guest frozen with no response — always attempt a best-effort thaw of BOTH
        // mounts before bailing, never leave the source wedged.
        let freeze_out =
            match run_exec_in_vm_captured(vsock_socket, &freeze_cmd, false, &snapshot_config.vm_id)
                .await
            {
                Ok(out) => out,
                Err(e) => {
                    let _ = thaw_guest_filesystems(
                        vsock_socket,
                        &snapshot_config.vm_id,
                        Some(&freeze_token),
                        super::snapshot_guard::GUEST_REOPEN_TIMEOUT,
                    )
                    .await;
                    let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
                    return Err(e).context("freezing guest filesystems");
                }
            };
        if freeze_out.exit_code != 0 {
            // Best-effort thaw in case the storage mount froze but the rootfs didn't.
            let thaw = outliving_script(format!(
                "fsfreeze --unfreeze {m} 2>/dev/null; true",
                m = STORAGE_MOUNT
            ));
            let _ =
                run_exec_in_vm_captured(vsock_socket, &thaw, false, &snapshot_config.vm_id).await;
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            anyhow::bail!(
                "fsfreeze failed (exit {}): {}",
                freeze_out.exit_code,
                freeze_out.stderr
            );
        }
        info!(snapshot = %snapshot_config.name, "guest frozen; reflinking disk");
        // failpoint: the guest's filesystems are frozen and nothing has thawed them yet.
        failpoint::hit_async("snapshot.disk_only.frozen").await;

        // Reflink the disk (+ any disk-dir images) while frozen.
        let copy_result: Result<()> = async {
            let disk_dir = crate::storage::snapshot::snapshot_disk_dir(&temp_snapshot_dir);
            crate::storage::disk::create_dir_or_subvolume(&disk_dir)
                .await
                .context("creating the snapshot's disk directory")?;
            let temp_disk = disk_dir.join("disk.raw");
            reflink_copy(disk_path, &temp_disk).await?;
            for extra in &snapshot_config.metadata.extra_disks {
                let source =
                    runtime_disks_of(disk_path, &snapshot_config.vm_id).join(&extra.filename);
                let dest = disk_dir.join(&extra.filename);
                reflink_copy(&source, &dest).await?;
            }
            Ok(())
        }
        .await;

        // Unfreeze ALWAYS, in reverse order (rootfs first so the loop device can write
        // again, then the storage mount). A failed unfreeze wedges the source VM — that
        // is a hard error even when the reflink succeeded, so the caller knows.
        let unfreeze_script = format!(
            "fsfreeze --unfreeze /; rc=$?; \
         if findmnt -n {m} >/dev/null 2>&1; then fsfreeze --unfreeze {m} || rc=1; fi; \
         exit $rc",
            m = STORAGE_MOUNT
        );
        let unfreeze_cmd = outliving_script(unfreeze_script);
        let unfreeze_result =
            run_exec_in_vm_captured(vsock_socket, &unfreeze_cmd, false, &snapshot_config.vm_id)
                .await;

        if let Err(e) = copy_result {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(e).context("reflinking disk for disk-only snapshot");
        }

        match unfreeze_result {
            Ok(o) if o.exit_code == 0 => info!(snapshot = %snapshot_config.name, "guest unfrozen"),
            Ok(o) => {
                let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
                anyhow::bail!(
                    "fsfreeze --unfreeze failed (exit {}): {} — source VM may be wedged",
                    o.exit_code,
                    o.stderr
                );
            }
            Err(e) => {
                let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
                return Err(e).context("unfreezing guest — source VM may be wedged");
            }
        }
        Ok(())
    }
    .await;
    // The create ran its own unfreeze (whatever its result): the guard stands down. A guard
    // that never reported ready did not guard the freeze, and the create fails.
    let disarmed = source_guard.disarm().await;
    captured?;
    if let Err(error) = disarmed {
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        return Err(error);
    }

    // Write config.json (kind = DiskOnly; no memory.bin / vmstate.bin).
    let temp_config = temp_snapshot_dir.join("config.json");
    let config_json = serde_json::to_string_pretty(&snapshot_config)
        .context("serializing disk-only snapshot config")?;
    tokio::fs::write(&temp_config, &config_json)
        .await
        .context("writing disk-only snapshot config")?;

    hand_over_staged(&temp_snapshot_dir, &snapshot_dir).await?;
    replace_dir(&temp_snapshot_dir, &snapshot_dir)
        .await
        .context("finalizing snapshot")?;

    info!(snapshot = %snapshot_config.name, "disk-only snapshot created");
    Ok(())
}

/// Record that this VM's vsock transport was reset by a snapshot pause, by
/// bumping the persisted `vsock_epoch`.
///
/// MUST be called after the pause/save and BEFORE the resume (see
/// `StateManager::bump_vsock_epoch` for the ordering contract that makes the
/// exec-side orphan detection race-free). Best-effort: a missing state file
/// (VM mid-teardown) is expected, and a failed bump must not fail the
/// snapshot — it only degrades orphan detection for currently-blocked execs
/// back to the pre-epoch behavior.
pub(crate) async fn record_vsock_reset_for_snapshot(vm_id: &str, snapshot_name: &str) {
    let state_manager = crate::state::StateManager::new(paths::state_dir());
    match state_manager.bump_vsock_epoch(vm_id).await {
        Ok(Some(epoch)) => {
            info!(
                vm_id,
                snapshot = snapshot_name,
                vsock_epoch = epoch,
                "bumped vsock epoch after snapshot pause \
                 (exec sessions from before the pause are dead and will abort)"
            );
        }
        Ok(None) => {
            debug!(
                vm_id,
                snapshot = snapshot_name,
                "no state file to bump vsock epoch on (VM being torn down)"
            );
        }
        Err(e) => {
            warn!(
                vm_id,
                snapshot = snapshot_name,
                error = %e,
                "failed to bump vsock epoch after snapshot pause; exec sessions \
                 orphaned by this pause will not detect it"
            );
        }
    }
}

const FC_AGENT_PATH: &str = "/usr/local/bin/fc-agent";

/// Return the exact host-side vsock socket recorded for a running VM.
///
/// A path reconstructed from `vm_id` is incorrect for VMs started with
/// `--vsock-dir`. Missing data is therefore an error rather than a fallback to
/// the conventional runtime path: snapshot bracketing must fail closed if it
/// cannot address the guest that is about to be paused.
pub(crate) fn recorded_vsock_socket_path(vm_state: &VmState) -> Result<&Path> {
    let path = vm_state
        .config
        .vsock_socket_path
        .as_deref()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "running VM {} has no recorded vsock socket path",
                vm_state.vm_id
            )
        })?;
    anyhow::ensure!(
        path.is_absolute(),
        "running VM {} has non-absolute recorded vsock socket path {}",
        vm_state.vm_id,
        path.display()
    );
    Ok(path)
}

/// Run one side of the guest network boundary around a memory snapshot.
///
/// The caller supplies the exact socket recorded in the running VM's state.
/// This is intentionally part of both snapshot APIs: deriving a conventional
/// runtime path here would silently bypass `--vsock-dir`.
///
/// This is the prepare, and it begins a boundary: the create's token goes into the VM's
/// state first and then to the guest, which writes it into its `owed` mark (#2159). Every
/// resume reads the token back from the state ([`ask_source_to_reopen`]), so the reopen
/// after a prepare whose reply was lost carries it too.
async fn run_snapshot_network_command(
    vsock_socket: &Path,
    vm_id: &str,
    flag: &str,
    source: SourceGuest,
) -> Result<()> {
    let state_manager = crate::state::StateManager::new(paths::state_dir());
    let token = begin_source_boundary(&state_manager, vm_id).await?;
    let mut args = vec![flag];
    if let Some(token) = &token {
        args.extend(["--boundary", token]);
    }
    args.extend(source.prepare_args());
    let output = run_fc_agent_command(vsock_socket, vm_id, &args).await?;
    // The one-shot's own report (the prepare's page cache write-back, with its timing)
    // reaches no other log: the exec channel returns it here, and only a failure carried it
    // before.
    for line in output.stderr.lines().chain(output.stdout.lines()) {
        if !line.trim().is_empty() {
            info!(vm_id, step = flag, "{line}");
        }
    }
    // An fc-agent from before moves ignores the option and closes the connections.
    anyhow::ensure!(
        source != SourceGuest::Moving || output.stderr.contains("connections=kept"),
        "the VM's fc-agent is too old to keep its connections; restart the VM to move it"
    );
    Ok(())
}

/// Give a snapshot create's boundary its token and write it on the VM's state.
///
/// A resume the host gave up on can still be delivered later: its exec runs on a blocking
/// thread that goes on connecting after the try was cut off, and a delivered one-shot can
/// wait in the guest for the boundary lock. Landing between a later create's prepare and
/// its pause it would open the gate, and the pause would save an image with the gate open
/// and no manifest. The guest obeys a resume only when its token is the one in the mark,
/// so that resume finds the later create's token and does nothing.
///
/// `Ok(None)` for a VM with no state file: the prepare is then sent no token, and the
/// resumes, which find no state either, send none, which the guest takes as a pair. A
/// state that is there and cannot be written is an error, and the prepare is not sent: a
/// prepare with no token beside a state that still holds an earlier boundary's would have
/// every resume of this create refused as stale, with the gate closed.
async fn begin_source_boundary(
    state_manager: &crate::state::StateManager,
    vm_id: &str,
) -> Result<Option<String>> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let recorded = token.clone();
    let written = state_manager
        .update_state(vm_id, |state| state.boundary_token = Some(recorded))
        .await
        .map_err(|error| {
            error.context(PrepareNotSent {
                vm_id: vm_id.to_string(),
            })
        })?;
    Ok(written.map(|_| token))
}

/// A snapshot's prepare was not sent to the guest: the boundary's token could not be
/// written on the VM's state first. Nothing in the guest changed, so there is no gate to
/// reopen, and the creators skip the reopen ([`prepare_was_sent`]). Every other failure of
/// a prepare leaves open whether it ran.
#[derive(Debug)]
struct PrepareNotSent {
    vm_id: String,
}

impl std::fmt::Display for PrepareNotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "writing the snapshot boundary's token on the state of VM {}; nothing was sent \
             to its guest",
            self.vm_id
        )
    }
}

/// Whether a failed prepare may have run in the guest. False only for a prepare that was
/// never sent.
fn prepare_was_sent(prepare_error: &anyhow::Error) -> bool {
    prepare_error.downcast_ref::<PrepareNotSent>().is_none()
}

/// The token of the boundary the VM's guest is owed a resume for, from its state.
/// `Ok(None)` when the state holds none or there is no state file. A state that is there
/// and cannot be read is an error, never "no token": a resume sent without the token the
/// guest's mark holds is refused as stale.
async fn owed_boundary_token(
    state_manager: &crate::state::StateManager,
    vm_id: &str,
) -> Result<Option<String>> {
    match state_manager.load_state(vm_id).await {
        Ok(state) => Ok(state.boundary_token),
        Err(error)
            if error
                .root_cause()
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.context(format!(
            "reading the snapshot boundary's token from the state of VM {vm_id}"
        ))),
    }
}

/// The arguments of one resume: the host's clock when a pause preceded it, and the token
/// of the owed boundary as the VM's state holds it now.
///
/// Read at every try. A later create cannot have written another token meanwhile: the
/// tries run under the per-VM snapshot lock. A try that is cut off and delivered late
/// carries what it read when it was sent.
async fn resume_args(
    state_manager: &crate::state::StateManager,
    vm_id: &str,
    pause_preceded: bool,
) -> Result<Vec<String>> {
    let mut args = vec!["--resume-snapshot-network".to_string()];
    if pause_preceded {
        let host_time = crate::utils::host_clock_now().as_nanos().to_string();
        args.extend(["--host-time-ns".to_string(), host_time]);
    }
    if let Some(token) = owed_boundary_token(state_manager, vm_id).await? {
        args.extend(["--boundary".to_string(), token]);
    }
    Ok(args)
}

/// Reopen the source's network once a pause has been invoked, and set the source's
/// clock to the host's before the gate opens.
///
/// On the arm64 `nested` (NV2) profile the Firecracker fork freezes the guest's
/// counters while the VM is paused, so the resumed source is behind the host by the
/// pause (1.56 s after a 1.6 s pause). chronyd would see that only once the gate lets
/// its polls out, and would then slew it away at 83 ms/s at most, or step it when it
/// is over 1 s. The guest steps its clock forward to the host's instant read here
/// before it reopens the gate, so chronyd's first measurement after the resume is
/// against the corrected clock. The step is short by the exec's dispatch time, which
/// the guest cannot measure, and the guest never steps back
/// (`bootplan::advance_system_clock`), so a source whose clock kept running through
/// the pause (the arm64 `default` profile: 0 ms behind after the same pause) is left
/// alone.
///
/// **A source whose agent died in the boundary fails the create.** The resume is then
/// answered by the agent systemd started next, which says so in its report. The death may
/// have come before the pause, and the image then holds a dead or starting agent and a
/// killed container: on Firecracker a clone of it waits for a boot plan behind its closed
/// gate until the host ends it. The host cannot tell when the agent died, so every such
/// create fails, after the gate is open again, and its caller discards the image.
pub(crate) async fn resume_paused_source(vsock_socket: &Path, vm_id: &str) -> Result<()> {
    if reopen_source_network(vsock_socket, vm_id, true).await? {
        bail!(
            "snapshot create of VM {vm_id} failed and its image is discarded: the VM's guest \
             agent died during the snapshot and its successor answered the resume, so the \
             image may hold a dead agent and a killed container. The VM's network gate is \
             open again"
        );
    }
    Ok(())
}

/// Have the VM of an interrupted create that was to stop it run on, and return the create's
/// error. It is a [`StillRuns`](super::interrupt::StillRuns) unless the VM did not resume or has
/// ended.
pub(crate) async fn run_on_after_interrupt(
    signal: &'static str,
    _whole: super::interrupt::Whole,
    vm_id: &str,
    api_socket: &Path,
    resume: impl std::future::Future<Output = Result<()>>,
    guest: ChSnapshotGuest<'_>,
) -> anyhow::Error {
    let vmm = api_socket_peer_pid(api_socket).await;
    if let Err(error) = resume.await {
        return error.context(format!("resuming VM {vm_id} after {signal}"));
    }
    // What ends the create often ends the VM too, and a guest that is gone would be asked for
    // the whole bound.
    let ended = async {
        match vmm.map(crate::utils::ProcessWatch::open) {
            Some(Ok(Some(mut vmm))) => vmm.exited().await,
            Some(Ok(None)) => {}
            _ => std::future::pending().await,
        }
    };
    let reopened = tokio::select! {
        reopened = guest.resume(vm_id) => reopened,
        () = ended => return anyhow::anyhow!("{signal} came, and VM {vm_id} has ended"),
    };
    let still_runs = super::interrupt::StillRuns {
        signal,
        vm_id: vm_id.to_string(),
    };
    match reopened {
        Ok(()) => still_runs.into(),
        Err(error) => error.context(still_runs),
    }
}

/// Reopen the source's network after a prepare that failed, whose failure does not prove
/// it did not run. No pause preceded it, so the guest's clock is left alone.
///
/// One failure does prove it: a prepare that was never sent ([`PrepareNotSent`]). Nothing
/// is asked of the guest then. Asked, it would be asked for the whole bound with the
/// state still unreadable, and the create would end by reporting a gate left closed that
/// was never closed.
async fn reopen_source_after_failed_prepare(
    vsock_socket: &Path,
    vm_id: &str,
    prepare_error: &anyhow::Error,
) -> Result<()> {
    if !prepare_was_sent(prepare_error) {
        info!(
            vm_id,
            "the snapshot's prepare was not sent to the guest; there is no gate to reopen"
        );
        return Ok(());
    }
    reopen_source_network(vsock_socket, vm_id, false)
        .await
        .map(|_agent_restarted| ())
}

/// What the guest's resume one-shot writes on its stderr when the agent that served the
/// prepare died before the resume (`AGENT_RESTARTED_REPORT` in fc-agent's
/// snapshot_network.rs, which holds the two equal).
const SOURCE_AGENT_RESTARTED_REPORT: &str =
    "the agent that served this snapshot's prepare died before its resume";

/// The exit status of a boundary one-shot that the guest refused because a restore is
/// under way in it (`REFUSED_EXIT` in fc-agent's main.rs), and for nothing else. Running
/// it again changes nothing, and the guest's gate is its restore's, not this snapshot's
/// to open or to record.
const ONE_SHOT_REFUSED_EXIT: i32 = 3;

/// The exit status of a resume the guest refused because its token is not the one of the
/// boundary the guest owes (`STALE_RESUME_EXIT` in fc-agent's main.rs). Unlike the
/// restore's refusal it says nothing about the gate, which can be this source's own and
/// closed: the record and the token stay, and the create reports the source left gated.
const ONE_SHOT_STALE_EXIT: i32 = 5;

/// What precedes the owed boundary's token in a stale refusal's stderr: the token, or
/// `none` (`OWED_TOKEN_REPORT` in fc-agent's snapshot_network.rs, which holds the two
/// equal).
const OWED_TOKEN_REPORT: &str = "owed-boundary-token=";

/// The token of the guest's owed boundary, as a stale refusal reported it: `Some(None)`
/// for a mark with no token, `None` when the refusal reports nothing this host can put
/// into a command (letters, digits and `-`, as the guest takes them).
fn reported_owed_token(stderr: &str) -> Option<Option<String>> {
    let (_, after) = stderr.split_once(OWED_TOKEN_REPORT)?;
    let token: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    match token.as_str() {
        "" => None,
        "none" => Some(None),
        _ if token.len() <= 64 => Some(Some(token)),
        _ => None,
    }
}

/// The exit status of a resume that opened the gate and could not remove the boundary's
/// manifest or mark afterwards (`OPEN_UNCLEAN_EXIT` in fc-agent's main.rs). The gate is
/// open: the state must say so, and the next prepare writes both anew.
const ONE_SHOT_OPEN_UNCLEAN_EXIT: i32 = 4;

/// What a resume one-shot's result says about the gate.
fn reopen_try_of(vm_id: &str, output: crate::commands::exec::ExecOutput) -> ReopenTry {
    let open = |output: &crate::commands::exec::ExecOutput| {
        if output.stderr.contains(SOURCE_AGENT_RESTARTED_REPORT) {
            ReopenTry::OpenAfterAgentRestart
        } else {
            ReopenTry::Open
        }
    };
    match output.exit_code {
        0 => {
            // The one-shot's own report, including the size of the clock step, reaches no
            // console: it is this exec's stderr.
            debug!(vm_id, guest = %output.stderr.trim(), "source network reopened");
            open(&output)
        }
        ONE_SHOT_OPEN_UNCLEAN_EXIT => {
            warn!(
                vm_id,
                guest = %output.stderr.trim(),
                "the source's network gate is open, and its guest could not remove the \
                 boundary's manifest or mark; the next snapshot's prepare writes both anew"
            );
            open(&output)
        }
        code => {
            let error = anyhow::anyhow!(
                "`fc-agent --resume-snapshot-network` failed in guest {vm_id} with exit code \
                 {code}: stdout={:?}, stderr={:?}",
                output.stdout,
                output.stderr
            );
            match code {
                ONE_SHOT_REFUSED_EXIT => ReopenTry::Refused(error),
                ONE_SHOT_STALE_EXIT => ReopenTry::Stale(error, reported_owed_token(&output.stderr)),
                _ => ReopenTry::Failed(error),
            }
        }
    }
}

/// How long a snapshot create keeps asking its source to reopen, in all: every try is
/// cut off at what is left of it, so the create is over `SOURCE_REOPEN_BOUND` after its
/// first ask at the latest. The create holds the per-VM snapshot lock and the global
/// snapshot permit for that long.
///
/// The guest opens the gate a prepare closed only when its host asks: a guest cannot
/// tell a resumed source from a clone that has not been told of its restore, and the
/// host can. So a source whose resume one-shot failed is asked again. Each ask is an
/// exec whose connect is tried for about 54 s (`commands::exec`), so an ask that finds no
/// exec server takes that long. The case the bound is for: fc-agent dies between the
/// prepare and the resume, systemd starts it again (`Restart=on-failure`,
/// `RestartSec=1`), and the new agent serves this one command before its boot plan. In
/// the VM test the new agent was up about a second after the kill and the first ask
/// landed. The bound also covers a stop that waits systemd's 90 s stop timeout for a
/// frozen container that ignores SIGTERM, which was read from systemd and not observed.
pub(crate) const SOURCE_REOPEN_BOUND: std::time::Duration = std::time::Duration::from_secs(150);
/// The wait between two tries, and the least a try is worth starting for.
const SOURCE_REOPEN_PAUSE: std::time::Duration = std::time::Duration::from_secs(2);
const SOURCE_REOPEN_LEAST_TRY: std::time::Duration = std::time::Duration::from_secs(5);
/// What the one ask of a later create is cut off at: the exec's connect retries and the
/// one-shot's run.
const SOURCE_REOPEN_ONE_ASK: std::time::Duration = std::time::Duration::from_secs(60);

/// Why a source's network was not reopened.
#[derive(Debug)]
enum ReopenFailure {
    /// The guest refused because a restore is under way in it: its gate is that restore's,
    /// and nothing is recorded of it.
    Refused(anyhow::Error),
    /// The bound passed with the gate still closed. The state records it.
    LeftGated(anyhow::Error),
    /// The guest refused this resume as not its owed boundary's: the token the state
    /// holds is not the one in the guest's mark. Nothing is known of the gate from that,
    /// so it is recorded closed and the token is kept, as for `LeftGated`. With the
    /// mark's token as the refusal reported it ([`reported_owed_token`]).
    Stale(anyhow::Error, Option<Option<String>>),
}

impl ReopenFailure {
    fn into_error(self) -> anyhow::Error {
        match self {
            ReopenFailure::Refused(error)
            | ReopenFailure::LeftGated(error)
            | ReopenFailure::Stale(error, _) => error,
        }
    }
}

/// What one try at reopening a source's network came to.
#[derive(Debug)]
enum ReopenTry {
    Open,
    /// Open, and the one-shot reported that the agent which served the prepare died
    /// before this resume (`SOURCE_AGENT_RESTARTED_REPORT`).
    OpenAfterAgentRestart,
    /// The guest refused because a restore is under way in it (exit 3).
    Refused(anyhow::Error),
    /// The guest refused the resume as another boundary's (exit 5), and said which token
    /// its owed boundary has.
    Stale(anyhow::Error, Option<Option<String>>),
    /// The one-shot failed, or could not be run at all.
    Failed(anyhow::Error),
}

/// Run the guest's resume one-shot until it has opened the gate or `SOURCE_REOPEN_BOUND`
/// has passed (#2142). `pause_preceded` sends the host's clock with each try, taken at
/// that try.
///
/// A source that is still gated when the bound has passed is left running: its
/// established connections go on working behind the gate, and ending it would end them.
/// It is reported failed instead. The create fails with the VM's id, the VM's state
/// records `network_gate_closed`, and the next `snapshot create` of it is refused until
/// the gate is open ([`refuse_a_source_left_gated`]).
///
/// The state is written before the first ask and cleared by the try that opens the gate:
/// a create that is interrupted while it is asking (Ctrl-C; nothing here handles a
/// signal), at its first try as at any later one, leaves the source gated, and the record
/// is what makes the next create ask again before it prepares. A reopen that needs no
/// second try writes the record and clears it, and leaves the state as it found it.
///
/// `Ok(true)`: open, and the agent that served the prepare died before the resume.
pub(crate) async fn reopen_source_network(
    vsock_socket: &Path,
    vm_id: &str,
    pause_preceded: bool,
) -> Result<bool> {
    ask_source_to_reopen(
        vsock_socket,
        vm_id,
        pause_preceded,
        SOURCE_REOPEN_BOUND,
        u32::MAX,
        false,
    )
    .await
    .map_err(ReopenFailure::into_error)
}

/// Write `network_gate_closed` on the VM's state, and take the boundary's token off it
/// when the gate is open: no resume is owed then. Best-effort: the create's own error
/// already names the VM, and a VM being torn down has no state to write.
async fn record_source_gate(vm_id: &str, closed: bool) {
    let state_manager = crate::state::StateManager::new(paths::state_dir());
    record_source_gate_in(&state_manager, vm_id, closed).await
}

async fn record_source_gate_in(
    state_manager: &crate::state::StateManager,
    vm_id: &str,
    closed: bool,
) {
    match state_manager
        .update_state(vm_id, move |state| {
            state.network_gate_closed = closed;
            if !closed {
                state.boundary_token = None;
            }
        })
        .await
    {
        Ok(_) => {}
        Err(error) => warn!(
            vm_id,
            closed,
            error = %format!("{error:#}"),
            "could not record the source's gate on its state"
        ),
    }
}

/// Refuse a snapshot of a VM whose gate an earlier create left closed, unless the gate
/// can be opened now. The guest is asked once: the reopen is the same one-shot, it does
/// nothing to an open gate, and an operator or a restarted agent may have made it
/// possible since. A source that opens is recorded open and snapshotted as any other.
///
/// The creators call this before anything else: before the global permit, before the
/// staging directory, and outside every step whose failure reopens the source. A refusal
/// that came from inside the prepare ran the whole reopen loop as that prepare's
/// recovery.
async fn refuse_a_source_left_gated(vsock_socket: &Path, vm_id: &str) -> Result<()> {
    let state_manager = crate::state::StateManager::new(paths::state_dir());
    let gated = state_manager
        .load_state(vm_id)
        .await
        .is_ok_and(|state| state.network_gate_closed);
    if !gated {
        return Ok(());
    }
    match ask_source_to_reopen(vsock_socket, vm_id, false, SOURCE_REOPEN_ONE_ASK, 1, true).await {
        Ok(_agent_restarted) => {
            info!(
                vm_id,
                "the gate an earlier snapshot create left closed is open"
            );
            Ok(())
        }
        Err(failure) => Err(failure.into_error().context(format!(
            "snapshot create of VM {vm_id} is refused: its state records its network gate \
             closed since an earlier snapshot create (left closed, or refused a resume \
             without saying), and its guest still does not report it open"
        ))),
    }
}

/// Ask the guest to reopen: at most `max_tries` tries within `bound`. `gated` says
/// whether the VM's state already records the gate closed.
async fn ask_source_to_reopen(
    vsock_socket: &Path,
    vm_id: &str,
    pause_preceded: bool,
    bound: std::time::Duration,
    max_tries: u32,
    gated: bool,
) -> std::result::Result<bool, ReopenFailure> {
    let state_manager = crate::state::StateManager::new(paths::state_dir());
    let state_manager = &state_manager;
    let reopened = reopen_until_open(
        vm_id,
        bound,
        (SOURCE_REOPEN_PAUSE, SOURCE_REOPEN_LEAST_TRY),
        max_tries,
        gated,
        |limit| async move {
            // A state that cannot be read is a try that failed, and is tried again: sent
            // without the token the guest's mark holds, the resume would be refused.
            let args = match resume_args(state_manager, vm_id, pause_preceded).await {
                Ok(args) => args,
                Err(error) => return ReopenTry::Failed(error),
            };
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            match run_fc_agent_command_any_exit(vsock_socket, vm_id, &args, Some(limit)).await {
                Ok(output) => reopen_try_of(vm_id, output),
                Err(error) => ReopenTry::Failed(error),
            }
        },
        |closed| record_source_gate(vm_id, closed),
    )
    .await;
    match reopened {
        Ok(agent_restarted) => Ok(agent_restarted),
        Err(failure @ ReopenFailure::Refused(_)) => Err(failure),
        Err(failure) => {
            let state = state_manager.load_state(vm_id).await.ok();
            let pid = state.as_ref().and_then(|state| state.pid);
            let token = state.and_then(|state| state.boundary_token);
            Err(with_the_resume_by_hand(failure, pid, token.as_deref()))
        }
    }
}

/// Put before a left-gated or stale failure what an operator runs to open the gate by
/// hand. The guest runs only the resume that carries the token in its `owed` mark.
fn with_the_resume_by_hand(
    failure: ReopenFailure,
    pid: Option<u32>,
    token: Option<&str>,
) -> ReopenFailure {
    let exec = match pid {
        Some(pid) => format!("fcvm exec --pid {pid} --vm --"),
        None => "fcvm exec --pid <the VM's fcvm pid> --vm --".to_string(),
    };
    match failure {
        ReopenFailure::LeftGated(error) => {
            let boundary = token
                .map(|token| format!(" --boundary {token}"))
                .unwrap_or_default();
            ReopenFailure::LeftGated(error.context(format!(
                "to open the gate by hand: `{exec} {FC_AGENT_PATH} --resume-snapshot-network\
                 {boundary}`"
            )))
        }
        ReopenFailure::Stale(error, owed) => {
            let held = token.unwrap_or("none");
            let resume = format!("{exec} {FC_AGENT_PATH} --resume-snapshot-network");
            let by_hand = match &owed {
                Some(Some(owed)) => format!(
                    "its guest's owed boundary has the token {owed}. To open the gate by \
                     hand: `{resume} --boundary {owed}`"
                ),
                Some(None) => format!(
                    "its guest's owed boundary has no token. To open the gate by hand: \
                     `{resume}`"
                ),
                // A guest that did not say: the mark holds it. A restarted agent that
                // serves the resume alone refuses this read.
                None => format!(
                    "its guest did not say which token its owed boundary has. To open the \
                     gate by hand, read the mark: `{exec} /usr/bin/cat \
                     /run/fcvm/snapshot-boundary-owed`, then run the resume with the value \
                     after `token=`: `{resume} --boundary <that value>` (with no \
                     `--boundary` when the mark has no `token=` line)"
                ),
            };
            ReopenFailure::Stale(
                error.context(format!(
                    "the token this VM's state holds ({held}) is not the one of the boundary \
                     its guest owes: {by_hand}"
                )),
                owed,
            )
        }
        refused @ ReopenFailure::Refused(_) => refused,
    }
}

/// The loop of [`reopen_source_network`], with the try and the state's record as
/// parameters.
///
/// - Each try is given what is left of `bound` and cut off there, so the loop is over
///   within `bound` of its start. A try is not started for less than `least_try`.
/// - `record(true)` runs before the first try, unless `gated` says the state already
///   holds it, and `record(false)` when a try opens the gate. A guest that refuses (a
///   restore is under way in it, and the gate is the restore's) has the record this call
///   wrote taken back.
/// - `Ok(true)` is a gate opened by a resume that reported the agent's restart.
/// - A source that is still gated at the end is reported as that, by name: it refuses
///   every new TCP connection in both directions until a resume lands, and nothing else
///   in the system says so.
async fn reopen_until_open<F, Fut, R, RFut>(
    vm_id: &str,
    bound: std::time::Duration,
    (pause, least_try): (std::time::Duration, std::time::Duration),
    max_tries: u32,
    mut gated: bool,
    mut reopen: F,
    record: R,
) -> std::result::Result<bool, ReopenFailure>
where
    F: FnMut(std::time::Duration) -> Fut,
    Fut: std::future::Future<Output = ReopenTry>,
    R: Fn(bool) -> RFut,
    RFut: std::future::Future<Output = ()>,
{
    let started = std::time::Instant::now();
    let mut tries = 0u32;
    let recorded_here = !gated;
    if recorded_here {
        gated = true;
        record(true).await;
    }
    loop {
        tries += 1;
        let limit = bound.saturating_sub(started.elapsed());
        let tried = match tokio::time::timeout(limit, reopen(limit)).await {
            Ok(tried) => tried,
            Err(_) => ReopenTry::Failed(anyhow::anyhow!(
                "guest {vm_id} did not answer `fc-agent --resume-snapshot-network` within \
                 {limit:.0?}"
            )),
        };
        let error = match tried {
            ReopenTry::Open | ReopenTry::OpenAfterAgentRestart => {
                if gated {
                    record(false).await;
                }
                if tries > 1 {
                    warn!(
                        vm_id,
                        tries,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "the source's network reopened after failed tries"
                    );
                }
                return Ok(matches!(tried, ReopenTry::OpenAfterAgentRestart));
            }
            ReopenTry::Refused(error) => {
                if recorded_here {
                    record(false).await;
                }
                return Err(ReopenFailure::Refused(error.context(format!(
                    "guest {vm_id} refused to reopen its network: a restore is under way in \
                     it, and its gate is that restore's"
                ))));
            }
            // Not tried again: the same resume gets the same answer. The record written
            // before the first try stays, and so does the token, because the gate can be
            // this source's own and closed.
            ReopenTry::Stale(error, owed) => {
                error!(
                    vm_id,
                    error = %format!("{error:#}"),
                    "CRITICAL: the source VM's guest refused the resume as another \
                     boundary's; its network gate may be closed"
                );
                return Err(ReopenFailure::Stale(
                    error.context(format!(
                        "source VM {vm_id} MAY BE LEFT WITH ITS NETWORK GATE CLOSED: its guest \
                     refused the resume because the resume's token is not the one of the \
                     boundary the guest owes. Its state records the gate closed; the next \
                     `fcvm snapshot create` of it asks again and is refused while the guest \
                     answers the same"
                    )),
                    owed,
                ));
            }
            ReopenTry::Failed(error) => error,
        };
        if tries >= max_tries || started.elapsed() + pause + least_try > bound {
            error!(
                vm_id,
                tries,
                error = %format!("{error:#}"),
                "CRITICAL: the source VM is left with its network gate closed"
            );
            return Err(ReopenFailure::LeftGated(error.context(format!(
                "source VM {vm_id} is LEFT WITH ITS NETWORK GATE CLOSED: {tries} tries over \
                 {:.0?} did not reopen it. It is left running and keeps the connections it \
                 has, and refuses every new TCP connection, in and out, until \
                 `{FC_AGENT_PATH} --resume-snapshot-network` succeeds in it. Its state \
                 records the closed gate; the next `fcvm snapshot create` of it asks again, \
                 clears the record when the gate opens, and is refused while it stays \
                 closed",
                started.elapsed()
            ))));
        }
        warn!(
            vm_id,
            tries,
            error = %format!("{error:#}"),
            "reopening the source's network failed; trying again"
        );
        tokio::time::sleep(pause).await;
    }
}

/// The guest's free page reporting parameter, which holds the order its balloon reports at.
const GUEST_PAGE_REPORTING_ORDER_PATH: &str =
    "/sys/module/page_reporting/parameters/page_reporting_order";

/// Read the order the guest reports free pages at, over the exec channel. A guest that
/// cannot answer leaves the snapshot without an order, which a restore reads as the
/// default (`DEFAULT_PAGE_REPORTING_ORDER`); the snapshot itself does not depend on it.
async fn read_guest_page_reporting_order(vsock_socket: &Path, vm_id: &str) -> Option<u32> {
    let command = [
        "/usr/bin/cat".to_string(),
        GUEST_PAGE_REPORTING_ORDER_PATH.to_string(),
    ];
    let output =
        crate::commands::exec::run_exec_in_vm_captured(vsock_socket, &command, false, vm_id).await;
    let read = match output {
        Ok(output) if output.exit_code == 0 => {
            crate::storage::snapshot::parse_page_reporting_order(&output.stdout)
                .ok_or_else(|| format!("unexpected value {:?}", output.stdout))
        }
        Ok(output) => Err(format!(
            "exit code {}: {}",
            output.exit_code,
            output.stderr.trim()
        )),
        Err(error) => Err(format!("{error:#}")),
    };
    match read {
        Ok(order) => {
            debug!(vm_id, order, "read the guest's free page reporting order");
            Some(order)
        }
        Err(error) => {
            warn!(
                vm_id,
                error,
                default_order = crate::storage::snapshot::DEFAULT_PAGE_REPORTING_ORDER,
                "could not read the guest's free page reporting order; the snapshot records \
                 none and its restores assume the default"
            );
            None
        }
    }
}

/// Run `fc-agent <flag>` in the guest over the exec channel and fail unless it exits 0.
pub(crate) async fn run_fc_agent_one_shot(
    vsock_socket: &Path,
    vm_id: &str,
    args: &[&str],
) -> Result<()> {
    run_fc_agent_command(vsock_socket, vm_id, args)
        .await
        .map(|_| ())
}

/// Run `fc-agent <args>` in the guest over the exec channel, whatever it exits with.
/// With `answer_within`, a guest that takes the command and then sends nothing for that
/// long is given up on.
async fn run_fc_agent_command_any_exit(
    vsock_socket: &Path,
    vm_id: &str,
    args: &[&str],
    answer_within: Option<std::time::Duration>,
) -> Result<crate::commands::exec::ExecOutput> {
    use crate::commands::exec::run_exec_in_vm_captured_within;

    let command: Vec<String> = std::iter::once(FC_AGENT_PATH)
        .chain(args.iter().copied())
        .map(str::to_string)
        .collect();
    let shown = command.join(" ");
    run_exec_in_vm_captured_within(vsock_socket, &command, false, vm_id, answer_within)
        .await
        .with_context(|| format!("running `{shown}` in guest {vm_id}"))
}

/// Run `fc-agent <args>` in the guest over the exec channel and fail unless it exits 0.
async fn run_fc_agent_command(
    vsock_socket: &Path,
    vm_id: &str,
    args: &[&str],
) -> Result<crate::commands::exec::ExecOutput> {
    let shown = format!("{FC_AGENT_PATH} {}", args.join(" "));
    let output = run_fc_agent_command_any_exit(vsock_socket, vm_id, args, None).await?;
    anyhow::ensure!(
        output.exit_code == 0,
        "`{shown}` failed in guest {vm_id} with exit code {}: \
         stdout={:?}, stderr={:?}",
        output.exit_code,
        output.stdout,
        output.stderr
    );
    Ok(output)
}

/// Preserve the primary snapshot error plus every recovery error in execution
/// order. Cleanup failures must never replace the operation that made cleanup
/// necessary, and a successful snapshot is still an error if either recovery
/// step failed.
fn combine_snapshot_boundary_results<T>(
    operation_result: Result<T>,
    hypervisor_resume_result: Result<()>,
    guest_network_resume_result: Result<()>,
) -> Result<T> {
    let mut combined = operation_result;
    for recovery_result in [hypervisor_resume_result, guest_network_resume_result] {
        if let Err(recovery_error) = recovery_result {
            combined = Err(match combined {
                Ok(_) => recovery_error,
                Err(existing) => {
                    anyhow::anyhow!("{existing:#}; additionally: {recovery_error:#}")
                }
            });
        }
    }
    combined
}

/// The memory file a Firecracker snapshot create published, opened by its final path
/// after the atomic rename.
///
/// Measuring the file walks its data runs with two lseek calls per run, and a 128 GiB
/// guest whose 4 KiB pages alternate between zero and nonzero has about 16.8 million
/// runs. So `create_snapshot_core` does not measure it: it returns this, which gives back
/// the global snapshot permit, and its caller calls [`PublishedMemoryFile::log_data_runs`]
/// once it has given back the generation locks and the per-VM snapshot lock. The file is
/// opened while the target's generation lock is still held, so a create that replaces the
/// snapshot afterwards cannot change which file is measured.
#[must_use = "measure it with log_data_runs once the snapshot locks are given back"]
pub struct PublishedMemoryFile {
    snapshot: String,
    file: Result<std::fs::File>,
}

impl PublishedMemoryFile {
    fn open(snapshot: &str, path: &Path) -> Self {
        Self {
            snapshot: snapshot.to_string(),
            file: std::fs::File::open(path).with_context(|| format!("opening {}", path.display())),
        }
    }

    /// Log the memory file's length and how many of its bytes are data. Its data runs are the
    /// guest memory the snapshot stores: the default Firecracker build leaves a Full
    /// snapshot's all-zero pages as holes, and a Diff keeps its base's, because its memory
    /// file starts as a clone of the parent's (FICLONE for an in-place diff, copy_file_range
    /// for a merge, which clones on btrfs), and gains one for each run of its all-zero pages
    /// at least `MERGE_MIN_PUNCH` long, which `punch_in_place_diff` or the merge punches. A
    /// failed measurement is logged and does not fail the snapshot.
    ///
    /// The walk runs on a blocking thread. It is quick only because the file is synced:
    /// Firecracker syncs the memory file it writes, and `punch_in_place_diff` and
    /// merge_diff_snapshot sync the file they finish. On a btrfs file with dirty pages the
    /// same walk measured about 1,000 times slower (13 to 70 s for 8k to 32k runs).
    ///
    /// The walk starts here and logs by itself; the handle is for a caller that waits for it.
    pub fn log_data_runs(self) -> JoinHandle<()> {
        let Self { snapshot, file } = self;
        tokio::task::spawn_blocking(move || {
            let measured = file.and_then(|file| {
                let len = file.metadata().context("reading its length")?.len();
                Ok((len, data_run_bytes(&file)?))
            });
            match measured {
                Ok((memory_len, memory_data_bytes)) => info!(
                    snapshot = %snapshot,
                    memory_len,
                    memory_data_bytes,
                    "measured the snapshot's memory file"
                ),
                Err(e) => warn!(
                    snapshot = %snapshot,
                    error = %format!("{e:#}"),
                    "could not measure the memory file's data runs"
                ),
            }
        })
    }
}

/// Create a snapshot of the running VM.
///
/// # Locking
/// Caller MUST hold the per-VM snapshot lock (via `acquire_vm_snapshot_lock`)
/// before calling this function.
///
/// # Returns
/// The published memory file on success (none for an overlay), for the caller to measure once it has given
/// back its locks, and Err on failure. A normal source is resumed regardless of
/// success/failure after a successful pause. A disposable source remains paused on every
/// post-pause return so it cannot mutate after its prepared startup point.
/// How long each step of a Firecracker snapshot's boundary took, in ms: closing the guest's
/// network gate, the pause, the memory save, the disk reflink and the resume (the
/// hypervisor's and the guest gate's). Logged once per snapshot ("snapshot boundary
/// timings") so a caller can tell which step a slow snapshot spent its time in.
#[derive(Debug, Default)]
struct SnapshotBoundaryTimes {
    elapsed: f64,
    prepare_ms: f64,
    pause_ms: f64,
    save_ms: f64,
    disk_ms: f64,
    resume_ms: f64,
}

impl SnapshotBoundaryTimes {
    /// The time since the previous lap, in ms, rounded to 0.1 ms.
    fn lap(&mut self, started: std::time::Instant) -> f64 {
        let now = started.elapsed().as_secs_f64() * 1000.0;
        let step = now - self.elapsed;
        self.elapsed = now;
        (step * 10.0).round() / 10.0
    }
}

/// Whether the snapshot in `dir` still is the one a VM recorded as its parent, `recorded`.
///
/// A VM records its parent by name, and a create of another VM can replace the snapshot of that
/// name. What this VM did not change since its own parent is not in the new file, which holds
/// another guest's memory. The caller holds the parent's generation lock, so the answer stays
/// true for the whole create.
pub(crate) fn parent_generation_matches(dir: &Path, recorded: Option<uuid::Uuid>) -> bool {
    #[derive(serde::Deserialize)]
    struct Generation {
        generation_id: uuid::Uuid,
    }
    let installed = std::fs::read(dir.join("config.json"))
        .ok()
        .and_then(|json| serde_json::from_slice::<Generation>(&json).ok())
        .map(|config| config.generation_id);
    let matches = installed.is_some() && installed == recorded;
    if !matches {
        info!(
            parent = %dir.display(),
            ?installed,
            ?recorded,
            "the VM's parent snapshot was replaced or removed, or the VM's state does not say \
             which one it was; saving the VM without a parent"
        );
    }
    matches
}

/// Whether a parent's `memory.bin` can be a diff's base: it exists and is the store's own
/// file. A memory file `--memory-dir` put elsewhere (a link) is not: the diff could not share
/// its extents, and merging onto a copy of it would need the whole memory's space on the
/// store, more than a diff's space check asks for. The snapshot is a full one instead.
fn parent_memory_is_a_diff_base(parent_memory: &Path) -> bool {
    std::fs::symlink_metadata(parent_memory).is_ok_and(|m| m.file_type().is_file())
}

/// What a create may do with the memory file of the VM's parent snapshot, named by the parent's
/// directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentMemory<'a> {
    /// The VM has no parent, or its file is not to be used.
    Unused,
    /// Save the pages the VM changed over a copy of it that shares its extents, or write a whole
    /// new file where that is the better way ([`whole_file_from_parent`]).
    DiffBase(&'a Path),
    /// Write a whole new file (`--full`), and read the pages the VM does not have from it.
    Source(&'a Path),
    /// `Source`, and give it back to the store behind the save (`storage::consume`). The caller
    /// holds the parent's generation lock exclusively and a `SoleReader` of its memory file.
    Consumed(&'a Path),
    /// Write only the VM's own pages, over the file itself, which the new snapshot takes over
    /// (`--consume-parent` with `--memory-dir`, `storage::in_place`), or write a whole new file
    /// where that cannot be. The caller holds what it holds for `Consumed`.
    TakenOver(&'a Path),
    /// Write no memory file, only what the VM changed in it (`--overlay`,
    /// `super::snapshot_overlay`). The save leaves the VM's record of what it changed since its
    /// last snapshot as it is, so its diff parent stays the same. Without `sync` nothing of it is
    /// flushed to the disk (`--no-sync`).
    Overlay { base: &'a Path, sync: bool },
}

/// The parent's memory file, when the snapshot is a whole new file that Firecracker completes
/// from it: pages in the VM's memory come from there, and the others from the parent's file.
///
/// A clone of a memory server has only the pages it touched. Without this, a save in one file
/// asks the server for all others, one fault at a time with the VM paused, and they stay in the
/// VM's memory. A difference avoids most of that, but it writes each run of pages to its own
/// place in extents the parent shares. A VM without dirty tracking cannot say what it changed,
/// so its difference is every page it has. One of 96 GiB had 32 GiB in 2 million runs, and the
/// save took 116 to 119 s, 35 of them waiting for btrfs to reserve metadata. The same bytes in
/// file order in a new file took 16 to 22 s to write.
///
/// A VM that tracks its writes keeps the difference, which can be small. These are saved as
/// before, by a difference or by a whole file from the VM's memory alone, and the log says why:
/// - a VM with a balloon: a page it gave back is not in its memory and must not come from the
///   parent;
/// - a VM whose memory maps a file (a restore from the file, or from a memory server in minor
///   mode): Firecracker refuses to complete it from another one. A build that does not report
///   how the memory is backed is asked, and refuses then ([`refused_the_parents_memory`]);
/// - a confined VM (`--confine`): Firecracker writes the file with threads that it starts for the
///   save, and the confined filter lets no thread of a running VMM start another;
/// - a VM whose Firecracker does not take `base_mem_file_path`, or does not say.
///
/// `why_a_difference` is asked when nobody asked for a whole file: a reason to save the VM as a
/// difference although a whole file can be written ([`why_a_difference_is_better`]).
///
/// `Err` carries the reason, or `None` where there is nothing to say (no parent, or a VM that
/// tracks its writes and was not asked for a whole file).
async fn whole_file_from_parent(
    client: &crate::firecracker::FirecrackerClient,
    parent: ParentMemory<'_>,
    confined: bool,
    memory_bytes: u64,
    why_a_difference: impl std::future::Future<Output = Option<&'static str>>,
) -> Result<PathBuf, Option<String>> {
    let (dir, asked) = match parent {
        ParentMemory::Unused | ParentMemory::TakenOver(_) | ParentMemory::Overlay { .. } => {
            return Err(None)
        }
        ParentMemory::DiffBase(dir) => (dir, false),
        ParentMemory::Source(dir) | ParentMemory::Consumed(dir) => (dir, true),
    };
    let memory = dir.join("memory.bin");
    let fits = std::fs::symlink_metadata(&memory)
        .is_ok_and(|meta| meta.file_type().is_file() && meta.len() == memory_bytes);
    let facts = async {
        let version = client.version().await?;
        let takes_a_base = parse_firecracker_version(&version)?.save_base;
        anyhow::Ok((takes_a_base, client.memory_facts().await?))
    };
    let as_before = match facts.await {
        Err(error) => format!("its Firecracker did not say what it can do: {error:#}"),
        Ok((_, facts)) if facts.tracks_dirty_pages && !asked => return Err(None),
        Ok((false, _)) => "its Firecracker cannot do it".to_string(),
        Ok(_) if confined => "it is confined".to_string(),
        Ok((_, facts)) if facts.balloon => "it has a balloon".to_string(),
        Ok((_, facts)) if !facts.anonymous => "its memory maps a file".to_string(),
        Ok(_) if !fits => {
            "the parent has no memory file of its own with the VM's memory size".to_string()
        }
        Ok(_) if asked => return Ok(memory),
        Ok(_) => match why_a_difference.await {
            None => return Ok(memory),
            Some(reason) => reason.to_string(),
        },
    };
    info!(
        parent = %dir.display(),
        reason = %as_before,
        "not completing the VM's memory file from its parent's; saving it as before"
    );
    Err(Some(as_before))
}

/// What a `--consume-parent` refusal says after its reason: the one restore whose VM can be
/// consumed.
pub(crate) const CONSUMABLE_RESTORE: &str =
    "only a VM restored through fcvm's own memory server in copy mode can be consumed \
     (`FCVM_FORCE_UFFD=1 FCVM_UFFD_MODE=copy fcvm snapshot run --snapshot TAG`)";

/// Refuses `--consume-parent` for a Firecracker VM whose memory file cannot be completed from
/// its parent's `dir`, with the reason. It asks the VMM what it can do and changes nothing, so
/// `snapshot create --stop` asks it before it arms the guard that stops the VM (#2722); the
/// create asks again once it holds the parent's generation lock.
pub(crate) async fn ensure_parent_can_be_consumed(
    client: &crate::firecracker::FirecrackerClient,
    dir: &Path,
    confined: bool,
    memory_bytes: u64,
) -> Result<()> {
    match whole_file_from_parent(
        client,
        ParentMemory::Consumed(dir),
        confined,
        memory_bytes,
        std::future::ready(None),
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(reason) => anyhow::bail!(
            "--consume-parent: the VM's memory file cannot be completed from its parent's: {}; \
             nothing was given back and the VM was not stopped. {CONSUMABLE_RESTORE}",
            reason.as_deref().unwrap_or("no reason given")
        ),
    }
}

/// Why a VM that cannot say what it changed is better saved as a difference, or `None` for a
/// whole file.
///
/// A difference writes the pages the VM has, a whole file the parent's data too, but a page costs
/// a difference more: 3.5 s for each GiB the VM had, against 0.3 s for each GiB of the file (a VM
/// of 96 GiB with 32 GiB in memory, btrfs). So a whole file is the faster one from about a tenth
/// of the parent's data. It shares nothing with the parent, so it is taken from an eighth.
///
/// The free space is read as it is now. A create that needs a whole file waits for deleted
/// snapshots to free theirs, and this one does not need it.
fn why_a_difference_is_better(
    vm_bytes: Option<u64>,
    parent_data_bytes: Option<u64>,
    free_bytes: Option<u64>,
    whole_bytes: u64,
) -> Option<&'static str> {
    match (vm_bytes, parent_data_bytes) {
        (Some(vm), Some(parent)) if vm.saturating_mul(8) >= parent => {}
        (Some(_), Some(_)) => return Some("it has little of its memory, so a difference is short"),
        _ => return Some("how much of its memory it has cannot be read"),
    }
    free_bytes
        .is_some_and(|free| free < whole_bytes)
        .then_some("the store has no room for a whole file")
}

/// The bytes of memory a process has, in memory and swapped out, as `/proc/<pid>/status` says.
fn process_memory_bytes(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let mut bytes = None;
    for line in status.lines() {
        let Some((field, value)) = line.split_once(':') else {
            continue;
        };
        // Hugetlb pages are not part of the resident set.
        if matches!(field, "VmRSS" | "VmSwap" | "HugetlbPages") {
            let kib: u64 = value.trim().strip_suffix(" kB")?.trim().parse().ok()?;
            bytes = Some(bytes.unwrap_or(0) + kib * 1024);
        }
    }
    bytes
}

/// Whether Firecracker refused to complete the memory file from the parent's. It does so before
/// it writes anything (`CreateSnapshotError::Base`), so the VM can still be saved without it.
fn refused_the_parents_memory(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("Cannot take absent pages from base_mem_file_path")
}

/// Begin the reclaim owner of a memory file `--memory-dir` is about to create at `target`,
/// with the file recorded as a plain temporary: until the snapshot is published, every build's
/// reclaim removes it.
fn begin_memory_file_owner(target: &Path) -> Result<crate::reclaim::Owner> {
    let id = target
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("a memory file has a name")?;
    let owner = crate::reclaim::Owner::begin(id)?;
    owner.record(crate::reclaim::Resource::Temp {
        path: target.to_path_buf(),
    })?;
    Ok(owner)
}

/// Just before the snapshot whose `memory.bin` will be `link` is published: record the memory
/// file `target` as one a reclaim keeps once that link names it, then drop its plain temporary
/// record. A create killed after publishing, before it discards the owner, then leaves the
/// published file in place: a build that knows `LinkedMemory` sees the link, and an older
/// build reads the kind as unknown and leaves the file alone.
fn hand_memory_file_to_publication(
    owner: &crate::reclaim::Owner,
    target: &Path,
    link: &Path,
) -> Result<()> {
    // absolute, so a reclaim from another working directory checks the same link
    let link =
        std::path::absolute(link).with_context(|| format!("resolving {}", link.display()))?;
    owner.record(crate::reclaim::Resource::LinkedMemory {
        path: target.to_path_buf(),
        link,
    })?;
    let id = target
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("a memory file has a name")?;
    crate::reclaim::forget(
        id,
        |resource| matches!(resource, crate::reclaim::Resource::Temp { path } if path == target),
    )
}

/// Whether the VM of a Firecracker that says `version` can have its own pages written over its
/// parent's memory file. A balloon gives pages back by its own rules, and huge pages are not
/// mapped from the file.
fn ensure_pages_can_be_saved_in_place(version: &str, balloon: bool, hugepages: bool) -> Result<()> {
    anyhow::ensure!(
        parse_firecracker_version(version)?.mem_map,
        "its Firecracker ({version}) cannot say where its memory is"
    );
    anyhow::ensure!(!balloon, "it has a balloon");
    anyhow::ensure!(!hugepages, "it is on huge pages");
    Ok(())
}

/// The parent's memory file in `memory_dir`, when the VM's own pages can be written over it for the
/// snapshot of `config`. Otherwise a whole new file is written, the parent is left as it is, and
/// the log says why.
async fn parents_file_to_take_over(
    client: &crate::firecracker::FirecrackerClient,
    parent: &Path,
    memory_dir: &Path,
    config: &crate::storage::snapshot::SnapshotConfig,
) -> Option<crate::storage::in_place::InPlace> {
    let prepared = async {
        let version = client.version().await?;
        let balloon = client.memory_facts().await?.balloon;
        ensure_pages_can_be_saved_in_place(&version, balloon, config.metadata.hugepages)?;
        let vmm = api_socket_peer_pid(client.socket_path())
            .await
            .context("finding its Firecracker")?;
        crate::storage::in_place::InPlace::prepare(
            vmm,
            parent,
            memory_dir,
            u64::from(config.metadata.memory_mib) << 20,
        )
    };
    match prepared.await {
        Ok(prepared) => Some(prepared),
        Err(error) => {
            info!(
                snapshot = %config.name,
                parent = %parent.display(),
                reason = %format!("{error:#}"),
                "not saving over the parent's memory file; writing a whole new one"
            );
            None
        }
    }
}

/// Why a create that leaves its VM running takes nothing from it.
const ONLY_WITH_STOP: &str =
    "the memory file under a VM is used up only by a create that stops the VM";

/// Write the VM's own pages over the parent's memory file, which becomes the file behind `link`, the
/// new snapshot's `memory.bin`. Returns the file's reclaim record and its path.
async fn write_in_place(
    save: crate::storage::in_place::InPlace,
    map: PathBuf,
    memory_dir: &Path,
    link: PathBuf,
    snapshot: &str,
    vm: super::interrupt::Ended,
) -> Result<(crate::reclaim::Owner, PathBuf)> {
    let next = crate::storage::disk::linked_memory_target(memory_dir);
    let (written, owner, next) = tokio::task::spawn_blocking(move || {
        save.write(&map, &next, &link, || begin_memory_file_owner(&next), vm)
            .map(|(written, owner)| (written, owner, next))
    })
    .await
    .context("the thread that saves the VM's memory ended")?
    .context("writing the VM's memory over its parent's")?;
    info!(
        snapshot = %snapshot,
        memory_file = %next.display(),
        written_bytes = written.bytes,
        runs = written.runs,
        lookup_us = written.lookup_us,
        write_us = written.write_us,
        "memory file written over the parent's"
    );
    Ok((owner, next))
}

/// How long a memory snapshot's pause and save may take: `max(300, mem_gib * 10)` seconds
/// (64 GiB is 640 s, 128 GiB 1280 s). 64 GiB at about 500 MB/s takes 128 s for a full
/// snapshot, and dirty-page tracking costs two to three times that.
pub(crate) fn snapshot_timeout_secs(memory_mib: impl Into<u64>) -> u64 {
    std::cmp::max(300, (memory_mib.into() / 1024) * 10)
}

/// Refuses `--copy-ahead` for a VM whose Firecracker cannot do it, before anything is changed.
pub(crate) async fn ensure_can_copy_ahead(
    client: &crate::firecracker::FirecrackerClient,
    confined: bool,
) -> Result<()> {
    anyhow::ensure!(
        !confined,
        "--copy-ahead: the VM is confined, and its Firecracker cannot start the threads that copy"
    );
    let version = client.version().await?;
    anyhow::ensure!(
        parse_firecracker_version(&version)?.copy_ahead,
        "--copy-ahead: the VM's Firecracker ({version}) cannot do it. A VM started with this \
         fcvm's Firecracker can"
    );
    anyhow::ensure!(
        client.memory_facts().await?.tracks_dirty_pages,
        "--copy-ahead: the VM does not track dirty pages (it was started with --no-snapshot or \
         restored with --no-dirty-tracking), so what changes during the copy would not be known"
    );
    Ok(())
}

/// Has Firecracker write the VM's memory to `memory_file` while the VM runs, and waits until
/// only the pages that changed in the last round are left for the pause. Gives the bytes of the
/// first round, which for a Diff are what the VM changed since its parent. After an error the
/// caller cancels the copy.
async fn copy_memory_ahead(
    client: &crate::firecracker::FirecrackerClient,
    snapshot: &str,
    snapshot_type: &str,
    memory_file: &Path,
    limit: std::time::Duration,
) -> Result<u64> {
    use crate::firecracker::api::CopyAheadState;

    let started = std::time::Instant::now();
    // One that a killed create left.
    client.cancel_copy_ahead().await?;
    client
        .start_copy_ahead(snapshot_type, &memory_file.display().to_string())
        .await?;
    let copy = loop {
        let copy = client.copy_ahead().await?;
        match copy.state {
            CopyAheadState::Ready => break copy,
            CopyAheadState::Copying => {}
            CopyAheadState::Failed | CopyAheadState::None => anyhow::bail!(
                "Firecracker ended the copy: {}",
                copy.error.as_deref().unwrap_or("it was cancelled")
            ),
        }
        anyhow::ensure!(
            started.elapsed() < limit,
            "the copy was not done after {} s",
            limit.as_secs()
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let ms = |us: u64| (us as f64 / 100.0).round() / 10.0;
    let rounds: Vec<String> = copy
        .rounds
        .iter()
        .map(|round| {
            let (copy, pause) = (ms(round.copy_us), ms(round.pause_us));
            format!(
                "{} bytes in {copy} ms, vCPUs stopped {pause} ms",
                round.bytes
            )
        })
        .collect();
    info!(
        snapshot,
        copy_ahead_ms = ms(started.elapsed().as_micros() as u64),
        copied_bytes = copy.rounds.iter().map(|round| round.bytes).sum::<u64>(),
        vcpu_stops_ms = ms(copy.rounds.iter().map(|round| round.pause_us).sum()),
        rounds = %rounds.join("; "),
        "memory copied ahead of the pause"
    );
    Ok(copy.rounds.first().map_or(0, |round| round.bytes))
}

/// Flushes the memory file and the state that a create with `--copy-ahead` did not flush in the
/// pause.
async fn flush_after_the_pause(files: [PathBuf; 2]) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        files.iter().try_for_each(|path| {
            std::fs::File::open(path)
                .and_then(|file| file.sync_all())
                .with_context(|| format!("flushing {}", path.display()))
        })
    })
    .await
    .context("the thread that flushes the snapshot ended")?
}

#[allow(clippy::too_many_arguments)]
pub async fn create_snapshot_core(
    client: &crate::firecracker::FirecrackerClient,
    mut snapshot_config: crate::storage::snapshot::SnapshotConfig,
    disk_path: &Path,
    vsock_socket_path: &Path,
    parent_memory: ParentMemory<'_>,
    confined: bool,
    extra_files: SnapshotExtraFiles<'_>,
    source_disposition: SnapshotSourceDisposition,
    memory_dir: Option<&Path>,
    copy_ahead: bool,
    vm_lock: &std::fs::File,
    lent_guard: Option<super::snapshot_guard::SourceGuard>,
    source: SourceGuest,
    departure: Option<crate::proxy::Departure<'_>>,
    interrupt: Option<&super::interrupt::Interrupt>,
) -> Result<Option<PublishedMemoryFile>> {
    use crate::firecracker::api::{SnapshotCreate, VmState as ApiVmState};

    // First, before the permit and before anything is staged: a source an earlier
    // create left gated is asked once more, and refused if it stays closed.
    refuse_a_source_left_gated(vsock_socket_path, &snapshot_config.vm_id).await?;
    let image_disk = snapshot_config.metadata.image_disk_path.as_deref();
    ensure_the_vms_disks_are_whole(disk_path, image_disk)?;

    // Acquire snapshot concurrency permit BEFORE pausing the VM.
    // This prevents dirty_ratio throttling when many VMs snapshot simultaneously.
    let _permit = snapshot_semaphore()
        .acquire()
        .await
        .map_err(|e| anyhow::anyhow!("snapshot semaphore closed: {}", e))?;

    // Pause timeout: should be fast (just pauses vCPU threads). 30s is generous.
    // Snapshot timeout: scales with memory size for large VMs (`snapshot_timeout_secs`).
    let snapshot_timeout_secs = snapshot_timeout_secs(snapshot_config.metadata.memory_mib);

    // A source that keeps running gets a guard before anything changes it: a process that
    // undoes the prepare and the pause if this create stops without reopening the source,
    // SIGKILL included (#1936, `snapshot_guard`). It holds what it needs from the fork, so
    // nothing waits for it to start; the stand-down after the reopen checks that it did.
    // A `--gpu-warm` create spawned its guard before it parked the GPUs and lends it here:
    // this create then reports its reopen to it and the caller stands it down.
    let mut source_guard = match source_disposition {
        SnapshotSourceDisposition::Resume => Some(match lent_guard {
            Some(guard) => guard,
            None => super::snapshot_guard::SourceGuard::spawn(
                &super::snapshot_guard::GuardTarget {
                    hypervisor: crate::cli::Hypervisor::Firecracker,
                    api_socket: client.socket_path(),
                    vsock_socket: Some(vsock_socket_path),
                    vm_id: &snapshot_config.vm_id,
                    snapshot: &snapshot_config.name,
                    resume_timeout: std::time::Duration::from_secs(snapshot_timeout_secs),
                    create_token: None,
                },
                vm_lock,
            )?,
        }),
        SnapshotSourceDisposition::LeavePaused => None,
    };

    // Derive directories from snapshot config (memory_path's parent is the snapshot dir)
    let snapshot_dir = snapshot_config
        .memory_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid memory_path in snapshot config"))?
        .to_path_buf();
    let snapshot_dir = snapshot_dir.as_path();
    let temp_snapshot_dir = snapshot_sibling(snapshot_dir, "creating");
    let _create_in_flight = mark_create_in_flight(snapshot_dir);
    // --memory-dir is made ready (created, and checked private and outside the snapshots)
    // before anything else, so the free-space check below reads its filesystem.
    let memory_dir = match memory_dir {
        Some(dir) => Some(crate::storage::disk::prepare_memory_dir(
            dir,
            snapshot_dir.parent().unwrap_or(snapshot_dir),
        )?),
        None => None,
    };
    let memory_dir = memory_dir.as_deref();

    let memory_bytes = (snapshot_config.metadata.memory_mib as u64) * 1024 * 1024;
    // A memory file in --memory-dir takes its space there (a tmpfs's size limit).
    let space_dir = memory_dir.unwrap_or(snapshot_dir);
    let whole_bytes = snapshot_space_required(snapshot_config.metadata.memory_mib, false);
    let why_a_difference = async {
        use std::os::unix::fs::MetadataExt;
        let ParentMemory::DiffBase(parent) = parent_memory else {
            return None;
        };
        let vmm = api_socket_peer_pid(client.socket_path()).await;
        why_a_difference_is_better(
            vmm.and_then(process_memory_bytes),
            std::fs::metadata(parent.join("memory.bin"))
                .ok()
                .map(|meta| meta.blocks() * 512),
            available_bytes(existing_or_parent(space_dir)),
            whole_bytes,
        )
    };
    let whole_file_base = match whole_file_from_parent(
        client,
        parent_memory,
        confined,
        memory_bytes,
        why_a_difference,
    )
    .await
    {
        Ok(base) => Some(base),
        Err(reason) if matches!(parent_memory, ParentMemory::Consumed(_)) => anyhow::bail!(
            "--consume-parent: the VM's memory file cannot be completed from its parent's: {}; \
             nothing was given back. {CONSUMABLE_RESTORE}",
            reason.as_deref().unwrap_or("no reason given")
        ),
        Err(_) => None,
    };
    let consumes_parent = matches!(parent_memory, ParentMemory::Consumed(_));
    if let Some(base) = &whole_file_base {
        info!(
            snapshot = %snapshot_config.name,
            parent = %base.display(),
            "writing a whole memory file, with the pages the VM does not have from its parent's"
        );
    }

    // Only for a VM that stays paused: its pages are written after a VM that goes on would have
    // been resumed.
    let stays_paused = source_disposition == SnapshotSourceDisposition::LeavePaused;
    let mut in_place = match (parent_memory, memory_dir) {
        (ParentMemory::TakenOver(parent), Some(dir)) if stays_paused => {
            parents_file_to_take_over(client, parent, dir, &snapshot_config).await
        }
        _ => None,
    };

    // Determine base memory for diff snapshot support.
    //
    // Firecracker resets the dirty bitmap after each snapshot, so the diff only
    // contains pages dirtied since the LAST snapshot (not the original restore).
    // The merge base MUST be the immediate parent — skipping levels corrupts memory.
    //
    // The caller provides the parent's directory from VmState.config.snapshot_name,
    // which tracks the last snapshot created from (or restored into) this VM.
    // This is always the correct diff base.
    let parent_snapshot_dir = match parent_memory {
        ParentMemory::DiffBase(dir) if whole_file_base.is_none() => Some(dir),
        _ => None,
    };
    let (has_base, base_memory_source, diff_parent_name) =
        if let Some(parent_dir) = parent_snapshot_dir {
            let parent_memory = parent_dir.join("memory.bin");
            if parent_memory_is_a_diff_base(&parent_memory) {
                let parent_name = parent_dir
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| parent_dir.display().to_string());
                info!(
                    snapshot = %snapshot_config.name,
                    parent = %parent_dir.display(),
                    "using parent memory.bin as diff base"
                );
                (true, Some(parent_memory), Some(parent_name))
            } else {
                (false, None, None)
            }
        } else {
            (false, None, None)
        };

    // Clean up stale snapshot directory (e.g., from a previous aborted attempt).
    // A directory with memory.bin but no config.json is incomplete — remove it
    // to prevent confusion and reclaim disk space.
    if snapshot_dir.exists() && has_no_config(snapshot_dir) {
        info!(snapshot = %snapshot_config.name, "cleaning up stale snapshot directory");
        let _ = crate::storage::disk::remove_snapshot_dir(snapshot_dir).await;
    }

    let snapshot_type = if has_base { "Diff" } else { "Full" };

    // Check available disk space before attempting snapshot.
    // Failing ENOSPC mid-snapshot corrupts the VM (Firecracker can't resume properly).
    {
        let required_bytes = match &whole_file_base {
            Some(parent) if consumes_parent => {
                let parent = parent.clone();
                tokio::task::spawn_blocking(move || {
                    crate::storage::consume::space_required(&parent, memory_bytes)
                })
                .await
                .context("reading the extents of the parent's memory file")?
            }
            _ if in_place.is_some() => in_place.as_ref().map_or(0, |it| it.space_required()),
            // An overlay is no longer than a diff.
            _ => snapshot_space_required(
                snapshot_config.metadata.memory_mib,
                has_base || matches!(parent_memory, ParentMemory::Overlay { .. }),
            ),
        };
        if let Some(available_bytes) = snapshot_space_available(space_dir, required_bytes).await {
            if available_bytes < required_bytes {
                return Err(SnapshotSpaceShortfall {
                    kind: if has_base { "diff" } else { "full" },
                    required_bytes,
                    available_bytes,
                    path: space_dir.to_path_buf(),
                }
                .into());
            }
        }
    }

    info!(
        snapshot = %snapshot_config.name,
        snapshot_type = snapshot_type,
        has_base = has_base,
        "creating {} snapshot",
        snapshot_type.to_lowercase()
    );

    // Clean up any leftover temp directory from previous failed attempt
    let stage_started = std::time::Instant::now();
    let _staging = record_snapshot_staging(snapshot_dir)?;
    crate::storage::disk::clear_staging(&temp_snapshot_dir).await?;

    // A diff snapshot whose parent's directory is a btrfs subvolume is staged as a subvolume
    // snapshot of it, which brings the parent's memory file along at the cost of one
    // transaction commit. Any other snapshot directory is created as a subvolume where the
    // store allows, so that the snapshots taken after it can be staged that way. A parent
    // memory file of another length cannot take the diff in place, so it is not staged.
    let parent_fits = base_memory_source
        .as_ref()
        .and_then(|base| std::fs::metadata(base).ok())
        .is_some_and(|meta| meta.len() == memory_bytes);
    let staged = match parent_snapshot_dir {
        Some(parent_dir) if has_base && parent_fits => {
            crate::storage::disk::stage_from_parent_subvolume(parent_dir, &temp_snapshot_dir)
                .await?
        }
        _ => false,
    };
    // A snapshot whose memory is in --memory-dir is a full one, and nothing is staged into
    // its directory later, so an ordinary directory serves: a subvolume would only add the
    // transaction commit a file fsynced in a new subvolume forces.
    if !staged {
        if memory_dir.is_some() {
            crate::paths::ensure_dir_async(&temp_snapshot_dir)
                .await
                .context("creating temp snapshot directory")?;
        } else {
            crate::storage::disk::create_dir_or_subvolume(&temp_snapshot_dir)
                .await
                .context("creating temp snapshot directory")?;
        }
    }

    // A diff snapshot is written in place when its memory file shares the parent's extents:
    // Firecracker writes the dirty pages into it, so there is no diff file to merge afterwards.
    // The file comes from the staged subvolume snapshot, or is a clone of the parent's made
    // here, before the pause. Otherwise Firecracker writes the dirty pages to a sparse
    // memory.diff, merged onto a copy of the parent's memory.bin after the resume. A full
    // snapshot writes memory.bin.
    let diff_in_place = match base_memory_source.as_ref() {
        Some(_) if has_base && staged => {
            staged_memory_takes_in_place_diff(
                &temp_snapshot_dir.join("memory.bin"),
                memory_bytes,
                &snapshot_config.name,
            )
            .await
        }
        Some(base) if has_base => {
            clone_base_for_in_place_diff(
                base,
                &temp_snapshot_dir.join("memory.bin"),
                memory_bytes,
                &snapshot_config.name,
            )
            .await
        }
        _ => Ok(false),
    };
    let diff_in_place = match diff_in_place {
        Ok(in_place) => in_place,
        Err(e) => {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(e);
        }
    };
    // A staged memory file that cannot take the diff goes with its whole subvolume, and the
    // diff is written to memory.diff in a fresh directory and merged.
    if staged && !diff_in_place {
        crate::storage::disk::clear_staging(&temp_snapshot_dir).await?;
        crate::storage::disk::create_dir_or_subvolume(&temp_snapshot_dir)
            .await
            .context("creating temp snapshot directory")?;
    }
    let stage_ms = stage_started.elapsed().as_secs_f64() * 1000.0;
    // The new memory file is a new inode that shares the parent's extents and none of its page
    // cache, so its restores would read from disk every page the parent's restores had cached.
    // The parent's cached pages are read into it beside the rest of the create (storage::inherit).
    let mut inheritance = match base_memory_source.as_ref() {
        Some(base) if has_base && diff_in_place => crate::storage::inherit::inherit_page_cache(
            &snapshot_config.name,
            base,
            &temp_snapshot_dir.join("memory.bin"),
        ),
        _ => None,
    };
    let temp_memory_path = if has_base && !diff_in_place {
        temp_snapshot_dir.join("memory.diff")
    } else {
        temp_snapshot_dir.join("memory.bin")
    };
    let temp_vmstate_path = temp_snapshot_dir.join("vmstate.bin");
    // The reclaim record of a memory file in --memory-dir, discarded just before publication.
    let mut memory_file_owner: Option<(crate::reclaim::Owner, PathBuf)> = None;
    let mut overlay_save = match parent_memory {
        ParentMemory::Overlay { base, .. } => {
            let prepared = super::snapshot_overlay::OverlaySave::prepare(
                client,
                base,
                &snapshot_config,
                &temp_snapshot_dir,
            );
            match prepared.await {
                Ok(save) => Some(save),
                Err(error) => {
                    let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
                    return Err(error.context(super::snapshot_overlay::Untouched));
                }
            }
        }
        _ => None,
    };
    let mut overlay_written = None;
    let flushes = !matches!(parent_memory, ParentMemory::Overlay { sync: false, .. });
    // A VM that stays paused writes nothing to its disks any more, so an overlay reads them where
    // they are, and no copy of them is made.
    let reads_own_disks =
        overlay_save.is_some() && source_disposition == SnapshotSourceDisposition::LeavePaused;
    // Where Firecracker says where the VM's memory is, for a save over the parent's file.
    let memory_map_path = temp_snapshot_dir.join("memory.map");
    // The state of a snapshot whose memory is gone after a reboot needs no flush.
    // Memory copied ahead is flushed with the state after the resume.
    let sync_snapshot_files = if copy_ahead || !flushes {
        Some(false)
    } else {
        in_place
            .is_some()
            .then(|| !memory_dir.is_some_and(crate::storage::in_place::is_lost_at_a_reboot))
    };
    if !has_base && overlay_save.is_none() && in_place.is_none() {
        let created = match memory_dir {
            Some(dir) => {
                // Recorded before it exists: a create killed before it publishes leaves the
                // file to the next sweep instead of to the memory directory forever.
                let target = crate::storage::disk::linked_memory_target(dir);
                begin_memory_file_owner(&target)
                    .and_then(|owner| {
                        crate::storage::disk::create_linked_memory_file(
                            &target,
                            &temp_memory_path,
                        )?;
                        Ok(owner)
                    })
                    .map(|owner| {
                        info!(snapshot = %snapshot_config.name, memory_file = %target.display(),
                            "writing the memory file outside the snapshot directory");
                        memory_file_owner = Some((owner, target.clone()));
                    })
            }
            None => create_memory_file_nodatacow(&temp_memory_path, &snapshot_config.name),
        };
        if let Err(e) = created {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(e);
        }
    }

    let pause_client = client.with_timeout(std::time::Duration::from_secs(30));
    let snapshot_client =
        client.with_timeout(std::time::Duration::from_secs(snapshot_timeout_secs));

    // The block size the guest reports free pages in decides how many mappings a restore
    // that splits guest memory can need (`free_page_reporting_shortfall` in
    // snapshot.rs). It is read before the gate closes, so the read adds nothing to the
    // gated window, and it is a read of a sysfs parameter, so the source is left as it
    // was. The guest can change it between this read and the pause, as a clone can after
    // its restore; the record is the order the guest held immediately before the snapshot.
    if snapshot_config.metadata.balloon_free_page_reporting {
        snapshot_config.metadata.page_reporting_order =
            read_guest_page_reporting_order(vsock_socket_path, &snapshot_config.vm_id).await;
    }

    // While the guest still runs and its network is open.
    let mut copied_ahead = None;
    if copy_ahead {
        let limit = std::time::Duration::from_secs(snapshot_timeout_secs);
        let name = &snapshot_config.name;
        let copied = copy_memory_ahead(client, name, snapshot_type, &temp_memory_path, limit);
        match copied.await {
            Ok(bytes) => copied_ahead = Some(bytes),
            Err(error) => {
                let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
                return Err(error.context("copying the VM's memory ahead of the pause"));
            }
        }
    }

    // Close the guest's new-flow gate immediately before pausing. The manifest
    // written by this command is captured in guest memory, creating the exact
    // socket-generation boundary that restore cleanup consumes.
    //
    // failpoint: widen the window before preparation — never sleep after the
    // gate closes and before the pause.
    failpoint::hit_async("snapshot.pre_pause").await;
    if let Some(interrupt) = interrupt {
        // Until here a signal ends this process, and the VM has not been touched.
        let listening = interrupt.listen().and_then(|()| match consumes_parent {
            // The VM cannot run on once the save has begun to give its parent's memory back.
            true => interrupt.too_late(),
            false => Ok(()),
        });
        if let Err(error) = listening {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(error);
        }
    }
    if let Some(guard) = source_guard.as_mut() {
        if let Err(error) = guard.arm().await {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(error);
        }
    }
    info!(snapshot = %snapshot_config.name, "preparing guest network and pausing VM for snapshot");
    let boundary_started = std::time::Instant::now();
    let mut boundary = SnapshotBoundaryTimes::default();
    if let Err(error) = run_snapshot_network_command(
        vsock_socket_path,
        &snapshot_config.vm_id,
        "--prepare-snapshot-network",
        source,
    )
    .await
    {
        // The exec transport can lose the reply after fc-agent has already
        // closed the gate. Recovery is safe to issue after every invoked
        // prepare: the guest runs both commands under one flock with this
        // create's token, so this reopen either follows the prepare or makes a
        // prepare that has not taken the lock yet refuse. No hypervisor pause
        // was invoked yet.
        let operation_error =
            error.context("preparing guest network boundary for Firecracker snapshot");
        let guest_network_resume_result = reopen_source_after_failed_prepare(
            vsock_socket_path,
            &snapshot_config.vm_id,
            &operation_error,
        )
        .await
        .context("reopening guest network after Firecracker preparation failure");
        if let Some(guard) = source_guard.take() {
            let _ = guard.disarm().await;
        }
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        return combine_snapshot_boundary_results(
            Err(operation_error),
            Ok(()),
            guest_network_resume_result,
        );
    }
    boundary.prepare_ms = boundary.lap(boundary_started);
    // A guard that cannot be told about the pause cannot undo it: fail closed, before the
    // pause, reopening the guest as after a failed prepare.
    if let Some(guard) = source_guard.as_mut() {
        if let Err(error) = guard.mark(super::snapshot_guard::PAUSE).await {
            drop(source_guard.take());
            let guest_network_resume_result =
                reopen_source_network(vsock_socket_path, &snapshot_config.vm_id, false)
                    .await
                    .map(|_agent_restarted| ())
                    .context("reopening guest network after the snapshot source guard was lost");
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return combine_snapshot_boundary_results(
                Err(error.context("the snapshot source guard is gone; not pausing the VM")),
                Ok(()),
                guest_network_resume_result,
            );
        }
    }
    let pause_result = pause_client
        .patch_vm_state(ApiVmState {
            state: "Paused".to_string(),
        })
        .await
        .context("pausing VM for snapshot");
    boundary.pause_ms = boundary.lap(boundary_started);

    // A pause API error is ambiguous: the VMM may have paused before its reply
    // failed. Attempt a hypervisor resume even on error, then reopen the guest
    // gate only after that attempt so the command can run if the VM recovered.
    if let Err(pause_error) = pause_result {
        record_vsock_reset_for_snapshot(&snapshot_config.vm_id, &snapshot_config.name).await;
        let hypervisor_resume_result = snapshot_client
            .patch_vm_state(ApiVmState {
                state: "Resumed".to_string(),
            })
            .await
            .context("resuming VM after Firecracker pause failure");
        if let Err(error) = &hypervisor_resume_result {
            error!(snapshot = %snapshot_config.name, error = %error,
                "CRITICAL: failed to resume VM after pause error — VM may be paused!");
        }
        let guest_network_resume_result =
            resume_paused_source(vsock_socket_path, &snapshot_config.vm_id)
                .await
                .context("reopening guest network after Firecracker pause failure");
        if let Some(guard) = source_guard.take() {
            let _ = guard.disarm().await;
        }
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        return combine_snapshot_boundary_results(
            Err(pause_error),
            hypervisor_resume_result,
            guest_network_resume_result,
        );
    }

    // VM is now paused — we MUST resume it before returning, no matter what.
    let mut use_diff = has_base;
    // A diff the Full retry set aside, removed once the VM is resumed.
    let mut set_aside_diff: Option<PathBuf> = None;
    // The snapshot's balloon record comes from the VMM, which is the authority on
    // its device: the target can be changed on the API socket after boot and
    // nothing writes that to the VM's state. Read here, with the VM paused and
    // right before the save, it is the target the saved device holds, for every
    // creator that comes through this function. The free page reporting switch
    // comes from the same GET, and a device that has it is tested for a guest that
    // left it inactive (`snapshot_balloon_device`). A failed read and an inactive
    // device both skip the save and are reported through the recovery below, which
    // resumes the VM.
    let balloon_result = snapshot_balloon_device(&pause_client).await;
    let mut snapshot_result = match balloon_result {
        Ok(device) => {
            snapshot_config.metadata.record_balloon(device);
            // failpoint: hold between the read of the balloon and the save, where a
            // target set by `fcvm balloon` must not land.
            failpoint::hit_async("snapshot.post_balloon_read_pre_save").await;
            let map = match &overlay_save {
                Some(save) => Some(save.map().display().to_string()),
                None => in_place
                    .is_some()
                    .then(|| memory_map_path.display().to_string()),
            };
            let save = |base: Option<&PathBuf>| {
                snapshot_client.create_snapshot(SnapshotCreate {
                    snapshot_type: Some(snapshot_type.to_string()),
                    snapshot_path: temp_vmstate_path.display().to_string(),
                    mem_file_path: map
                        .is_none()
                        .then(|| temp_memory_path.display().to_string()),
                    mem_map_path: map.clone(),
                    base_mem_file_path: base.map(|base| base.display().to_string()),
                    sync_snapshot_files,
                })
            };
            let consume = match &whole_file_base {
                Some(base) if consumes_parent => {
                    Some(interrupt.context(ONLY_WITH_STOP).and_then(|vm| {
                        let fresh = &temp_memory_path;
                        crate::storage::consume::ConsumeParent::start(base.clone(), fresh, vm.end())
                    }))
                }
                _ => None,
            };
            let saved = match consume.transpose() {
                Err(error) => Err(error),
                Ok(Some(consume)) => {
                    let saved = save(whole_file_base.as_ref()).await;
                    let succeeded = saved.is_ok();
                    if let Err(error) =
                        tokio::task::spawn_blocking(move || consume.finish(succeeded))
                            .await
                            .map_err(anyhow::Error::from)
                            .and_then(|done| done)
                    {
                        warn!(snapshot = %snapshot_config.name, error = %format!("{error:#}"),
                            "could not give all of the parent's memory file back");
                    }
                    saved
                }
                Ok(None) => save(whole_file_base.as_ref()).await,
            };
            let saved = match saved {
                Err(error)
                    if whole_file_base.is_some()
                        && !consumes_parent
                        && refused_the_parents_memory(&error) =>
                {
                    warn!(snapshot = %snapshot_config.name, error = %format!("{error:#}"),
                        "saving the VM's memory without its parent's file");
                    save(None).await
                }
                saved => saved,
            };
            saved.context("creating Firecracker snapshot")
        }
        Err(error) => Err(error),
    };

    if let (true, Some(save)) = (snapshot_result.is_ok(), overlay_save.take()) {
        // Now, because the memory is read from the paused VM.
        let own = reads_own_disks.then(|| {
            let runtime = runtime_disks_of(disk_path, &snapshot_config.vm_id);
            let extra = snapshot_config.metadata.extra_disks.iter();
            overlay_disks(
                disk_path.to_path_buf(),
                extra.map(|disk| runtime.join(&disk.filename)),
            )
        });
        snapshot_result = match own.transpose() {
            Ok(own) => save.memory(&temp_snapshot_dir, own).await,
            Err(error) => Err(error),
        }
        .map(|written| overlay_written = Some(written));
    }
    // Validate diff snapshot: detect KVM dirty page tracking failure.
    //
    // On ARM64 under load, KVM can silently lose the dirty bitmap — the diff snapshot
    // captures only device-emulation pages (~94 KB) while missing all guest OS writes
    // (~37-43 MB). Restoring such a snapshot kernel-panics with:
    //   "stack-protector: Kernel stack is corrupted in: do_idle"
    // because the vmstate has startup-time registers but memory has pre-start content.
    //
    // Detection: check how much the diff wrote. A VM that ran from pre-start
    // to healthy MUST have dirtied at least 0.1% of memory (~1 MB for a 1 GB VM).
    // If the diff is smaller, retry as Full while the VM is still paused. A sparse diff
    // wrote its allocated blocks; an in-place diff wrote the clone's extents that are no
    // longer shared with the parent, counted only until they reach the minimum. A diff whose
    // size cannot be measured counts as nothing written (`diff_bytes_written`): the dump has
    // consumed the dirty bitmap, so failing here would leave the VM's next diff without the
    // pages dirtied so far, and a Full snapshot holds them all.
    if snapshot_result.is_ok() && has_base {
        use std::os::unix::fs::MetadataExt;
        {
            // 0.1% of VM memory — a VM that started a container must dirty at least this much.
            // Empirically, pre-start → startup diffs are 36-43 MB for a 1 GB VM (3.5-4.1%).
            let min_diff_bytes = memory_bytes / 1024;
            let measured = if let Some(bytes) = copied_ahead.filter(|&it| it >= min_diff_bytes) {
                // Firecracker counted the pages; the extents need not be flushed for it now.
                Ok(bytes)
            } else if diff_in_place {
                std::fs::File::open(&temp_memory_path).and_then(|file| {
                    crate::storage::extents::unshared_bytes_up_to(&file, min_diff_bytes)
                })
            } else {
                std::fs::metadata(&temp_memory_path).map(|meta| meta.blocks() * 512)
            };
            let diff_allocated = diff_bytes_written(&snapshot_config.name, measured);

            if diff_allocated < min_diff_bytes {
                error!(
                    snapshot = %snapshot_config.name,
                    diff_allocated_bytes = diff_allocated,
                    min_expected_bytes = min_diff_bytes,
                    memory_mib = snapshot_config.metadata.memory_mib,
                    "diff snapshot too small — KVM dirty page tracking lost guest writes, or the \
                     diff could not be measured. Retrying as Full snapshot (VM still paused)."
                );

                // Move the diff aside and retry as Full; the move must succeed. An in-place
                // diff is memory.bin itself, and a Full snapshot leaves all-zero pages as holes,
                // so a clone left in place would keep the parent's bytes there. A sparse
                // memory.diff left behind would be published beside the Full memory.bin. The
                // diff is renamed, not removed: an in-place diff shares the parent's extents,
                // and removing it drops one reference per extent (52 s for a memory file of
                // 11.8 million extents) while the VM is paused.
                let full_memory_path = temp_snapshot_dir.join("memory.bin");
                let retry = match set_diff_aside(&temp_memory_path, &temp_snapshot_dir) {
                    Err(e) => Err(anyhow::Error::new(e)
                        .context("setting the diff aside before the Full retry")),
                    Ok(aside) => {
                        set_aside_diff = aside;
                        if let Err(e) =
                            create_memory_file_nodatacow(&full_memory_path, &snapshot_config.name)
                        {
                            warn!(snapshot = %snapshot_config.name, error = %e,
                                "the Full retry's memory file is left to Firecracker to create");
                        }
                        snapshot_client
                            .create_snapshot(SnapshotCreate {
                                snapshot_type: Some("Full".to_string()),
                                snapshot_path: temp_vmstate_path.display().to_string(),
                                mem_file_path: Some(full_memory_path.display().to_string()),
                                mem_map_path: None,
                                base_mem_file_path: None,
                                sync_snapshot_files: None,
                            })
                            .await
                    }
                };
                match retry {
                    Ok(()) => {
                        use_diff = false;
                        info!(
                            snapshot = %snapshot_config.name,
                            "Full snapshot retry succeeded"
                        );
                    }
                    Err(e) => {
                        // Defer the error until the shared boundary recovery below
                        // runs (vsock-reset record, disposition-aware resume, gate
                        // reopen, result combination).
                        snapshot_result = Err(e)
                            .context("Full snapshot retry failed after diff tracking failure");
                    }
                }
            }
        }
    }

    // Copy disk while VM is still paused to maintain memory/disk consistency. If we copy
    // after resume, the disk may have post-resume writes that don't match the snapshot's
    // memory state, corrupting the filesystem on restore. Reflink is O(1), so pause time is
    // unaffected.
    boundary.save_ms = boundary.lap(boundary_started);
    let disk_copy_result = if snapshot_result.is_ok() && !reads_own_disks {
        info!(snapshot = %snapshot_config.name, "copying disk (VM paused)");
        reflink_disks_to_snapshot(
            disk_path,
            &snapshot_config,
            &temp_snapshot_dir,
            memory_dir.is_some(),
        )
        .await
        .context("copying disk during snapshot")
    } else {
        Ok(()) // The snapshot failed, or has what it needs of the disks
    };
    // The volumes' inode tables describe the inodes the saved guest holds only while it stays
    // paused: once resumed it closes and forgets files (#1684).
    let capture_started = std::time::Instant::now();
    let extra_files_result = extra_files_while_paused(
        extra_files,
        snapshot_result.is_ok() && disk_copy_result.is_ok(),
    );
    let capture_ms = (capture_started.elapsed().as_secs_f64() * 10000.0).round() / 10.0;

    // The pause/save silently orphans in-flight host↔guest vsock connections
    // (exec sessions block forever with no error on either side). Record it by
    // bumping the persisted vsock epoch BEFORE resuming — see
    // StateManager::bump_vsock_epoch for why this ordering makes the exec-side
    // orphan detection race-free.
    boundary.disk_ms = boundary.lap(boundary_started);
    record_vsock_reset_for_snapshot(&snapshot_config.vm_id, &snapshot_config.name).await;

    // Resume a normal source regardless of snapshot/disk copy result. A prepare source is
    // disposable and intentionally remains paused until verified cleanup reaps it.
    // Memory merge happens after resume since it operates on snapshot files, not live disk.
    // failpoint: hold after the snapshot save (VM still paused) and before resume —
    // makes "client observes a saved-but-still-paused VM" (stalled exec/curl/vsock
    // across an arbitrarily long pause) deterministic.
    failpoint::hit_async("snapshot.post_save_pre_resume").await;
    let hypervisor_resume_result = match source_disposition {
        SnapshotSourceDisposition::Resume => snapshot_client
            .patch_vm_state(ApiVmState {
                state: "Resumed".to_string(),
            })
            .await
            .context("resuming VM after snapshot"),
        // A disposable prepare source must never run again; it stays paused
        // until teardown, so there is nothing to resume.
        SnapshotSourceDisposition::LeavePaused => Ok(()),
    };

    if let Err(e) = &hypervisor_resume_result {
        // Resume failure is critical — VM may be stuck paused.
        error!(snapshot = %snapshot_config.name, error = %e,
            "CRITICAL: failed to resume VM after snapshot — VM may be paused!");
    }

    // Reopen the guest gate after the hypervisor resume attempt on every path
    // that resumes. A LeavePaused source cannot execute the reopen (its vCPUs
    // never run again), and must not: the closed gate inside the artifact IS
    // the socket-generation boundary its restored clones consume.
    let guest_network_resume_result = match source_disposition {
        SnapshotSourceDisposition::Resume => {
            // failpoint: the source runs again, behind its closed gate, and has not been
            // asked to reopen. A test kills the guest's agent here.
            failpoint::hit_async("snapshot.post_resume_pre_reopen").await;
            resume_paused_source(vsock_socket_path, &snapshot_config.vm_id)
                .await
                .context("reopening guest network after Firecracker snapshot")
        }
        SnapshotSourceDisposition::LeavePaused => Ok(()),
    };
    if let Err(e) = &guest_network_resume_result {
        error!(snapshot = %snapshot_config.name, error = %e,
            "CRITICAL: failed to reopen guest network after snapshot!");
    }
    // A create whose guard never started was not guarded, and fails.
    let guard_result = match source_guard.take() {
        Some(guard) => guard.disarm().await,
        None => Ok(()),
    };

    let (operation_result, extra_files_reader) = match extra_files_result {
        Ok(reader) => (snapshot_result.and(disk_copy_result), reader),
        Err(error) => (snapshot_result.and(disk_copy_result).and(Err(error)), None),
    };
    let operation_result = operation_result.and(guard_result);
    if let Err(error) = combine_snapshot_boundary_results(
        operation_result,
        hypervisor_resume_result,
        guest_network_resume_result,
    ) {
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        return Err(error);
    }
    boundary.resume_ms = boundary.lap(boundary_started);
    info!(
        snapshot = %snapshot_config.name,
        prepare_ms = boundary.prepare_ms,
        pause_ms = boundary.pause_ms,
        save_ms = boundary.save_ms,
        disk_ms = boundary.disk_ms,
        resume_ms = boundary.resume_ms,
        capture_ms,
        "snapshot boundary timings"
    );
    match source_disposition {
        SnapshotSourceDisposition::Resume => {
            info!(snapshot = %snapshot_config.name, "VM and guest network resumed, processing snapshot");
        }
        SnapshotSourceDisposition::LeavePaused => {
            info!(snapshot = %snapshot_config.name, "disposable source remains paused, processing snapshot");
        }
    }

    // The VM runs again; read the paths of the inodes the tables captured. Timed apart from
    // the boundary: the guest is no longer paused.
    let tables_started = std::time::Instant::now();
    let extra_files = match read_extra_files(extra_files_reader) {
        Ok(files) => files,
        Err(error) => {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(error);
        }
    };
    info!(
        snapshot = %snapshot_config.name,
        tables_ms = (tables_started.elapsed().as_secs_f64() * 10000.0).round() / 10.0,
        files = extra_files.len(),
        "snapshot extra files read after the resume"
    );

    // NOTE: Do NOT bump restore-epoch here. Snapshot create DOES sever the guest's
    // established vsock connections — Firecracker's `Vsock::prepare_save` queues a
    // VIRTIO_VSOCK_EVENT_TRANSPORT_RESET into the (paused) guest during the save,
    // and the resumed source processes it exactly like a restored clone would
    // (this is what made a transport reset useless as a restore classifier; the
    // guest now re-asks the status listener, which answers from CacheVerdict).
    // But a severed connection is all it is: bumping restore-epoch here would
    // additionally trigger handle_clone_restore() in fc-agent, which kills TCP
    // connections and remounts NFS as if the whole VM had been replaced,
    // crashing the running container. Connection-level recovery (output/egress/
    // FUSE reconnect, exec rebind via the vsock_epoch below) is sufficient and
    // already happens. restore-epoch is bumped only in the restore path
    // (snapshot.rs) where a clone genuinely needs full restore handling.
    //
    // The HOST-side `vsock_epoch` (VmState) bumped above is a different mechanism:
    // it never reaches the guest. It only tells host exec clients that byte streams
    // in flight across the pause were silently lost (the CI-observed orphan mode),
    // so their blocked reads abort instead of hanging.

    if let Some(aside) = set_aside_diff {
        if let Err(e) = tokio::fs::remove_file(&aside).await {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(
                anyhow::Error::new(e).context("removing the diff set aside for the Full retry")
            );
        }
    }

    if copy_ahead {
        let memory = if use_diff {
            temp_memory_path.clone()
        } else {
            temp_snapshot_dir.join("memory.bin")
        };
        if let Err(error) = flush_after_the_pause([memory, temp_vmstate_path.clone()]).await {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(error);
        }
    }

    if use_diff && diff_in_place {
        // The dirty pages are already in memory.bin. Its long zero runs become holes, as a
        // merge makes them, and the file is flushed.
        let memory_path = temp_memory_path.clone();
        let started = std::time::Instant::now();
        let punched =
            tokio::task::spawn_blocking(move || punch_in_place_diff(&memory_path, MERGE_MIN_PUNCH))
                .await
                .context("in-place diff task panicked")
                .and_then(|punched| punched.context("punching the in-place diff's zero runs"));
        let punched = match punched {
            Ok(punched) => punched,
            Err(e) => {
                let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
                return Err(e);
            }
        };
        info!(
            snapshot = %snapshot_config.name,
            written_bytes = punched.written_bytes,
            ranges = punched.ranges,
            read_bytes = punched.read_bytes,
            punches = punched.punches,
            zero_bytes = punched.zero_bytes,
            unpunched_zero_bytes = punched.unpunched_zero_bytes,
            punch_ms = started.elapsed().as_millis() as u64,
            "diff written in place, building atomic update"
        );
    } else if use_diff {
        // Diff snapshot: copy base to temp, merge diff onto it, then atomic rename
        // At this point:
        //   - temp_memory_path = memory.diff (Firecracker wrote the sparse diff here)
        //   - base_memory_source = parent or existing snapshot's memory.bin (never in snapshot_dir
        //     without config.json — stale dirs were cleaned up above)
        let base_source = base_memory_source
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("has_base=true but no base_memory_source"))?;
        let diff_file_path = temp_memory_path.clone(); // memory.diff
        let final_memory_path = temp_snapshot_dir.join("memory.bin");

        info!(
            snapshot = %snapshot_config.name,
            base = %base_source.display(),
            diff = %diff_file_path.display(),
            "merging diff snapshot onto base copy"
        );

        // Copy base memory to temp dir as memory.bin (will merge diff into this copy). The copy
        // takes the base's nodatacow flag, so it can share the base's extents instead of
        // writing a second full image the space check above did not reserve.
        if let Err(e) = create_merge_target(base_source, &final_memory_path) {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(e);
        }
        if let Err(e) = tokio::fs::copy(base_source, &final_memory_path).await {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(e).context("copying base memory to temp for merge");
        }
        inheritance = crate::storage::inherit::inherit_page_cache(
            &snapshot_config.name,
            base_source,
            &final_memory_path,
        );

        // Run merge in blocking task since it's CPU/IO bound
        // Merge from memory.diff onto memory.bin
        let merge_target = final_memory_path.clone();
        let merge_source = diff_file_path.clone();
        let merge_started = std::time::Instant::now();
        let merged =
            tokio::task::spawn_blocking(move || merge_diff_snapshot(&merge_target, &merge_source))
                .await
                .context("diff merge task panicked")
                .and_then(|merged| merged.context("merging diff snapshot"));
        // The diff is merged and nothing reads it again. Left here it would be published with the snapshot.
        let merged = match merged {
            Ok(merged) => tokio::fs::remove_file(&diff_file_path)
                .await
                .context("removing the merged diff")
                .map(|()| merged),
            Err(e) => Err(e),
        };
        let merged = match merged {
            Ok(merged) => merged,
            Err(e) => {
                // The unfinished directory holds a copy of the memory file. Nothing reads it again.
                let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
                return Err(e);
            }
        };

        info!(
            snapshot = %snapshot_config.name,
            bytes_merged = merged.diff_bytes,
            runs = merged.runs,
            writes = merged.writes,
            punches = merged.punches,
            zero_bytes = merged.zero_bytes,
            unpunched_zero_bytes = merged.unpunched_zero_bytes,
            workers = merged.workers,
            merge_ms = merge_started.elapsed().as_millis() as u64,
            "diff merge complete, building atomic update"
        );
    }

    // Record parent snapshot for the diff chain.
    // Full snapshots: parent = None (self-contained).
    // Diff snapshots: parent = name of snapshot whose memory.bin the diff was written over.
    snapshot_config.parent_snapshot = if use_diff { diff_parent_name } else { None };
    let is_overlay = overlay_written.is_some();
    if let Some(written) = overlay_written {
        let finished = written.finish(
            &temp_snapshot_dir,
            &mut snapshot_config,
            &extra_files,
            flushes,
        );
        if let Err(error) = finished.await {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(error);
        }
    }

    // The reads stop here: publication can remove the parent's generation.
    if let Some(inheritance) = inheritance.take() {
        inheritance.finish().await;
    }
    let staged = std::time::Instant::now();
    stage_snapshot_files(
        &temp_snapshot_dir,
        &snapshot_config,
        extra_files,
        memory_dir.is_some(),
        // An in-place save writes the VM's pages below.
        in_place.is_none(),
    )
    .await?;
    let config_ms = staged.elapsed().as_secs_f64() * 1000.0;
    // The VM's end begins here: after this a signal is ignored until the snapshot is published.
    if let Some(Err(error)) = interrupt.map(|interrupt| interrupt.too_late()) {
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        return Err(error);
    }
    // Last, because from its first page on the parent is lost: a failure of anything above
    // leaves the parent whole, and the VM can be made from it again. The VM is still paused, as
    // only a create that stops it saves over the parent.
    let write_started = std::time::Instant::now();
    if let (Some(save), Some(dir)) = (in_place.take(), memory_dir) {
        let link = temp_memory_path.clone();
        let name = &snapshot_config.name;
        let written = async {
            let vm = interrupt.context(ONLY_WITH_STOP)?.end();
            write_in_place(save, memory_map_path, dir, link, name, vm).await
        };
        match written.await {
            Ok(owned) => memory_file_owner = Some(owned),
            Err(error) => {
                let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
                return Err(error);
            }
        }
    }
    let memory_ms = write_started.elapsed().as_secs_f64() * 1000.0;
    let publish_started = std::time::Instant::now();
    publish_snapshot_dir(
        &temp_snapshot_dir,
        snapshot_dir,
        memory_file_owner
            .as_ref()
            .map(|(owner, target)| (owner, target.as_path())),
        departure,
    )
    .await?;
    let publish_ms = config_ms + publish_started.elapsed().as_secs_f64() * 1000.0;
    // The published snapshot owns its memory file now. A record that cannot be discarded is
    // harmless: its undo spares the file the published link names.
    if let Some((owner, _)) = memory_file_owner.take() {
        if let Err(e) = owner.discard() {
            warn!(snapshot = %snapshot_config.name, error = %format!("{e:#}"),
                "the memory file's reclaim record was not discarded; reclaim will keep the file");
        }
    }

    // stage_ms: the new generation's directory and its memory file, before the pause;
    // memory_ms: the VM's own pages, written over the parent's memory file;
    // publish_ms: the atomic replace, the old generation's removal included
    let tenth = |ms: f64| (ms * 10.0).round() / 10.0;
    let actual_type = match (is_overlay, use_diff) {
        (true, _) => "Overlay",
        (false, true) => "Diff",
        (false, false) => "Full",
    };
    info!(
        snapshot = %snapshot_config.name,
        snapshot_type = actual_type,
        disk = %snapshot_config.disk_path.display(),
        stage_ms = tenth(stage_ms),
        memory_ms = tenth(memory_ms),
        publish_ms = tenth(publish_ms),
        "snapshot created successfully"
    );

    // Measured by the caller, after this function gives back the snapshot permit and
    // the caller gives back its locks.
    Ok((!is_overlay).then(|| {
        PublishedMemoryFile::open(&snapshot_config.name, &snapshot_dir.join("memory.bin"))
    }))
}

/// Subdirectory inside a snapshot directory holding Cloud Hypervisor's own snapshot files
/// (its `config.json`, `state.json`, and memory ranges). Kept under a subdir so CH's
/// `config.json` does not collide with fcvm's top-level `config.json` (the `SnapshotConfig`
/// metadata). The CH restore path passes `file://{snapshot_dir}/{CH_SNAPSHOT_SUBDIR}` as the
/// `--restore source_url`.
pub const CH_SNAPSHOT_SUBDIR: &str = "ch";

/// What a Cloud Hypervisor snapshot asks of the guest around its pause.
///
/// A Linux guest's fc-agent closes the guest network boundary before the pause (dumping
/// the socket cookies a restore retires) and reopens it after the resume, and the pause
/// orphans its vsock connections, which the state's vsock epoch records. A raw guest has no
/// fc-agent and no vsock: nothing in it can be told to close anything, so its snapshot is
/// pause, save, resume. Every guest-facing step of [`create_snapshot_ch`] goes through
/// this type.
#[derive(Debug, Clone, Copy)]
pub enum ChSnapshotGuest<'a> {
    /// fc-agent, reached over this vsock socket.
    FcAgent {
        vsock_socket_path: &'a Path,
        source: SourceGuest,
    },
    /// A guest that runs no fc-agent (`fcvm vm run`).
    Raw,
}

impl<'a> ChSnapshotGuest<'a> {
    /// The guest of `vm_state`, a VM in use: fc-agent over `vsock_socket_path` for a Linux
    /// guest, none for a raw one. A Linux guest without a vsock socket is refused.
    pub fn of(
        vm_state: &VmState,
        vsock_socket_path: Option<&'a Path>,
    ) -> Result<ChSnapshotGuest<'a>> {
        if !vm_state.config.guest.runs_fc_agent() {
            return Ok(ChSnapshotGuest::Raw);
        }
        let vsock_socket_path = vsock_socket_path.with_context(|| {
            format!(
                "VM {} runs fc-agent but has no recorded vsock socket",
                vm_state.vm_id
            )
        })?;
        Ok(ChSnapshotGuest::FcAgent {
            vsock_socket_path,
            source: SourceGuest::InUse,
        })
    }

    /// Refuse a source that an earlier create left gated and that still cannot be
    /// opened. Before, and outside, every step whose failure reopens the source.
    async fn refuse_if_left_gated(&self, vm_id: &str) -> Result<()> {
        match self {
            ChSnapshotGuest::FcAgent {
                vsock_socket_path, ..
            } => refuse_a_source_left_gated(vsock_socket_path, vm_id).await,
            ChSnapshotGuest::Raw => Ok(()),
        }
    }

    /// Close the guest network boundary before the pause.
    async fn prepare(&self, vm_id: &str) -> Result<()> {
        match self {
            ChSnapshotGuest::FcAgent {
                vsock_socket_path,
                source,
            } => {
                run_snapshot_network_command(
                    vsock_socket_path,
                    vm_id,
                    "--prepare-snapshot-network",
                    *source,
                )
                .await
            }
            ChSnapshotGuest::Raw => Ok(()),
        }
    }

    /// Reopen the boundary after a failed `prepare`, whose failure does not prove it did
    /// not run. Guest-side flock serialization makes the unconditional reopen exact.
    async fn reopen_after_failed_prepare(
        &self,
        vm_id: &str,
        prepare_error: &anyhow::Error,
    ) -> Result<()> {
        match self {
            ChSnapshotGuest::FcAgent {
                vsock_socket_path, ..
            } => reopen_source_after_failed_prepare(vsock_socket_path, vm_id, prepare_error).await,
            ChSnapshotGuest::Raw => Ok(()),
        }
    }

    /// Reopen the boundary after a prepare that succeeded and a guard that was lost before
    /// the pause: no pause preceded it, so the guest's clock is left alone.
    async fn reopen_after_lost_guard(&self, vm_id: &str) -> Result<()> {
        match self {
            ChSnapshotGuest::FcAgent {
                vsock_socket_path, ..
            } => reopen_source_network(vsock_socket_path, vm_id, false)
                .await
                .map(|_agent_restarted| ()),
            ChSnapshotGuest::Raw => Ok(()),
        }
    }

    /// The exec vsock socket of a guest that runs fc-agent.
    fn vsock_socket(&self) -> Option<&'a Path> {
        match self {
            ChSnapshotGuest::FcAgent {
                vsock_socket_path, ..
            } => Some(vsock_socket_path),
            ChSnapshotGuest::Raw => None,
        }
    }

    /// Record the vsock reset the pause caused, before the VM resumes.
    async fn record_pause(&self, vm_id: &str, snapshot_name: &str) {
        match self {
            ChSnapshotGuest::FcAgent { .. } => {
                record_vsock_reset_for_snapshot(vm_id, snapshot_name).await
            }
            ChSnapshotGuest::Raw => {}
        }
    }

    /// Reopen the guest network after the resume, and set the guest's clock.
    async fn resume(&self, vm_id: &str) -> Result<()> {
        match self {
            ChSnapshotGuest::FcAgent {
                vsock_socket_path, ..
            } => resume_paused_source(vsock_socket_path, vm_id).await,
            ChSnapshotGuest::Raw => Ok(()),
        }
    }
}

/// Cloud Hypervisor snapshot create. Full snapshots only — CH has no diff/dirty-page
/// tracking in fcvm yet (#632 P2). Mirrors [`create_snapshot_core`]'s scaffolding (temp
/// dir, paused-disk reflink for memory/disk consistency, atomic rename) but drives CH's
/// `vm.pause` → `vm.snapshot` → `vm.resume` instead of Firecracker's snapshot API.
///
/// After the save the VM is resumed whether it succeeded or not, mirroring the Firecracker
/// path, unless `source_disposition` is [`SnapshotSourceDisposition::LeavePaused`]
/// (`snapshot create --stop`), whose source stays paused until its fcvm is stopped.
#[allow(clippy::too_many_arguments)]
pub async fn create_snapshot_ch(
    client: &crate::hypervisor::cloud_hypervisor::api::ChClient,
    mut snapshot_config: crate::storage::snapshot::SnapshotConfig,
    disk_path: &Path,
    guest: ChSnapshotGuest<'_>,
    extra_files: SnapshotExtraFiles<'_>,
    source_disposition: SnapshotSourceDisposition,
    vm_lock: &std::fs::File,
    interrupt: Option<&super::interrupt::Interrupt>,
) -> Result<()> {
    // First, as in `create_snapshot_core`: a source an earlier create left gated.
    guest.refuse_if_left_gated(&snapshot_config.vm_id).await?;
    let image_disk = snapshot_config.metadata.image_disk_path.as_deref();
    ensure_the_vms_disks_are_whole(disk_path, image_disk)?;

    // CH snapshots are always self-contained (no diff base / parent chain).
    snapshot_config.parent_snapshot = None;

    // Acquire the same concurrency permit the Firecracker path uses, to bound simultaneous
    // memory dumps (dirty_ratio throttling) across backends.
    let _permit = snapshot_semaphore()
        .acquire()
        .await
        .map_err(|e| anyhow::anyhow!("snapshot semaphore closed: {}", e))?;

    // Dumping all of guest RAM can take well over the default 30s API timeout for large
    // `--mem` VMs or slow disks, so scale it like the Firecracker path: max(300s, mem_gib*10).
    let mem_gib = snapshot_config.metadata.memory_mib / 1024;
    let snapshot_timeout =
        std::time::Duration::from_secs(std::cmp::max(300, (mem_gib as u64) * 10));

    // As on Firecracker: a source that keeps running is guarded before anything changes it
    // (#1936, `snapshot_guard`).
    let mut source_guard = match source_disposition {
        SnapshotSourceDisposition::Resume => Some(super::snapshot_guard::SourceGuard::spawn(
            &super::snapshot_guard::GuardTarget {
                hypervisor: crate::cli::Hypervisor::CloudHypervisor,
                api_socket: client.socket_path(),
                vsock_socket: guest.vsock_socket(),
                vm_id: &snapshot_config.vm_id,
                snapshot: &snapshot_config.name,
                resume_timeout: snapshot_timeout,
                create_token: None,
            },
            vm_lock,
        )?),
        SnapshotSourceDisposition::LeavePaused => None,
    };

    // Owned so no borrow of `snapshot_config` is held across the later config write.
    let snapshot_dir = snapshot_config
        .memory_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid memory_path in snapshot config"))?
        .to_path_buf();
    let snapshot_dir = snapshot_dir.as_path();
    let temp_snapshot_dir = snapshot_sibling(snapshot_dir, "creating");
    let _create_in_flight = mark_create_in_flight(snapshot_dir);

    // Clean up a stale (incomplete) snapshot dir — one with no config.json.
    if snapshot_dir.exists() && has_no_config(snapshot_dir) {
        info!(snapshot = %snapshot_config.name, "cleaning up stale snapshot directory");
        let _ = crate::storage::disk::remove_snapshot_dir(snapshot_dir).await;
    }

    // Disk-space guard: a full memory dump needs ~memory_mib. Failing ENOSPC mid-dump
    // would leave the VM in a bad state.
    {
        let required_bytes = (snapshot_config.metadata.memory_mib as u64) * 1024 * 1024;
        let statvfs_path = if snapshot_dir.exists() {
            snapshot_dir
        } else {
            snapshot_dir.parent().unwrap_or(snapshot_dir)
        };
        if let Some(available_bytes) = available_after_deletes(statvfs_path, required_bytes).await {
            if available_bytes < required_bytes {
                anyhow::bail!(
                    "Not enough disk space for Cloud Hypervisor snapshot: need {} MiB, \
                     have {} MiB free on {}.",
                    required_bytes / (1024 * 1024),
                    available_bytes / (1024 * 1024),
                    snapshot_dir.display()
                );
            }
        }
    }

    // Fresh temp dir + the CH sub-dir CH dumps its files into.
    let _staging = record_snapshot_staging(snapshot_dir)?;
    crate::storage::disk::clear_staging(&temp_snapshot_dir).await?;
    crate::storage::disk::create_dir_or_subvolume(&temp_snapshot_dir)
        .await
        .context("creating temp CH snapshot directory")?;
    let ch_dir = temp_snapshot_dir.join(CH_SNAPSHOT_SUBDIR);
    crate::paths::ensure_dir_async(&ch_dir)
        .await
        .context("creating temp CH snapshot directory")?;

    if let Some(Err(error)) = interrupt.map(|interrupt| interrupt.listen()) {
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        return Err(error);
    }
    // As on Firecracker, no fallible or blocking work may separate successful
    // guest preparation from the pause that captures its manifest.
    if let Some(guard) = source_guard.as_mut() {
        if let Err(error) = guard.arm().await {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(error);
        }
    }
    info!(snapshot = %snapshot_config.name, "preparing guest network and pausing Cloud Hypervisor VM for snapshot");
    if let Err(error) = guest.prepare(&snapshot_config.vm_id).await {
        // A failed exec response does not prove that preparation did not run.
        // The guest's flock and this create's token make an unconditional
        // resume the exact recovery operation: it waits for a prepare that
        // holds the lock, and a prepare that comes after it refuses.
        let operation_error =
            error.context("preparing guest network boundary for Cloud Hypervisor snapshot");
        let guest_network_resume_result = guest
            .reopen_after_failed_prepare(&snapshot_config.vm_id, &operation_error)
            .await
            .context("reopening guest network after Cloud Hypervisor preparation failure");
        if let Some(guard) = source_guard.take() {
            let _ = guard.disarm().await;
        }
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        return combine_snapshot_boundary_results(
            Err(operation_error),
            Ok(()),
            guest_network_resume_result,
        );
    }
    // As on Firecracker: a guard that cannot be told about the pause fails the create first.
    if let Some(guard) = source_guard.as_mut() {
        if let Err(error) = guard.mark(super::snapshot_guard::PAUSE).await {
            drop(source_guard.take());
            let guest_network_resume_result = guest
                .reopen_after_lost_guard(&snapshot_config.vm_id)
                .await
                .context("reopening guest network after the snapshot source guard was lost");
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return combine_snapshot_boundary_results(
                Err(error.context("the snapshot source guard is gone; not pausing the VM")),
                Ok(()),
                guest_network_resume_result,
            );
        }
    }
    let pause_result = client
        .pause_vm()
        .await
        .context("pausing Cloud Hypervisor VM for snapshot");

    // A failed pause response can still mean CH reached Paused. Always attempt
    // resume after invoking pause, then reopen the guest network gate.
    if let Err(pause_error) = pause_result {
        guest
            .record_pause(&snapshot_config.vm_id, &snapshot_config.name)
            .await;
        let hypervisor_resume_result = client
            .resume_vm()
            .await
            .context("resuming Cloud Hypervisor VM after pause failure");
        if let Err(error) = &hypervisor_resume_result {
            error!(snapshot = %snapshot_config.name, error = %error,
                "CRITICAL: failed to resume Cloud Hypervisor VM after pause error — VM may be paused!");
        }
        let guest_network_resume_result = guest
            .resume(&snapshot_config.vm_id)
            .await
            .context("reopening guest network after Cloud Hypervisor pause failure");
        if let Some(guard) = source_guard.take() {
            let _ = guard.disarm().await;
        }
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        return combine_snapshot_boundary_results(
            Err(pause_error),
            hypervisor_resume_result,
            guest_network_resume_result,
        );
    }

    // VM is paused — we MUST resume it before returning, regardless of outcome.
    let dest_url = format!("file://{}", ch_dir.display());
    let snapshot_result = client
        .with_timeout(snapshot_timeout)
        .snapshot_vm(&dest_url)
        .await
        .context("creating Cloud Hypervisor snapshot");

    // Reflink the disk(s) WHILE PAUSED so the disk image matches the captured memory
    // (a post-resume write would desync memory/disk and corrupt the clone's filesystem).
    let disk_copy_result = if snapshot_result.is_ok() {
        info!(snapshot = %snapshot_config.name, "copying disk (CH VM paused)");
        reflink_disks_to_snapshot(disk_path, &snapshot_config, &temp_snapshot_dir, false)
            .await
            .context("copying disk during Cloud Hypervisor snapshot")
    } else {
        Ok(())
    };
    // As on the Firecracker path: read the inode tables before the guest runs again (#1684).
    let extra_files_result = extra_files_while_paused(
        extra_files,
        snapshot_result.is_ok() && disk_copy_result.is_ok(),
    );

    // Same as the Firecracker path: record the vsock reset caused by the
    // pause/save BEFORE resuming, so blocked exec sessions abort loudly.
    guest
        .record_pause(&snapshot_config.vm_id, &snapshot_config.name)
        .await;

    // failpoint: hold after the save (VM still paused) and before the resume, as on Firecracker.
    failpoint::hit_async("snapshot.post_save_pre_resume").await;
    // Resume a normal source even if the snapshot or disk copy failed. A `--stop` source
    // never runs again: its fcvm is stopped next, so it stays paused and its guest gate shut.
    let hypervisor_resume_result = match source_disposition {
        SnapshotSourceDisposition::Resume => client
            .resume_vm()
            .await
            .context("resuming Cloud Hypervisor VM after snapshot"),
        SnapshotSourceDisposition::LeavePaused => Ok(()),
    };
    if let Err(e) = &hypervisor_resume_result {
        error!(snapshot = %snapshot_config.name, error = %e,
            "CRITICAL: failed to resume Cloud Hypervisor VM after snapshot — VM may be paused!");
    }

    let guest_network_resume_result = match source_disposition {
        SnapshotSourceDisposition::Resume => guest
            .resume(&snapshot_config.vm_id)
            .await
            .context("reopening guest network after Cloud Hypervisor snapshot"),
        SnapshotSourceDisposition::LeavePaused => Ok(()),
    };
    if let Err(e) = &guest_network_resume_result {
        error!(snapshot = %snapshot_config.name, error = %e,
            "CRITICAL: failed to reopen guest network after Cloud Hypervisor snapshot!");
    }
    // A create whose guard never started was not guarded, and fails.
    let guard_result = match source_guard.take() {
        Some(guard) => guard.disarm().await,
        None => Ok(()),
    };

    let (operation_result, extra_files_reader) = match extra_files_result {
        Ok(reader) => (snapshot_result.and(disk_copy_result), reader),
        Err(error) => (snapshot_result.and(disk_copy_result).and(Err(error)), None),
    };
    let operation_result = operation_result.and(guard_result);
    if let Err(error) = combine_snapshot_boundary_results(
        operation_result,
        hypervisor_resume_result,
        guest_network_resume_result,
    ) {
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        return Err(error);
    }
    // The VM runs again; read the paths of the inodes the tables captured.
    let extra_files = match read_extra_files(extra_files_reader) {
        Ok(files) => files,
        Err(error) => {
            let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
            return Err(error);
        }
    };

    match source_disposition {
        SnapshotSourceDisposition::Resume => {
            info!(snapshot = %snapshot_config.name, "CH VM and guest network resumed, finalizing snapshot");
        }
        SnapshotSourceDisposition::LeavePaused => {
            info!(snapshot = %snapshot_config.name, "CH source remains paused, finalizing snapshot");
        }
    }

    // The memory is in Cloud Hypervisor's own files.
    stage_snapshot_files(
        &temp_snapshot_dir,
        &snapshot_config,
        extra_files,
        false,
        false,
    )
    .await?;
    if let Some(Err(error)) = interrupt.map(|interrupt| interrupt.too_late()) {
        let _ = crate::storage::disk::remove_snapshot_dir(&temp_snapshot_dir).await;
        return Err(error);
    }
    publish_snapshot_dir(&temp_snapshot_dir, snapshot_dir, None, None).await?;

    info!(
        snapshot = %snapshot_config.name,
        disk = %snapshot_config.disk_path.display(),
        "Cloud Hypervisor snapshot created successfully"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    /// The default kernel profile sets Firecracker arguments, and FCVM_FIRECRACKER_ARGS
    /// still reaches a VM on it.
    #[test]
    fn own_firecracker_arguments_add_to_the_profiles() {
        let joined = super::joined_firecracker_args;
        assert_eq!(
            joined(Some("--enable-pci"), Some("--level Debug --enable-pci")).as_deref(),
            Some("--enable-pci --level Debug")
        );
        assert_eq!(
            joined(Some("--enable-pci"), None).as_deref(),
            Some("--enable-pci")
        );
        assert_eq!(
            joined(None, Some("--no-seccomp")).as_deref(),
            Some("--no-seccomp")
        );
        assert_eq!(joined(None, None), None);
        assert_eq!(
            joined(
                Some("--enable-pci --seccomp-filter /opt/a.bpf"),
                Some("--seccomp-filter /opt/b.bpf --level Debug")
            )
            .as_deref(),
            Some("--enable-pci --seccomp-filter /opt/a.bpf --level Debug")
        );
    }

    /// The namespace holder is not in fcvm's process group. In it, the Ctrl+C that fcvm
    /// handles also killed the holder, and the run loop could report that death and exit 1
    /// instead of shutting down cleanly (`test_ctrlc_via_terminal`).
    #[tokio::test(flavor = "current_thread")]
    async fn a_terminal_interrupt_does_not_reach_the_namespace_holder() {
        let interrupt = crate::utils::TerminalInterrupt::arm();
        let (mut holder, holder_pid) = super::spawn_namespace_holder()
            .await
            .expect("spawning the namespace holder");
        interrupt
            .assert_misses(&mut holder, "the namespace holder")
            .await;
        crate::companion::forget(holder_pid);
        crate::network::netns_agent::forget(holder_pid);
    }

    /// A confined start whose Firecracker binary cannot be found is refused at the
    /// preflight, where nothing has been created yet. It used to pass there and fail at the
    /// launch, after namespaces and disks existed.
    #[test]
    fn the_confined_preflight_refuses_a_binary_it_cannot_find() {
        let confined = crate::confine::Decision::for_test(Some(crate::confine::Confinement {
            landlock_abi: crate::confine::LANDLOCK_ABI_FLOOR,
            layers: vec![
                crate::confine::Layer::Process,
                crate::confine::Layer::Seccomp,
            ],
            core_limit: 1,
            seccomp: Some(crate::confine::SeccompMode::Enforce),
        }));
        let absent = super::RuntimeConfig {
            firecracker_bin: Some("/nonexistent/firecracker".into()),
            ..super::RuntimeConfig::default()
        };
        let refused = super::require_confined_filter(&confined, &absent)
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("nothing was started")
                && refused.contains("/nonexistent/firecracker does not exist"),
            "{refused}"
        );
        // An unconfined start needs no filter and is not asked for the binary here.
        super::require_confined_filter(&crate::confine::Decision::for_test(None), &absent).unwrap();
    }

    /// `SO_NETNS_COOKIE` of a socket: the identity of the network namespace it was made in.
    fn netns_cookie(socket: &impl std::os::fd::AsRawFd) -> u64 {
        let mut cookie = 0u64;
        let mut len = std::mem::size_of::<u64>() as libc::socklen_t;
        // SAFETY: `cookie` is 8 bytes, which is what SO_NETNS_COOKIE writes.
        let rc = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NETNS_COOKIE,
                (&mut cookie as *mut u64).cast(),
                &mut len,
            )
        };
        assert_eq!(
            rc,
            0,
            "SO_NETNS_COOKIE: {}",
            std::io::Error::last_os_error()
        );
        cookie
    }

    /// Kill and reap a holder a test started.
    async fn stop_holder(mut holder: tokio::process::Child, holder_pid: u32) {
        let _ = holder.start_kill();
        let _ = holder.wait().await;
        crate::companion::forget(holder_pid);
        crate::network::netns_agent::forget(holder_pid);
    }

    /// The holder is the agent, named as such, in namespaces of its own with the id maps
    /// written, and the sockets it hands out belong to its network namespace, not this
    /// process's.
    #[tokio::test(flavor = "current_thread")]
    async fn the_namespace_holder_hands_out_sockets_made_in_its_namespace() {
        let (holder, holder_pid) = super::spawn_namespace_holder()
            .await
            .expect("spawning the namespace holder");
        let comm = std::fs::read_to_string(format!("/proc/{holder_pid}/comm")).unwrap();
        assert_eq!(
            comm.trim(),
            crate::network::netns_agent::COMM.to_str().unwrap()
        );
        for ns in ["user", "net"] {
            assert_ne!(
                std::fs::read_link(format!("/proc/{holder_pid}/ns/{ns}")).unwrap(),
                std::fs::read_link(format!("/proc/self/ns/{ns}")).unwrap(),
                "the holder shares this process's {ns} namespace"
            );
        }
        let uid_map = std::fs::read_to_string(format!("/proc/{holder_pid}/uid_map")).unwrap();
        assert!(
            uid_map.split_whitespace().next() == Some("0") && !uid_map.contains("4294967295"),
            "uid_map: {uid_map}"
        );

        let agent = crate::network::netns_agent::client(holder_pid)
            .expect("the holder's channel is registered under its pid");
        let here = tokio::net::TcpSocket::new_v4().unwrap();
        for address in ["10.0.2.100", "fd00::100"] {
            let socket = agent.tcp_socket(&address.parse().unwrap()).await.unwrap();
            assert_ne!(
                netns_cookie(&socket),
                netns_cookie(&here),
                "a {address} socket from the holder is in this process's network namespace"
            );
        }
        let first = agent
            .tcp_socket(&"10.0.2.100".parse().unwrap())
            .await
            .unwrap();
        let second = agent
            .tcp_socket(&"10.0.2.100".parse().unwrap())
            .await
            .unwrap();
        assert_eq!(netns_cookie(&first), netns_cookie(&second));
        stop_holder(holder, holder_pid).await;
    }

    /// `argv` in the holder's namespaces; its failure fails the test.
    fn in_namespace(holder_pid: u32, argv: &[&str]) {
        let output = std::process::Command::new("nsenter")
            .args(["--preserve-credentials", "-U", "-n", "-t"])
            .arg(holder_pid.to_string())
            .arg("--")
            .args(argv)
            .output()
            .expect("running a command in the holder's namespaces");
        assert!(
            output.status.success(),
            "{argv:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A lessee's channel gets sockets made in the namespace and nothing else: it cannot
    /// build, reset or fingerprint a namespace it does not own. The reset ends it, and the
    /// owner is served before and after.
    #[tokio::test(flavor = "current_thread")]
    async fn an_adopted_channel_gets_sockets_and_nothing_else() {
        use crate::network::netns_agent;
        let (holder, holder_pid) = super::spawn_namespace_holder()
            .await
            .expect("spawning the namespace holder");
        let owner = netns_agent::client(holder_pid).unwrap();
        let (holder_end, lessee_end) = netns_agent::channel().unwrap();
        owner.adopt(&holder_end).await.expect("adopting a channel");
        drop(holder_end);
        let lessee = netns_agent::Client::new(lessee_end).unwrap();
        let guest: std::net::IpAddr = "10.0.2.100".parse().unwrap();

        let theirs = lessee.tcp_socket(&guest).await.expect("a lessee's socket");
        let ours = owner.tcp_socket(&guest).await.expect("the owner's socket");
        assert_eq!(netns_cookie(&theirs), netns_cookie(&ours));

        let network = crate::network::PastaNetwork::isolated("vm-lessee".into(), "tap-fc".into());
        let refused = lessee.build(&network.shape()).await.unwrap_err();
        assert!(
            format!("{refused:#}").contains("unknown request"),
            "{refused:#}"
        );
        assert!(lessee.reset().await.is_err());
        assert!(lessee.fingerprint("tap-fc").await.is_err());
        let links = ip_json(holder_pid, &["link", "show"]);
        assert_eq!(
            links.as_array().unwrap().len(),
            1,
            "a lessee built links: {links}"
        );

        owner.reset().await.expect("resetting the namespace");
        // The holder closed the lessee's channel before it answered the reset.
        let ended = lessee.tcp_socket(&guest).await.unwrap_err();
        assert!(format!("{ended:#}").contains("Broken pipe"), "{ended:#}");
        owner
            .tcp_socket(&guest)
            .await
            .expect("the owner after a reset");
        stop_holder(holder, holder_pid).await;
    }

    /// What a VM's use leaves in a namespace shows in its fingerprint, and the reset takes
    /// it out: a neighbour entry, an address the bridge learned on the VMM's port, a TCP
    /// connection towards the guest. A route through loopback is something no VM can add
    /// and no reset removes (the reset renews the bridge's address, and with it every route
    /// through the bridge): the namespace then reads differently for good, which is what
    /// gets a pooled namespace destroyed.
    #[tokio::test(flavor = "current_thread")]
    async fn a_reset_namespace_reads_as_it_was_built() {
        use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
        let (holder, holder_pid) = super::spawn_namespace_holder()
            .await
            .expect("spawning the namespace holder");
        let network = crate::network::PastaNetwork::isolated("vm-reset".into(), "tap-fc".into());
        network
            .build_namespace(holder_pid)
            .await
            .expect("building the namespace");
        let agent = crate::network::netns_agent::client(holder_pid).unwrap();
        let built = agent
            .fingerprint("tap-fc")
            .await
            .expect("the first fingerprint");
        assert!(built.contains("link tap-fc "), "{built}");
        assert!(built.contains("sockets sockstat: TCP=0 "), "{built}");
        assert!(!built.contains("cached route"), "{built}");

        let mac = "02:00:00:00:00:99";
        in_namespace(
            holder_pid,
            &[
                "ip",
                "neigh",
                "replace",
                "10.0.2.100",
                "lladdr",
                mac,
                "dev",
                "br0",
                "nud",
                "reachable",
            ],
        );
        // An IPv6 neighbour too. The renewal of the bridge's IPv4 address takes the IPv4
        // entries of the bridge with it; nothing but the reset's own pass over the
        // neighbours removes this one.
        in_namespace(
            holder_pid,
            &[
                "ip",
                "-6",
                "neigh",
                "replace",
                "fd00::99",
                "lladdr",
                mac,
                "dev",
                "br0",
                "nud",
                "reachable",
            ],
        );
        in_namespace(
            holder_pid,
            &[
                "bridge", "fdb", "add", mac, "dev", "tap-fc", "master", "dynamic",
            ],
        );
        // A connection towards the guest that nothing answers: the socket stays, sending SYNs.
        let socket = agent
            .tcp_socket(&"10.0.2.100".parse().unwrap())
            .await
            .expect("a socket in the namespace");
        // SAFETY: the descriptor is a TCP socket this test owns alone.
        let socket = unsafe { std::net::TcpStream::from_raw_fd(socket.into_raw_fd()) };
        let guest: std::net::SocketAddrV4 = "10.0.2.100:80".parse().unwrap();
        let address = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: guest.port().to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from(*guest.ip()).to_be(),
            },
            sin_zero: [0; 8],
        };
        // SAFETY: `address` is a sockaddr_in that outlives the call.
        let rc = unsafe {
            libc::connect(
                socket.as_raw_fd(),
                (&address as *const libc::sockaddr_in).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        assert_eq!(
            (rc, std::io::Error::last_os_error().raw_os_error()),
            (-1, Some(libc::EINPROGRESS))
        );

        let used = agent
            .fingerprint("tap-fc")
            .await
            .expect("the used fingerprint");
        assert!(
            used.contains(&format!("neigh br0 10.0.2.100 {mac}")),
            "{used}"
        );
        assert!(
            used.contains(&format!("neigh br0 fd00::99 {mac}")),
            "{used}"
        );
        assert!(
            used.contains(&format!("fdb tap-fc {mac} learned")),
            "{used}"
        );
        assert!(used.contains("sockets sockstat: TCP=1 "), "{used}");

        agent.reset().await.expect("resetting the namespace");
        let after = agent
            .fingerprint("tap-fc")
            .await
            .expect("the reset fingerprint");
        assert_eq!(after, built);
        drop(socket);

        in_namespace(
            holder_pid,
            &["ip", "route", "add", "192.0.2.0/24", "dev", "lo"],
        );
        agent.reset().await.expect("resetting again");
        let foreign = agent
            .fingerprint("tap-fc")
            .await
            .expect("the last fingerprint");
        assert_ne!(foreign, built);
        assert!(foreign.contains("192.0.2.0/24"), "{foreign}");
        stop_holder(holder, holder_pid).await;
    }

    /// Each kind of state the fingerprint reads shows in it when something adds to it, and
    /// reads as built again when that is taken back: an address, an extra queueing
    /// discipline, a link's forwarding switch, a policy rule, an nftables table.
    #[tokio::test(flavor = "current_thread")]
    async fn a_change_in_the_namespace_shows_in_its_fingerprint() {
        let (holder, holder_pid) = super::spawn_namespace_holder()
            .await
            .expect("spawning the namespace holder");
        let network = crate::network::PastaNetwork::isolated("vm-marks".into(), "tap-fc".into());
        network
            .build_namespace(holder_pid)
            .await
            .expect("building the namespace");
        let agent = crate::network::netns_agent::client(holder_pid).unwrap();
        let built = agent.fingerprint("tap-fc").await.expect("a fingerprint");
        const FLIP_FORWARDING: &str =
            "f=/proc/sys/net/ipv4/conf/br0/forwarding; echo $((1 - $(cat $f))) > $f";
        let changes: [(&str, &[&str], &[&str]); 5] = [
            (
                "an address",
                &["ip", "addr", "add", "192.0.2.7/32", "dev", "lo"],
                &["ip", "addr", "del", "192.0.2.7/32", "dev", "lo"],
            ),
            (
                "a queueing discipline",
                &["tc", "qdisc", "add", "dev", "br0", "clsact"],
                &["tc", "qdisc", "del", "dev", "br0", "clsact"],
            ),
            // Flipped, then flipped back: a new namespace takes the host's value.
            (
                "a forwarding switch",
                &["sh", "-c", FLIP_FORWARDING],
                &["sh", "-c", FLIP_FORWARDING],
            ),
            (
                "a policy rule",
                &["ip", "rule", "add", "from", "192.0.2.0/24", "table", "main"],
                &["ip", "rule", "del", "from", "192.0.2.0/24", "table", "main"],
            ),
            (
                "an nftables table",
                &["iptables-nft", "-N", "FCVM-FINGERPRINT-TEST"],
                &["iptables-nft", "-X", "FCVM-FINGERPRINT-TEST"],
            ),
        ];
        for (what, add, remove) in changes {
            in_namespace(holder_pid, add);
            let changed = agent.fingerprint("tap-fc").await.expect("a fingerprint");
            assert_ne!(changed, built, "{what} does not show in the fingerprint");
            in_namespace(holder_pid, remove);
            if what == "an nftables table" {
                // Removing the chain leaves the table iptables made for it.
                continue;
            }
            let back = agent.fingerprint("tap-fc").await.expect("a fingerprint");
            assert_eq!(back, built, "{what} left a trace after it was removed");
        }
        stop_holder(holder, holder_pid).await;
    }

    /// `ip -j ARGS` in the holder's namespaces, parsed. `ip` is the second instrument here:
    /// the links are made over netlink by the holder and read back by iproute2.
    fn ip_json(holder_pid: u32, args: &[&str]) -> serde_json::Value {
        let output = std::process::Command::new("nsenter")
            .args(["--preserve-credentials", "-U", "-n", "-t"])
            .arg(holder_pid.to_string())
            .args(["--", "ip", "-j", "-d"])
            .args(args)
            .output()
            .expect("running ip in the holder's namespaces");
        assert!(
            output.status.success(),
            "ip {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("ip -j prints JSON")
    }

    fn link<'a>(links: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
        links
            .as_array()
            .unwrap()
            .iter()
            .find(|link| link["ifname"] == name)
            .unwrap_or_else(|| panic!("no link {name} in {links}"))
    }

    fn is_up(link: &serde_json::Value) -> bool {
        link["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|flag| flag == "UP")
    }

    /// The holder builds what a rootless VM's namespace needs in one request: the VMM's TAP
    /// and pasta's, both persistent and on `br0`, every link up at the guest's MTU, the
    /// bridge under the pinned MAC with 10.0.2.1/24, loopback up, and no automatic IPv6
    /// link-local address on any of the three.
    #[tokio::test(flavor = "current_thread")]
    async fn the_holder_builds_the_links_a_rootless_vm_needs() {
        let (holder, holder_pid) = super::spawn_namespace_holder()
            .await
            .expect("spawning the namespace holder");
        let network =
            crate::network::PastaNetwork::new("vm-build".to_string(), "tap-fc".to_string(), vec![]);
        network
            .build_namespace(holder_pid)
            .await
            .expect("building the namespace");

        let links = ip_json(holder_pid, &["link", "show"]);
        let mtu = crate::network::pasta::GUEST_MTU;
        for tap in ["tap-fc", "pasta0"] {
            let tap_link = link(&links, tap);
            assert_eq!(tap_link["master"], "br0", "{tap_link}");
            assert_eq!(tap_link["mtu"], mtu, "{tap_link}");
            assert!(is_up(tap_link), "{tap_link}");
            assert_eq!(tap_link["linkinfo"]["info_kind"], "tun", "{tap_link}");
            assert_eq!(
                tap_link["linkinfo"]["info_data"]["type"], "tap",
                "{tap_link}"
            );
            assert_eq!(
                tap_link["linkinfo"]["info_data"]["persist"], true,
                "{tap_link}"
            );
            assert_eq!(tap_link["linkinfo"]["info_data"]["pi"], false, "{tap_link}");
            assert_eq!(tap_link["inet6_addr_gen_mode"], "none", "{tap_link}");
        }
        let bridge = link(&links, "br0");
        assert_eq!(bridge["address"], crate::network::pasta::NAMESPACE_MAC);
        assert_eq!(bridge["mtu"], mtu);
        assert!(is_up(bridge), "{bridge}");
        assert_eq!(bridge["linkinfo"]["info_kind"], "bridge");
        assert_eq!(bridge["inet6_addr_gen_mode"], "none", "{bridge}");
        assert!(is_up(link(&links, "lo")));
        assert_eq!(links.as_array().unwrap().len(), 4, "{links}");

        let addresses = ip_json(holder_pid, &["-4", "addr", "show", "dev", "br0"]);
        let info = &addresses[0]["addr_info"];
        assert_eq!(info.as_array().unwrap().len(), 1, "{addresses}");
        assert_eq!(info[0]["local"], "10.0.2.1");
        assert_eq!(info[0]["prefixlen"], 24);
        assert!(info[0].get("broadcast").is_none(), "{addresses}");
        let routes = ip_json(holder_pid, &["-4", "route", "show"]);
        assert_eq!(routes.as_array().unwrap().len(), 1, "{routes}");
        assert_eq!(routes[0]["dst"], "10.0.2.0/24");
        assert_eq!(routes[0]["dev"], "br0");
        let v6 = ip_json(holder_pid, &["-6", "addr", "show"]);
        let v6_devices: Vec<&str> = v6
            .as_array()
            .unwrap()
            .iter()
            .filter(|link| link["addr_info"].as_array().is_some_and(|a| !a.is_empty()))
            .map(|link| link["ifname"].as_str().unwrap())
            .collect();
        assert_eq!(v6_devices, ["lo"], "{v6}");

        // The shape is built once, into an empty namespace. A second build stops at the
        // first thing that exists and is not a TAP, and says which step that was.
        let again = network.build_namespace(holder_pid).await.unwrap_err();
        let said = format!("{again:#}");
        assert!(
            said.contains("creating bridge br0") && said.contains("exists"),
            "{said}"
        );
        stop_holder(holder, holder_pid).await;
    }

    /// An isolated namespace (a raw VM's) gets the VM's TAP on the bridge and nothing that
    /// leads out: no pasta TAP, the default MTU, one route.
    #[tokio::test(flavor = "current_thread")]
    async fn the_holder_builds_an_isolated_namespace_with_no_way_out() {
        let (holder, holder_pid) = super::spawn_namespace_holder()
            .await
            .expect("spawning the namespace holder");
        let network =
            crate::network::PastaNetwork::isolated("vm-raw".to_string(), "tap-fc".to_string());
        network
            .build_namespace(holder_pid)
            .await
            .expect("building the namespace");
        let links = ip_json(holder_pid, &["link", "show"]);
        let names: Vec<&str> = links
            .as_array()
            .unwrap()
            .iter()
            .map(|link| link["ifname"].as_str().unwrap())
            .collect();
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(!names.contains(&"pasta0"), "{names:?}");
        let tap = link(&links, "tap-fc");
        assert_eq!(tap["master"], "br0");
        assert_eq!(tap["mtu"], 1500);
        assert_eq!(
            link(&links, "br0")["address"],
            crate::network::pasta::NAMESPACE_MAC
        );
        let routes = ip_json(holder_pid, &["route", "show"]);
        assert_eq!(routes.as_array().unwrap().len(), 1, "{routes}");
        stop_holder(holder, holder_pid).await;
    }

    /// Dropping this process's end of the channel is the holder's order to exit: nothing
    /// signals it here.
    #[tokio::test(flavor = "current_thread")]
    async fn the_namespace_holder_exits_when_its_channel_closes() {
        let (mut holder, holder_pid) = super::spawn_namespace_holder()
            .await
            .expect("spawning the namespace holder");
        crate::network::netns_agent::forget(holder_pid);
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), holder.wait())
            .await
            .expect("the holder is still running 10 s after its channel closed")
            .unwrap();
        assert!(status.success(), "the holder exited with {status}");
        crate::companion::forget(holder_pid);
    }

    /// The holder's end of the channel is open in the holder alone: this process closed its
    /// copy once the holder had started. So a request to a holder that has died fails at once
    /// instead of waiting on a channel nothing will answer.
    #[tokio::test(flavor = "current_thread")]
    async fn a_dead_namespace_holder_reads_as_a_closed_channel() {
        let (mut holder, holder_pid) = super::spawn_namespace_holder()
            .await
            .expect("spawning the namespace holder");
        let agent = crate::network::netns_agent::client(holder_pid).unwrap();
        holder.start_kill().unwrap();
        holder.wait().await.unwrap();
        let refused = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            agent.tcp_socket(&"10.0.2.100".parse().unwrap()),
        )
        .await
        .expect("a request to a dead holder was still waiting after 10 s");
        assert!(refused.is_err(), "a dead holder handed out a socket");
        crate::companion::forget(holder_pid);
        crate::network::netns_agent::forget(holder_pid);
    }

    /// Every field of a restore document, against the fixture that fc-agent's test reads
    /// (`every_field_of_the_restore_document_is_read`).
    #[test]
    fn the_restore_document_of_this_version_keeps_its_fields() {
        assert_eq!(
            super::RESTORE_DOCUMENT_VERSION,
            1,
            "the fixture is version 1's"
        );
        let identity = super::RestoreIdentity {
            host_ipv6: Some("2001:db8:b::1".parse().unwrap()),
            dns: Some(crate::commands::podman::GuestDns {
                servers: vec!["192.0.2.53".to_string()],
                search: vec!["example.com".to_string()],
            }),
            proxy: super::GuestProxy {
                http_proxy: Some("http://192.0.2.1:3128".to_string()),
                https_proxy: Some("http://192.0.2.1:3129".to_string()),
                no_proxy: Some("localhost".to_string()),
            },
            ipv6_default_route: Some(true),
        };
        let document = super::RestoreDocument {
            epoch: "epoch-1",
            clone_ipv6: Some("2001:db8::2"),
            guest_mtu: Some(65520),
            gateway_through_egress_proxy: Some(true),
            restore_hook: Some("true"),
            gpus: &["0000:01:00.0".to_string()],
            gpus_host_scrubbed: true,
            gpus_reset_confirmed: true,
            transparent_hugepage: "madvise",
            hold_wall_clock: true,
            identity: &identity,
        };
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../fc-agent/fixtures/restore-document.v1.json"
        ))
        .unwrap();
        assert_eq!(document.to_json(), fixture);
    }

    /// The restore document carries the restoring host's identity in the shape
    /// fc-agent's `RestoreIdentity` reads. "host-ipv6" is written even when there is
    /// none, because the guest sets its address to exactly what it reads.
    #[test]
    fn the_restore_document_carries_the_restoring_hosts_identity() {
        let identity = super::RestoreIdentity {
            host_ipv6: Some("2001:db8:b::1".parse().unwrap()),
            dns: Some(crate::commands::podman::GuestDns {
                servers: vec!["10.9.0.2".to_string()],
                search: vec!["restore.example".to_string()],
            }),
            proxy: super::GuestProxy {
                http_proxy: Some("http://10.0.2.2:3128".to_string()),
                https_proxy: Some("http://10.0.2.2:3129".to_string()),
                no_proxy: Some("localhost".to_string()),
            },
            ipv6_default_route: Some(true),
        };
        let mut document = serde_json::json!({ "restore-epoch": "e" });
        identity.write_into(&mut document);
        assert_eq!(
            document,
            serde_json::json!({
                "restore-epoch": "e",
                "host-ipv6": "2001:db8:b::1",
                "dns": { "servers": ["10.9.0.2"], "search": ["restore.example"] },
                "proxy": {
                    "http_proxy": "http://10.0.2.2:3128",
                    "https_proxy": "http://10.0.2.2:3129",
                    "no_proxy": "localhost",
                },
                "ipv6-default-route": true,
                "agent-log": true,
            })
        );

        let mut none = serde_json::json!({ "restore-epoch": "e" });
        super::RestoreIdentity::default().write_into(&mut none);
        assert_eq!(
            none,
            serde_json::json!({
                "restore-epoch": "e",
                "host-ipv6": null,
                "proxy": { "http_proxy": null, "https_proxy": null, "no_proxy": null },
                "agent-log": true,
            })
        );
        // Every restore document says this host takes fc-agent's `agent` stream, under
        // the key fc-agent reads. Without it fc-agent keeps a restore's lines on the
        // serial console, which is what an fcvm older than the stream needs: it would
        // print them as the container's stderr.
        assert!(
            include_str!("../../fc-agent/src/types.rs").contains(&format!(
                "#[serde(rename = \"{}\", default)]\n    pub agent_log: bool,",
                super::RESTORE_AGENT_LOG_KEY
            )),
            "fc-agent no longer reads the restore document's agent-log key"
        );
    }

    /// #2549: a restore gives the guest the restoring namespace's IPv6 mode, not the
    /// one the snapshot's guest booted with. A rootless namespace on a host without
    /// global IPv6 reaches only its gateway (the boot's `|local`), one on a host with
    /// it reaches beyond; a network without guest IPv6 names no mode.
    #[test]
    fn the_restore_document_carries_the_restoring_namespaces_ipv6_mode() {
        let rootless = |local_only| crate::network::NetworkConfig {
            guest_ipv6: Some("fd00::100".to_string()),
            host_ipv6: Some("fd00::2".to_string()),
            guest_ipv6_local_only: local_only,
            ..Default::default()
        };
        assert_eq!(super::ipv6_default_route(&rootless(true)), Some(false));
        assert_eq!(super::ipv6_default_route(&rootless(false)), Some(true));
        assert_eq!(
            super::ipv6_default_route(&crate::network::NetworkConfig::default()),
            None
        );

        for (local_only, written) in [(true, false), (false, true)] {
            let identity = super::RestoreIdentity {
                ipv6_default_route: super::ipv6_default_route(&rootless(local_only)),
                ..Default::default()
            };
            let mut document = serde_json::json!({ "restore-epoch": "e" });
            identity.write_into(&mut document);
            assert_eq!(
                document["ipv6-default-route"],
                serde_json::Value::Bool(written),
                "local_only={local_only}: {document}"
            );
        }

        // The restore builds its identity, which both the vsock document and the MMDS
        // mirror write, from the namespace it set up for the clone.
        assert!(
            include_str!("snapshot.rs").contains(
                "ipv6_default_route: super::common::ipv6_default_route(&network_config),"
            ),
            "the restore no longer gives the guest its namespace's IPv6 mode"
        );
        // fc-agent reads the key this side writes.
        assert!(
            include_str!("../../fc-agent/src/types.rs")
                .contains("#[serde(rename = \"ipv6-default-route\", default)]"),
            "fc-agent no longer reads the restore document's ipv6-default-route key"
        );
    }

    /// The Full retry moves the diff aside while the VM is paused and removes it after the
    /// resume: an in-place diff shares the parent's extents, so removing it costs one
    /// reference per extent, which must not lengthen the pause (#1391).
    #[test]
    fn the_full_retry_removes_nothing_while_the_vm_is_paused() {
        let all = include_str!("common.rs");
        let src = &all[..all
            .find("#[cfg(test)]\nmod tests {")
            .expect("the test module")];
        let retry = src
            .find("Retrying as Full snapshot (VM still paused)")
            .expect("the Full retry");
        let resume = retry
            + src[retry..]
                .find("snapshot.post_save_pre_resume")
                .expect("the resume after the retry");
        let paused = &src[retry..resume];
        assert!(
            !paused.contains("remove_file("),
            "the Full retry removes a file while the VM is paused"
        );
        assert!(
            paused.contains("set_diff_aside("),
            "the Full retry does not set the diff aside"
        );
        assert!(
            src[resume..].contains("removing the diff set aside for the Full retry"),
            "the diff set aside for the Full retry is not removed after the resume"
        );
    }

    #[test]
    fn a_diff_set_aside_leaves_the_name_free() {
        let dir = tempfile::tempdir().unwrap();
        let diff = dir.path().join("memory.bin");
        std::fs::write(&diff, b"diff").unwrap();
        let aside = set_diff_aside(&diff, dir.path())
            .unwrap()
            .expect("a diff to set aside");
        assert!(!diff.exists());
        assert_eq!(std::fs::read(&aside).unwrap(), b"diff");
        assert_eq!(set_diff_aside(&diff, dir.path()).unwrap(), None);
    }

    /// A staged memory.bin that is a symlink is refused, so Firecracker cannot write the diff
    /// into the file it points at.
    #[test]
    fn a_staged_memory_symlink_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other.bin");
        std::fs::write(&other, vec![0u8; 8192]).unwrap();
        let staged = dir.path().join("memory.bin");
        std::os::unix::fs::symlink(&other, &staged).unwrap();
        let refused = staged_memory_refusal(&staged, 8192).unwrap();
        assert!(
            refused
                .as_deref()
                .is_some_and(|r| r.contains("not a regular file")),
            "{refused:?}"
        );
    }

    use super::*;
    use crate::state::VmState;
    use crate::storage::SnapshotType;
    use std::path::Path;

    #[test]
    fn data_run_bytes_counts_data_runs_and_not_holes() {
        use std::os::unix::fs::FileExt;

        // 64 KiB blocks, so the layout is exact on any filesystem whose block is
        // no larger, including 64 KiB-page hosts.
        const BLOCK: u64 = 64 * 1024;
        let file = tempfile::tempfile().unwrap();
        file.set_len(16 * BLOCK).unwrap();
        assert_eq!(
            data_run_bytes(&file).unwrap(),
            0,
            "a file that is all hole holds no data"
        );

        // Data at the start, a hole, two blocks of data, then a trailing hole.
        file.write_all_at(&vec![0xa5; BLOCK as usize], 0).unwrap();
        file.write_all_at(&vec![0x5a; 2 * BLOCK as usize], 5 * BLOCK)
            .unwrap();
        assert_eq!(data_run_bytes(&file).unwrap(), 3 * BLOCK);

        // A file that ends in data.
        file.write_all_at(&vec![0x3c; BLOCK as usize], 15 * BLOCK)
            .unwrap();
        assert_eq!(data_run_bytes(&file).unwrap(), 4 * BLOCK);
    }

    #[test]
    fn verified_cleanup_reports_every_failure_after_all_attempts() {
        let mut failures = CleanupFailures::default();
        failures.record(
            "signalling VMM",
            Err::<(), _>(anyhow::anyhow!("kill denied")),
        );
        failures.record(
            "cleaning network",
            Err::<(), _>(anyhow::anyhow!("netlink denied")),
        );
        failures.record("deleting state", Ok(()));

        let error = failures
            .into_result()
            .expect_err("verified cleanup must fail when any cleanup action failed");
        assert_eq!(
            format!("{error:#}"),
            "verified VM cleanup failed: signalling VMM: kill denied; cleaning network: netlink denied"
        );
    }

    #[test]
    fn snapshot_boundary_error_preserves_operation_and_both_recovery_failures() {
        let error = combine_snapshot_boundary_results::<()>(
            Err(anyhow::anyhow!("snapshot save failed")),
            Err(anyhow::anyhow!("hypervisor resume failed")),
            Err(anyhow::anyhow!("guest network reopen failed")),
        )
        .unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            "snapshot save failed; additionally: hypervisor resume failed; additionally: guest network reopen failed"
        );
    }

    #[test]
    fn verified_cleanup_checks_exact_process_identity_is_gone() {
        let pid = std::process::id();
        let start = crate::utils::process_start_time(pid).unwrap();
        let error = verify_process_reaped("test", Some((pid, start))).unwrap_err();
        assert!(format!("{error:#}").contains("is still running after cleanup"));

        verify_process_reaped("test", Some((pid, start + 1)))
            .expect("a reused PID with a different start time is not the owned process");
        verify_process_reaped("test", None).expect("an unstarted process owns no resource");
    }

    #[test]
    fn snapshot_boundary_recovery_failure_fails_successful_operation() {
        let error = combine_snapshot_boundary_results(
            Ok(()),
            Ok(()),
            Err(anyhow::anyhow!("guest network reopen failed")),
        )
        .unwrap_err();

        assert_eq!(format!("{error:#}"), "guest network reopen failed");
    }

    #[test]
    fn snapshot_boundary_uses_exact_recorded_custom_vsock_path() {
        let mut state = make_vm_state("vm-custom-vsock", None);
        state.config.vsock_socket_path =
            Some(std::path::PathBuf::from("/srv/custom-vsock/vsock.sock"));

        assert_eq!(
            recorded_vsock_socket_path(&state).unwrap(),
            Path::new("/srv/custom-vsock/vsock.sock")
        );

        state.config.vsock_socket_path = None;
        let error = recorded_vsock_socket_path(&state).unwrap_err();
        assert_eq!(
            error.to_string(),
            "running VM vm-custom-vsock has no recorded vsock socket path"
        );

        state.config.vsock_socket_path = Some(std::path::PathBuf::from("relative/vsock.sock"));
        let error = recorded_vsock_socket_path(&state).unwrap_err();
        assert!(error
            .to_string()
            .contains("non-absolute recorded vsock socket path"));
    }

    #[test]
    fn restore_redirect_covers_exact_custom_vsock_source_directory() {
        let disk_dirs = vec![PathBuf::from("/runtime/source-vm")];
        let redirects = build_clone_mount_redirects(
            &disk_dirs,
            Path::new("/srv/dedicated-vsock/vsock.sock"),
            Path::new("/runtime/clone"),
            Path::new("/runtime/clone"),
            true,
        )
        .unwrap();
        assert_eq!(
            redirects,
            vec![
                (
                    PathBuf::from("/runtime/source-vm"),
                    PathBuf::from("/runtime/clone")
                ),
                (
                    PathBuf::from("/srv/dedicated-vsock"),
                    PathBuf::from("/runtime/clone")
                ),
            ]
        );

        // The conventional colocated source must not create two bind mounts
        // onto the same directory.
        let redirects = build_clone_mount_redirects(
            &disk_dirs,
            Path::new("/runtime/source-vm/vsock.sock"),
            Path::new("/runtime/clone"),
            Path::new("/runtime/clone"),
            true,
        )
        .unwrap();
        assert_eq!(redirects.len(), 1);
    }

    /// A custom clone-side vsock target with a COLOCATED source splits at the
    /// existing `disks/` boundary: whole source dir -> vsock target first, the
    /// clone's disks bound back on top. The order is load-bearing — the second
    /// mountpoint resolves inside the first mount.
    #[test]
    fn custom_clone_vsock_target_splits_colocated_source_at_the_disks_boundary() {
        let disk_dirs = vec![PathBuf::from("/runtime/source-vm")];
        let redirects = build_clone_mount_redirects(
            &disk_dirs,
            Path::new("/runtime/source-vm/vsock.sock"),
            Path::new("/runtime/clone"),
            Path::new("/srv/custom-vsock"),
            true,
        )
        .unwrap();
        assert_eq!(
            redirects,
            vec![
                (
                    PathBuf::from("/runtime/source-vm"),
                    PathBuf::from("/srv/custom-vsock")
                ),
                (
                    PathBuf::from("/runtime/source-vm/disks"),
                    PathBuf::from("/runtime/clone/disks")
                ),
            ]
        );

        // Dedicated source dir + custom target: one direct pair, disks stay in
        // the clone runtime dir.
        let redirects = build_clone_mount_redirects(
            &disk_dirs,
            Path::new("/srv/dedicated-vsock/vsock.sock"),
            Path::new("/runtime/clone"),
            Path::new("/srv/custom-vsock"),
            true,
        )
        .unwrap();
        assert_eq!(
            redirects,
            vec![
                (
                    PathBuf::from("/runtime/source-vm"),
                    PathBuf::from("/runtime/clone")
                ),
                (
                    PathBuf::from("/srv/dedicated-vsock"),
                    PathBuf::from("/srv/custom-vsock")
                ),
            ]
        );

        // Identity case (converged relaunch reusing the same --vsock-dir): the
        // VMM binds the real directory directly, no self-bind pair.
        let redirects = build_clone_mount_redirects(
            &disk_dirs,
            Path::new("/srv/custom-vsock/vsock.sock"),
            Path::new("/runtime/clone"),
            Path::new("/srv/custom-vsock"),
            true,
        )
        .unwrap();
        assert_eq!(
            redirects,
            vec![(
                PathBuf::from("/runtime/source-vm"),
                PathBuf::from("/runtime/clone")
            )]
        );
    }

    /// The clone's own directories inside the view get a pair onto themselves, so the
    /// tmpfs over the view does not hide them: its runtime directory always, and a vsock
    /// directory inside the view unless a pair already covers it.
    #[test]
    fn the_clone_mount_view_keeps_the_clone_s_own_directories_visible() {
        let view = Path::new("/data/vm-disks");
        let clone = Path::new("/data/vm-disks/clone");
        let disks = vec![(
            PathBuf::from("/data/vm-disks/source"),
            PathBuf::from("/data/vm-disks/clone"),
        )];
        let own = |dir: &str| (PathBuf::from(dir), PathBuf::from(dir));

        let redirects = clone_mount_view(view, disks.clone(), clone, clone, &[]).unwrap();
        assert_eq!(redirects.view, view);
        assert_eq!(
            redirects.pairs,
            [disks.clone(), vec![own("/data/vm-disks/clone")]].concat()
        );

        let redirects =
            clone_mount_view(view, disks.clone(), clone, Path::new("/srv/vsock"), &[]).unwrap();
        assert_eq!(
            redirects.pairs,
            [disks.clone(), vec![own("/data/vm-disks/clone")]].concat()
        );

        let redirects = clone_mount_view(
            view,
            disks.clone(),
            clone,
            Path::new("/data/vm-disks/clone/v"),
            &[],
        )
        .unwrap();
        assert_eq!(
            redirects.pairs,
            [disks.clone(), vec![own("/data/vm-disks/clone")]].concat()
        );

        let redirects = clone_mount_view(
            view,
            disks.clone(),
            clone,
            Path::new("/data/vm-disks/vsock"),
            &[],
        )
        .unwrap();
        assert_eq!(
            redirects.pairs,
            [
                disks.clone(),
                vec![own("/data/vm-disks/clone"), own("/data/vm-disks/vsock")]
            ]
            .concat()
        );

        // A relaunch that restores into the source's own directory already has its pair.
        let same = vec![(
            PathBuf::from("/data/vm-disks/clone"),
            PathBuf::from("/data/vm-disks/clone"),
        )];
        assert_eq!(
            clone_mount_view(view, same.clone(), clone, clone, &[])
                .unwrap()
                .pairs,
            same
        );
    }

    /// A restore whose load overrides every source path reads nothing under the view, the
    /// directory every VM's runtime directory is in: it needs no mount namespace, and listing
    /// that directory takes the lock every other start's `mkdir` needs. The other two kinds
    /// of load list it, for the directories and the files they keep visible.
    ///
    /// RED BEFORE THE FIX: every restore listed the view twice and threw the result away
    /// when the load overrode everything, so here, where the view cannot be listed, it
    /// failed.
    #[test]
    fn a_load_that_overrides_every_path_does_not_list_the_view() {
        let root = tempfile::tempdir().unwrap();
        // Not a directory: listing it fails, so a restore that succeeds did not list it.
        let unlistable = root.path().join("not-a-directory");
        std::fs::write(&unlistable, b"").unwrap();
        let clone = unlistable.join("vm-clone");
        let redirects = clone_mount_redirects(
            LoadOverrides::Everything,
            &unlistable,
            Vec::new(),
            &clone,
            &clone,
        )
        .expect("a load that overrides everything listed the view");
        assert!(redirects.is_none(), "it needs no mount namespace");
        for overrides in [LoadOverrides::None, LoadOverrides::Vsock] {
            let error = clone_mount_redirects(overrides, &unlistable, Vec::new(), &clone, &clone)
                .expect_err("a load that needs the view did not list it");
            assert!(
                format!("{error:#}").contains("for the clone's mount view"),
                "{error:#}"
            );
        }

        // A load that needs the view gets what the view holds.
        let view = root.path().join("vm-disks");
        let (clone, other) = (view.join("vm-clone"), view.join("vm-other"));
        std::fs::create_dir_all(&clone).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(view.join("ro.img"), b"").unwrap();
        let redirects =
            clone_mount_redirects(LoadOverrides::Vsock, &view, Vec::new(), &clone, &clone)
                .unwrap()
                .expect("a load that does not override the disks needs the view");
        assert_eq!(redirects.keep, vec![other]);
        assert_eq!(redirects.keep_files, vec![view.join("ro.img")]);
        assert!(clone_mount_redirects(
            LoadOverrides::Everything,
            &view,
            Vec::new(),
            &clone,
            &clone
        )
        .unwrap()
        .is_none());

        // The restore goes through that function and lists nothing itself.
        let source = include_str!("common.rs");
        let prepare = &source[source.find("async fn prepare_clone_substrate(").unwrap()..];
        let prepare = &prepare[..prepare.find("\n}\n").unwrap()];
        assert!(prepare.contains("clone_mount_redirects(overrides, &view,"));
        for listing in ["view_entries(", "view_files(", "read_dir("] {
            assert!(
                !prepare.contains(listing),
                "prepare_clone_substrate calls {listing} itself"
            );
        }
    }

    /// A restore resolves the VMM log's place, which fails on an invalid
    /// `FCVM_FIRECRACKER_LOG_LEVEL`, before `prepare_clone_substrate` starts the rootless
    /// holder. A `?` after that point returns past `cleanup_failed_clone_holder`, and the agent
    /// registry keeps the holder's channel, so the holder outlives the failed restore.
    ///
    /// RED BEFORE THE FIX: the log was resolved where the VmManager is built, after the
    /// substrate.
    #[test]
    fn a_restore_resolves_the_vmm_log_before_the_holder_starts() {
        let source = include_str!("common.rs");
        let restore = &source[source.find("pub async fn restore_from_snapshot(").unwrap()..];
        let restore = &restore[..restore.find("\n}\n").unwrap()];
        let log = restore
            .find("crate::firecracker::firecracker_log(")
            .expect("the restore resolves the VMM log");
        let substrate = restore
            .find("prepare_clone_substrate(")
            .expect("the restore prepares the substrate");
        assert!(
            log < substrate,
            "the VMM log is resolved after prepare_clone_substrate starts the holder"
        );
    }

    /// Teardown removes a network beside the exiting processes only when the network says it
    /// may, only after every signal is out, and never while the health monitor, which enters
    /// the namespace, still runs.
    #[test]
    fn a_network_goes_beside_the_exiting_processes_only_after_signals_and_the_monitor() {
        let source = include_str!("common.rs");
        let cleanup = &source[source.find("async fn cleanup_vm_inner(").unwrap()..];
        let cleanup = &cleanup[..cleanup.find("\n}\n").unwrap()];
        let at = |text: &str| cleanup.find(text).unwrap_or_else(|| panic!("no {text}"));
        let order = [
            at("vm_manager.start_kill()"),
            at("network.start_kill_processes()"),
            at("network.cleanup_beside_processes()"),
            at("let health_stopped = health_stopped.await;"),
            at("true => Some((network.cleanup().await"),
            at("tokio::join!(processes_gone, health_then_network)"),
            at("let processes_reaped = vm_reaped.is_ok() && holder_gone.is_ok();"),
            at("let cleaned = network.cleanup().await;"),
            at("if !processes_reaped {"),
            at("network.delete_left_link().await;"),
        ];
        assert!(order.is_sorted(), "{order:?}");
        assert_eq!(cleanup.matches("network.cleanup()").count(), 2);
    }

    /// The extra disks a clone reflinks into its disk directory are made while holding one of
    /// the store's reflink slots, as the root disk's reflink is (#2311).
    #[test]
    fn a_clones_extra_disk_reflinks_hold_a_reflink_slot() {
        let source = include_str!("common.rs");
        let prepare = &source[source.find("async fn prepare_clone_substrate(").unwrap()..];
        let prepare = &prepare[..prepare.find("\n}\n").unwrap()];
        let slot = prepare
            .find("creates_in_flight::wait_reflink_slot(")
            .expect("prepare_clone_substrate waits for a reflink slot");
        let reflink = prepare
            .find("reflink_copy(&source, &dest)")
            .expect("prepare_clone_substrate reflinks the extra disks");
        assert!(
            slot < reflink,
            "the slot is taken after the first extra disk's reflink starts"
        );
    }

    /// With buckets in the view: a bucket that holds a redirect's mountpoint or the clone's own
    /// directory is opened into its VMs' directories, which are kept one by one; any other
    /// bucket, and a VM directory of the layout before the buckets, is kept whole.
    #[test]
    fn a_bucket_that_holds_a_mountpoint_is_opened_and_one_that_does_not_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let view = root.path().join("vm-disks");
        let (held, quiet, own) = (view.join("3c"), view.join("7f"), view.join("a0"));
        let (source, neighbour, clone) = (
            held.join("vm-source"),
            held.join("vm-neighbour"),
            own.join("vm-clone"),
        );
        let flat = view.join("vm-old");
        for dir in [&source, &neighbour, &quiet.join("vm-other"), &clone, &flat] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let pairs = vec![(source.clone(), clone.clone())];
        let (entries, _) = expand_buckets(view_entries(&view).unwrap(), &pairs, &[&clone]).unwrap();
        assert_eq!(
            entries,
            [
                clone.clone(),
                neighbour.clone(),
                source.clone(),
                quiet.clone(),
                flat.clone()
            ]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>(),
            "the source's bucket and the clone's are opened into their VMs' directories; the \
             bucket with no mountpoint and the old layout's VM directory stay whole"
        );
        let redirects = clone_mount_view(&view, pairs, &clone, &clone, &entries).unwrap();
        assert!(
            !redirects.keep.iter().any(|dir| *dir == held || *dir == own),
            "a bucket that holds a mountpoint is never bound onto itself (#1187): {:?}",
            redirects.keep
        );
        assert!(redirects.keep.contains(&neighbour) && redirects.keep.contains(&quiet));
        assert!(
            !redirects
                .pairs
                .iter()
                .any(|(mountpoint, _)| *mountpoint == held),
            "{:?}",
            redirects.pairs
        );
    }

    /// Retired disk directories (`.trash-<vm_id>`) and the pool's own directory
    /// (`vm-disks/.pool`) are no VM's directory and never a source path: the mount view
    /// binds none of them, each of which would be one more mount per clone.
    #[test]
    fn the_mount_view_keeps_no_dot_entry() {
        let root = tempfile::tempdir().unwrap();
        let view = root.path().join("vm-disks");
        let held = view.join("3c");
        let (source, clone) = (held.join("vm-source"), view.join("a0").join("vm-clone"));
        let dotted = [
            held.join(".trash-vm-0123456789abcdef0123456789abcdef"),
            view.join(".pool"),
            view.join(".trash-pool-0123456789abcdef0123456789abcdef"),
        ];
        for dir in [&source, &clone].into_iter().chain(&dotted) {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(view.join(".pool").join("phase.lock"), b"").unwrap();
        let pairs = vec![(source.clone(), clone.clone())];
        let (entries, files) =
            expand_buckets(view_entries(&view).unwrap(), &pairs, &[&clone]).unwrap();
        for path in entries.iter().chain(&files) {
            assert!(
                !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.')),
                "the mount view keeps {}",
                path.display()
            );
        }
        assert!(entries.contains(&source));
    }

    /// A regular file directly in a bucket the mount view opens (a read-only `--disk` image
    /// a source VM was given at `<vm-disks>/<b>/data.raw`) stays reachable to the clone's
    /// VMM: the view keeps it, as it keeps a file directly in `vm-disks`, whatever its name.
    #[test]
    fn a_file_in_an_opened_bucket_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let view = root.path().join("vm-disks");
        let held = view.join("3c");
        let (source, clone) = (held.join("vm-source"), view.join("a0").join("vm-clone"));
        for dir in [&source, &clone] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let disk = held.join("data.raw");
        std::fs::write(&disk, b"").unwrap();
        let top = view.join("top.raw");
        std::fs::write(&top, b"").unwrap();
        // The store's own entries are directories, so a file with a dot name is still a disk.
        let dotted = [view.join(".external.raw"), held.join(".data.raw")];
        for file in &dotted {
            std::fs::write(file, b"").unwrap();
        }
        let redirects = clone_mount_redirects(
            LoadOverrides::None,
            &view,
            vec![(source.clone(), clone.clone())],
            &clone,
            &clone,
        )
        .unwrap()
        .expect("a mount view");
        assert!(
            redirects.keep_files.contains(&disk)
                && redirects.keep_files.contains(&top)
                && dotted
                    .iter()
                    .all(|file| redirects.keep_files.contains(file)),
            "{:?}",
            redirects.keep_files
        );
    }

    /// A directory with a dot name that is not one of the store's own (a read-only `--disk`
    /// at `vm-disks/.mydisks/data.raw`, or under `vm-disks/.trash-mine`) is kept in the view
    /// like any other directory, and so is a regular file with one of the store's names (a
    /// `--disk` at `vm-disks/.trash-backup.raw`): the store's own entries are directories
    /// with exactly the store's names.
    ///
    /// RED BEFORE THE FIX: every dot-named directory was taken for the store's own, then a
    /// regular file named like the trash was hidden from the clone's VMM, and then every
    /// directory whose name began `.trash-`.
    #[test]
    fn a_dot_named_directory_and_a_file_named_like_the_trash_are_kept() {
        let root = tempfile::tempdir().unwrap();
        let view = root.path().join("vm-disks");
        let (source, clone) = (view.join("vm-source"), view.join("vm-clone"));
        let mydisks = view.join(".mydisks");
        let mine = view.join(".trash-mine");
        for dir in [&source, &clone, &mydisks, &mine] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(mydisks.join("data.raw"), b"").unwrap();
        let (pool, trashed) = (view.join(".pool"), view.join(".trash-backup.raw"));
        for file in [&pool, &trashed] {
            std::fs::write(file, b"").unwrap();
        }
        let redirects = clone_mount_redirects(
            LoadOverrides::None,
            &view,
            vec![(source.clone(), clone.clone())],
            &clone,
            &clone,
        )
        .unwrap()
        .expect("a mount view");
        for dir in [&mydisks, &mine] {
            assert!(
                redirects.keep.contains(dir),
                "the view hides {}: {:?}",
                dir.display(),
                redirects.keep
            );
        }
        assert!(
            redirects.keep_files.contains(&pool) && redirects.keep_files.contains(&trashed),
            "the view hides a regular file named like the store's own directories: {:?}",
            redirects.keep_files
        );
    }

    /// A read-only `--disk` under another directory of vm-disks stays reachable,
    /// whatever that directory is called: every directory the view holds that no
    /// redirect replaces is kept, bound onto itself when it still exists as the VMM starts.
    ///
    /// RED BEFORE THE FIX: the view held only the redirects and the clone's own
    /// directories, so the tmpfs hid the other directories and the load could not open
    /// a disk in one.
    #[test]
    fn the_clone_mount_view_exposes_every_other_directory_of_the_view() {
        let root = tempfile::tempdir().unwrap();
        let view = root.path().join("vm-disks");
        let source = view.join("vm-source");
        let clone = view.join("vm-clone");
        let other = view.join("vm-other");
        let external = view.join("external.data");
        for dir in [&source, &clone, &other, &external] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(view.join("not-a-dir"), b"").unwrap();
        let entries = view_entries(&view).unwrap();
        assert_eq!(
            entries,
            vec![
                external.clone(),
                clone.clone(),
                other.clone(),
                source.clone()
            ]
        );
        let disks = vec![(source.clone(), clone.clone())];
        let redirects = clone_mount_view(&view, disks.clone(), &clone, &clone, &entries).unwrap();
        assert_eq!(
            redirects.pairs,
            [disks, vec![(clone.clone(), clone.clone())]].concat()
        );
        assert_eq!(redirects.keep, vec![external.clone(), other.clone()]);
    }

    /// A source whose `--vsock-dir` sits in a directory of its own inside vm-disks: that
    /// directory holds the vsock redirect's mountpoint, so it is bound first and the
    /// redirect lands inside it.
    ///
    /// RED BEFORE THE FIX: the directory was refused for containing the redirect.
    #[test]
    fn a_named_directory_that_holds_a_redirect_is_bound_before_it() {
        let root = tempfile::tempdir().unwrap();
        let view = root.path().join("vm-disks");
        let shared = view.join("shared");
        let source_vsock = shared.join("source");
        let clone = view.join("vm-clone");
        for dir in [&source_vsock, &clone] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let redirect = (source_vsock.clone(), clone.clone());
        let entries = view_entries(&view).unwrap();
        let redirects =
            clone_mount_view(&view, vec![redirect.clone()], &clone, &clone, &entries).unwrap();
        assert_eq!(
            redirects.pairs,
            vec![
                (shared.clone(), shared.clone()),
                redirect,
                (clone.clone(), clone.clone())
            ]
        );
        assert!(redirects.keep.is_empty(), "{:?}", redirects.keep);
    }

    /// A vsock directory that contains a redirect's mountpoint (`--vsock-dir` set to
    /// `vm-disks` itself) is refused: a pair binding it onto itself, applied after the
    /// disk redirects, would cover them with the host's directories, and the VMM would
    /// open the source VM's disks again.
    #[test]
    fn a_vsock_dir_that_contains_a_redirect_is_refused() {
        let view = Path::new("/data/vm-disks");
        let clone = Path::new("/data/vm-disks/clone");
        let disks = vec![(
            PathBuf::from("/data/vm-disks/source"),
            PathBuf::from("/data/vm-disks/clone"),
        )];
        let error = clone_mount_view(view, disks, clone, view, &[]).unwrap_err();
        assert!(
            format!("{error:#}").contains("/data/vm-disks contains /data/vm-disks/source"),
            "{error:#}"
        );
    }

    /// Aliased layouts are rejected outright: a source vsock dir nested inside
    /// a disk dir (or containing one) would let a later-ordered bind shadow
    /// the clone's disks (mounts apply in order), and relative components
    /// dodge the prefix checks entirely. Snapshot metadata is an on-disk
    /// artifact, so the restore must not trust it to be well-formed.
    #[test]
    fn nested_or_relative_source_vsock_dirs_are_rejected() {
        let disk_dirs = vec![PathBuf::from("/runtime/source-vm")];
        for bad in [
            // inside a disk dir: its bind would shadow clone_dir/disks
            "/runtime/source-vm/disks/vsock.sock",
            // parent of a disk dir: its bind would shadow the disk binds
            "/runtime/vsock.sock",
            // relative components dodge prefix checks
            "/runtime/source-vm/../escape/vsock.sock",
        ] {
            let result = build_clone_mount_redirects(
                &disk_dirs,
                Path::new(bad),
                Path::new("/runtime/clone"),
                Path::new("/srv/custom-vsock"),
                true,
            );
            assert!(result.is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn restore_rejects_vsock_metadata_that_does_not_match_vmstate() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(temp.path(), b"prefix/srv/right/vsock.sock/suffix").unwrap();
        assert_vmstate_vsock_source_matches(temp.path(), Path::new("/srv/right/vsock.sock"))
            .unwrap();
        let error =
            assert_vmstate_vsock_source_matches(temp.path(), Path::new("/srv/wrong/vsock.sock"))
                .unwrap_err();
        assert!(error
            .to_string()
            .contains("does not contain recorded source"));
    }

    /// A health monitor that ignores cooperative cancellation must still be gone before the
    /// stop barrier returns. Before the fix, the timeout branch dropped its `JoinHandle`,
    /// detaching the task; this test then observed `dropped == false`.
    #[tokio::test(start_paused = true)]
    async fn health_monitor_timeout_aborts_and_reaps_task() {
        struct DropOracle(std::sync::Arc<std::sync::atomic::AtomicBool>);

        impl Drop for DropOracle {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let cancel = tokio_util::sync::CancellationToken::new();
        let ignored_cancel = cancel.clone();
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_dropped = std::sync::Arc::clone(&dropped);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let health_monitor = tokio::spawn(async move {
            let _drop_oracle = DropOracle(task_dropped);
            let _ignored_cancel = ignored_cancel;
            started_tx.send(()).unwrap();
            // Deliberately ignore graceful cancellation forever. Tokio abort must destroy
            // this future, and awaiting its JoinHandle must observe that destruction.
            std::future::pending::<()>().await;
        });
        started_rx.await.unwrap();
        cancel.cancel();

        let stopper = tokio::spawn(stop_health_monitor(health_monitor));
        tokio::task::yield_now().await;
        assert!(
            !stopper.is_finished(),
            "the graceful-stop budget must be honored"
        );

        tokio::time::advance(HEALTH_MONITOR_STOP_BUDGET - std::time::Duration::from_millis(1))
            .await;
        tokio::task::yield_now().await;
        assert!(
            !dropped.load(std::sync::atomic::Ordering::SeqCst),
            "the monitor must not be aborted before its graceful-stop budget"
        );

        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        tokio::time::timeout(std::time::Duration::from_secs(1), stopper)
            .await
            .expect("health-monitor stop remained blocked after abort")
            .expect("health-monitor stopper task panicked");
        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "the timed-out health-monitor future must be dropped before the stop barrier returns"
        );
    }

    /// Regression guard for the deaf-clone bug: a snapshot taken from a restored
    /// VM embeds the ancestor's restore epoch in guest memory, so two restores in
    /// the same wall-clock second MUST still produce different epochs — otherwise
    /// fc-agent sees an unchanged epoch, skips handle_clone_restore, and the clone
    /// never becomes healthy. Wall-clock-second epochs fail this; unique-per-call
    /// epochs pass.
    #[test]
    fn restore_epochs_differ_for_back_to_back_restores() {
        let a = new_restore_epoch();
        let b = new_restore_epoch();
        assert_ne!(
            a, b,
            "restore epochs minted back-to-back (same wall-clock second) must differ"
        );
    }

    /// Taking a snapshot's lock, or a VM's snapshot lock, again does not truncate the lock
    /// file: every clone takes its snapshot's lock, and an O_TRUNC open takes the inode lock
    /// for writing and modifies the file (an IN_MODIFY event; creating it is not one).
    #[tokio::test]
    async fn taking_a_snapshot_lock_again_truncates_nothing() {
        use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
        let root = tempfile::tempdir().unwrap();
        let snapshot_dir = root.path().join("snap");
        let runtime = root.path().join("vm");
        std::fs::create_dir_all(&runtime).unwrap();
        drop(
            acquire_snapshot_dir_lock(&snapshot_dir, false)
                .await
                .unwrap(),
        );
        drop(
            acquire_vm_snapshot_lock_within(&runtime, std::time::Duration::from_secs(1))
                .await
                .unwrap(),
        );
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
        for dir in [root.path(), &root.path().join("vm")] {
            inotify.add_watch(dir, AddWatchFlags::IN_MODIFY).unwrap();
        }
        drop(
            acquire_snapshot_dir_lock(&snapshot_dir, false)
                .await
                .unwrap(),
        );
        drop(
            acquire_vm_snapshot_lock_within(&runtime, std::time::Duration::from_secs(1))
                .await
                .unwrap(),
        );
        let modified: Vec<_> = match inotify.read_events() {
            Ok(events) => events.into_iter().map(|e| e.name).collect(),
            Err(nix::errno::Errno::EAGAIN) => Vec::new(),
            Err(error) => panic!("reading inotify events: {error}"),
        };
        assert!(modified.is_empty(), "lock files modified: {modified:?}");
    }

    const VM_SNAPSHOT_LOCK_CHILD: &str = "FCVM_TEST_VM_SNAPSHOT_LOCK_CHILD";
    /// The child's exit codes: it got the lock, or it was refused within its wait.
    const LOCK_TAKEN: i32 = 10;
    const LOCK_REFUSED: i32 = 11;

    /// Every taker of a VM's snapshot lock opens one file. The VM's own fcvm takes it from the
    /// runtime directory it started the VM in and recorded; every other process
    /// (`fcvm snapshot create`, `fcvm balloon`) takes it from the runtime directory the VM's
    /// state records. Here this process holds the lock as the owner, and a second process
    /// loads the state from disk and takes the lock as `fcvm balloon` does: it is refused while
    /// the owner holds it, and gets it once the owner lets go.
    #[test]
    fn a_second_process_takes_the_vm_snapshot_lock_the_owner_holds() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        if let Some(root) = std::env::var_os(VM_SNAPSHOT_LOCK_CHILD) {
            let root = PathBuf::from(root);
            let taken = runtime.block_on(async {
                let manager = crate::state::StateManager::new(root.join("state"));
                let state = manager.load_state("vm-lockpair").await.unwrap();
                acquire_vm_snapshot_lock_within(
                    &state.vm_runtime_dir(),
                    std::time::Duration::from_millis(300),
                )
                .await
                .unwrap()
            });
            std::process::exit(if taken.is_some() {
                LOCK_TAKEN
            } else {
                LOCK_REFUSED
            });
        }

        let root = tempfile::tempdir().unwrap();
        let vm_runtime_dir = root.path().join("run/vm/3c/lockpair");
        let vm_disk_dir = root.path().join("store/vm-disks/3c/vm-lockpair");
        std::fs::create_dir_all(&vm_runtime_dir).unwrap();
        std::fs::create_dir_all(&vm_disk_dir).unwrap();
        let held = runtime.block_on(async {
            let manager = crate::state::StateManager::new(root.path().join("state"));
            manager.init().await.unwrap();
            let mut state = VmState::new(
                "vm-lockpair".to_string(),
                "alpine:latest".to_string(),
                1,
                512,
            );
            state.config.vm_runtime_dir = Some(vm_runtime_dir.clone());
            state.config.vm_disk_dir = Some(vm_disk_dir.clone());
            manager.save_state(&state).await.unwrap();
            // The owner, from the directory it recorded.
            acquire_vm_snapshot_lock(&vm_runtime_dir).await.unwrap()
        });
        let second = || {
            std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "commands::common::tests::a_second_process_takes_the_vm_snapshot_lock_the_owner_holds",
                    "--nocapture",
                ])
                .env(VM_SNAPSHOT_LOCK_CHILD, root.path())
                .status()
                .expect("running the second process")
                .code()
        };
        assert_eq!(
            second(),
            Some(LOCK_REFUSED),
            "a second process got the VM's snapshot lock while its owner held it: the two \
             opened different files"
        );
        drop(held);
        assert_eq!(
            second(),
            Some(LOCK_TAKEN),
            "the second process did not get the lock once the owner let go"
        );
        assert!(vm_snapshot_lock_path(&vm_runtime_dir).exists());
        assert!(
            std::fs::read_dir(&vm_disk_dir).unwrap().next().is_none(),
            "the lock was made on the store"
        );
    }

    /// Every caller of the per-VM snapshot lock names the VM's runtime directory: as the
    /// VM's state records it (`vm_state.vm_runtime_dir()`), or as the start that recorded it
    /// holds it (`data_dir`), so all of them open the file [`vm_snapshot_lock_path`] names,
    /// and nothing else names that file.
    #[test]
    fn every_taker_of_the_vm_snapshot_lock_names_the_runtime_directory() {
        let sources = [
            ("common.rs", include_str!("common.rs")),
            ("snapshot.rs", include_str!("snapshot.rs")),
            ("podman/snapshot.rs", include_str!("podman/snapshot.rs")),
            ("podman/mod.rs", include_str!("podman/mod.rs")),
            ("balloon.rs", include_str!("balloon.rs")),
        ];
        // The callee, and which argument names the directory.
        let callees = [
            ("acquire_vm_snapshot_lock(", 0),
            ("acquire_vm_snapshot_lock_within(", 0),
            ("acquire_vm_snapshot_lock_for_create(", 0),
            ("require_active_balloon(", 1),
            ("lock_for_set(", 0),
        ];
        let allowed = [
            "&vm_state.vm_runtime_dir()",
            "&data_dir",
            "&ctx.data_dir",
            "vm_runtime_dir",
        ];
        let mut calls = Vec::new();
        let code_of = |source: &'static str| {
            &source[..source
                .find("#[cfg(test)]\nmod tests {")
                .expect("a test module")]
        };
        for (name, source) in sources {
            let code = code_of(source);
            for (callee, argument) in callees {
                for (at, _) in code.match_indices(callee) {
                    let line_start = code[..at].rfind('\n').map_or(0, |i| i + 1);
                    let line = code[line_start..at].trim_start();
                    if line.starts_with("//") || code[..at].ends_with("fn ") {
                        continue;
                    }
                    // Split the call's arguments at top-level commas, so an argument that is
                    // itself a call (`&vm_state.vm_runtime_dir()`) keeps its parentheses.
                    let mut depth = 0usize;
                    let mut parts = vec![String::new()];
                    for ch in code[at + callee.len()..].chars() {
                        match ch {
                            '(' | '[' | '{' => depth += 1,
                            ')' | ']' | '}' if depth == 0 => break,
                            ')' | ']' | '}' => depth -= 1,
                            ',' if depth == 0 => {
                                parts.push(String::new());
                                continue;
                            }
                            _ => {}
                        }
                        parts.last_mut().expect("one part at least").push(ch);
                    }
                    let named = parts
                        .get(argument)
                        .map(|part| part.trim().to_string())
                        .unwrap_or_default();
                    calls.push(format!("{name}: {callee}{named}"));
                    assert!(
                        allowed.contains(&named.as_str()),
                        "{name}: {callee} names {named:?}, not the VM's runtime directory"
                    );
                }
            }
        }
        assert!(
            calls.len() >= 8,
            "the scan found too few callers: {calls:?}"
        );
        let common = code_of(include_str!("common.rs"));
        assert_eq!(
            common.matches("\"snapshot.lock\"").count(),
            1,
            "the per-VM lock's name appears outside vm_snapshot_lock_path"
        );
    }

    /// A tag always names a whole snapshot while its next generation is put in place, and one
    /// that cannot be put in place leaves the tag as it was.
    #[tokio::test]
    async fn replacing_a_snapshot_never_leaves_its_tag_without_one() {
        let root = tempfile::tempdir().unwrap();
        let (tag, staging) = (root.path().join("tag"), root.path().join("tag.creating"));
        let make = |dir: &Path, generation: &str| {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("config.json"), generation).unwrap();
        };
        let named = || std::fs::read_to_string(tag.join("config.json")).ok();
        let entries = || std::fs::read_dir(root.path()).unwrap().count();
        make(&staging, "first");
        super::replace_dir(&staging, &tag).await.unwrap();
        assert_eq!(named().as_deref(), Some("first"));

        // The next generation is not there: its rename fails.
        super::replace_dir(&staging, &tag).await.unwrap_err();
        assert_eq!(named().as_deref(), Some("first"));

        make(&staging, "second");
        super::replace_dir(&staging, &tag).await.unwrap();
        assert_eq!(named().as_deref(), Some("second"));
        assert_eq!(entries(), 1, "the first generation is gone");
    }

    /// A snapshot whose config cannot be looked up is not taken for an incomplete one.
    #[test]
    fn a_snapshot_that_cannot_be_read_is_not_incomplete() {
        let root = tempfile::tempdir().unwrap();
        assert!(super::has_no_config(root.path()));
        // The lookup fails (ELOOP).
        let it = root.path().join("loop");
        std::os::unix::fs::symlink(&it, &it).unwrap();
        assert!(!super::has_no_config(&it));
        std::fs::write(root.path().join("config.json"), "{}").unwrap();
        assert!(!super::has_no_config(root.path()));
    }

    /// `with_extension` would map "app.v1" onto "app.creating", colliding with an
    /// unrelated tag's files — snapshot_sibling must APPEND instead.
    #[test]
    fn snapshot_sibling_appends_suffix_even_with_dotted_tags() {
        assert_eq!(
            snapshot_sibling(Path::new("/snaps/app"), "creating"),
            Path::new("/snaps/app.creating")
        );
        assert_eq!(
            snapshot_sibling(Path::new("/snaps/app.v1"), "creating"),
            Path::new("/snaps/app.v1.creating")
        );
        assert_eq!(
            snapshot_sibling(Path::new("/snaps/app.v1"), "old"),
            Path::new("/snaps/app.v1.old")
        );
        // Distinct dotted tags must never collide on their auxiliary files.
        assert_ne!(
            snapshot_sibling(Path::new("/snaps/app.v1"), "lock"),
            snapshot_sibling(Path::new("/snaps/app.v2"), "lock")
        );
    }

    fn make_vm_state(vm_id: &str, original_vsock: Option<&str>) -> VmState {
        let mut state = VmState::new(vm_id.to_string(), "nginx:alpine".to_string(), 2, 1024);
        state.config.vm_runtime_dir = Some(PathBuf::from(format!("/runtime/{vm_id}")));
        state.config.vm_disk_dir = Some(paths::vm_disk_dir(vm_id));
        state.config.network = NetworkConfig::default();
        state.config.health_check_url = Some("http://localhost/".to_string());
        state.config.hugepages = false;
        state.config.username = Some("testuser".to_string());
        state.config.user = Some("1000:1000".to_string());
        state.config.original_vsock_vm_id = original_vsock.map(|s| s.to_string());
        state.config.vsock_socket_path =
            Some(PathBuf::from(format!("/runtime/{vm_id}/vsock.sock")));
        state.config.source_vsock_socket_path = Some(PathBuf::from(format!(
            "/runtime/{}/vsock.sock",
            original_vsock.unwrap_or(vm_id)
        )));
        state
    }

    #[test]
    fn snapshot_create_lock_requests_are_canonical_and_deduplicate_self_parent() {
        let parent = Path::new("/snapshots/a-parent");
        let target = Path::new("/snapshots/z-target");
        assert_eq!(
            snapshot_create_lock_requests(target, Some(parent), ParentLock::Shared),
            vec![
                (parent.to_path_buf(), ParentLock::Shared),
                (target.to_path_buf(), ParentLock::Exclusive)
            ]
        );
        assert_eq!(
            snapshot_create_lock_requests(target, Some(target), ParentLock::Shared),
            vec![(target.to_path_buf(), ParentLock::Exclusive)]
        );
    }

    #[tokio::test]
    async fn snapshot_create_generation_locks_pin_parent_until_drop() {
        let tmp = tempfile::TempDir::new().unwrap();
        let parent = tmp.path().join("a-parent");
        let target = tmp.path().join("z-target");
        let locks =
            acquire_snapshot_create_generation_locks(&target, Some(&parent), ParentLock::Shared)
                .await
                .unwrap();
        assert!(!locks.parent_is_exclusive());

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let contender_parent = parent.clone();
        let contender = tokio::spawn(async move {
            started_tx.send(()).unwrap();
            acquire_snapshot_dir_lock(&contender_parent, true)
                .await
                .unwrap()
        });
        started_rx.await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(
            !contender.is_finished(),
            "an exclusive parent replacement must wait for the create's shared pin"
        );

        drop(locks);
        let contender_lock = tokio::time::timeout(std::time::Duration::from_secs(1), contender)
            .await
            .expect("parent replacement did not acquire the released generation lock")
            .unwrap();
        drop(contender_lock);

        // A target that is also its own parent uses one exclusive lock rather than
        // attempting a second flock on the same inode.
        let self_parent = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            acquire_snapshot_create_generation_locks(&target, Some(&target), ParentLock::Shared),
        )
        .await
        .expect("target==parent lock acquisition self-deadlocked")
        .unwrap();
        assert!(self_parent.parent_is_exclusive());
        drop(self_parent);
    }

    /// A create that can do without changing the parent takes it exclusively when nobody has it,
    /// and does not wait for a `snapshot serve`, which holds it for as long as it runs.
    #[tokio::test]
    async fn a_parent_that_a_serve_holds_is_not_waited_for() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (parent, target) = (tmp.path().join("a-parent"), tmp.path().join("z-target"));
        let take = || {
            acquire_snapshot_create_generation_locks(
                &target,
                Some(&parent),
                ParentLock::ExclusiveIfFree,
            )
        };
        let locks = take().await.unwrap();
        assert!(locks.parent_is_exclusive());
        let other = open_lock_file(&snapshot_sibling(&parent, "lock")).unwrap();
        assert!(other.try_lock_shared().is_err(), "the parent is not held");
        drop(locks);

        let serve = acquire_snapshot_dir_lock(&parent, false).await.unwrap();
        let locks = tokio::time::timeout(std::time::Duration::from_secs(120), take())
            .await
            .expect("the create waited for the serve")
            .unwrap();
        assert!(!locks.parent_is_exclusive());
        drop(serve);
    }

    #[test]
    fn snapshot_vm_identity_revalidation_fails_closed() {
        let pid = std::process::id();
        let start = crate::utils::process_start_time(pid).unwrap();
        let mut expected = make_vm_state("vm-original", None);
        expected.pid = Some(pid);
        expected.pid_start_time = Some(start);

        let current = expected.clone();
        validate_snapshot_vm_identity(&expected, &current).unwrap();

        let mut replacement = current.clone();
        replacement.vm_id = "vm-replacement".to_string();
        assert!(validate_snapshot_vm_identity(&expected, &replacement).is_err());

        let mut changed_process = current.clone();
        changed_process.pid_start_time = Some(start + 1);
        assert!(validate_snapshot_vm_identity(&expected, &changed_process).is_err());

        let mut missing_identity = current.clone();
        missing_identity.pid_start_time = None;
        assert!(validate_snapshot_vm_identity(&expected, &missing_identity).is_err());

        let mut reused = current.clone();
        reused.pid_start_time = Some(start + 1);
        assert!(validate_snapshot_vm_identity(&reused, &reused).is_err());
    }

    /// The state `snapshot run` leaves on disk for a clone of `base` before the guest has
    /// acknowledged its restore.
    fn restoring_clone(vm_id: &str) -> VmState {
        let mut state = make_vm_state(vm_id, Some("vm-source"));
        state.name = Some(format!("{vm_id}-name"));
        state.pid = Some(4242);
        state.status = crate::state::VmStatus::Running;
        state.config.snapshot_name = Some("base".to_string());
        state.config.process_type = Some(crate::state::ProcessType::Clone);
        state
    }

    /// [`restoring_clone`] owned by this test process, saved.
    async fn saved_restoring_clone(manager: &crate::state::StateManager, vm_id: &str) -> VmState {
        let pid = std::process::id();
        let mut clone = restoring_clone(vm_id);
        clone.pid = Some(pid);
        clone.pid_start_time = crate::utils::process_start_time(pid);
        manager.save_state(&clone).await.unwrap();
        clone
    }

    /// `snapshot create` refuses a VM that was restored from a snapshot until the process
    /// that owns it has recorded the guest's acknowledgement, and takes a VM that was booted
    /// as it always did (issue 2138). Each state is one an owner leaves on disk. `snapshot
    /// run` saves a clone's state before it resumes the guest and records the acknowledgement
    /// when it has it. A restore that failed is marked failed and never acknowledged, and a
    /// prepare's restore is never recorded either.
    ///
    /// RED BEFORE THE FIX: nothing read the restore's state. With the check admitting every
    /// state, as `snapshot create` did, the restoring, failed and served cases are admitted.
    #[test]
    fn a_snapshot_is_refused_until_the_restore_is_acknowledged() {
        let restoring = restoring_clone("vm-clone");
        let refusal = ensure_restore_acknowledged(&restoring)
            .expect_err("a clone whose restore is not acknowledged was admitted")
            .to_string();
        for part in [
            "VM 'vm-clone-name'",
            "fcvm process 4242",
            "restored from snapshot 'base'",
            "has not been acknowledged",
            "`fcvm ls --json --pid 4242` shows \"restore_acknowledged\": true once it has",
            "--await-restore",
        ] {
            assert!(refusal.contains(part), "no {part:?} in: {refusal}");
        }
        // The refusal says what the state says, and nothing of the guest's gate, which the
        // guest may have opened already.
        assert!(!refusal.contains("gate"), "{refusal}");

        // A restore that failed, as `snapshot run` records it before it tears the VM down:
        // before its acknowledgement, and after it (the owner's port check, a memory
        // server that died), when the state still says acknowledged or even published.
        let mut failed = restoring.clone();
        failed.status = crate::state::VmStatus::Failed;
        failed.health_status = crate::state::HealthStatus::Unhealthy;
        for (acknowledged, published) in [(false, false), (true, false), (true, true)] {
            failed.restore_acknowledged = acknowledged;
            failed.lifecycle_ready = published;
            let refusal = ensure_restore_acknowledged(&failed)
                .expect_err("a clone whose restore failed was admitted")
                .to_string();
            assert!(
                refusal.contains("VM 'vm-clone-name'") && refusal.contains("its restore failed"),
                "{refusal}"
            );
        }
        // A booted VM that its owner marked failed is not this check's business.
        let mut failed_boot = make_vm_state("vm-failed-boot", None);
        failed_boot.status = crate::state::VmStatus::Failed;
        ensure_restore_acknowledged(&failed_boot).unwrap();

        // A clone served by a memory server is a restore like one from the snapshot's files.
        let mut served = restoring.clone();
        served.config.serve_pid = Some(77);
        assert!(ensure_restore_acknowledged(&served).is_err());

        // A state with neither a name nor a process still says which VM and how to look.
        let mut anonymous = restoring.clone();
        anonymous.name = None;
        anonymous.pid = None;
        anonymous.config.snapshot_name = None;
        let refusal = ensure_restore_acknowledged(&anonymous)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("VM 'vm-clone'") && refusal.contains("`fcvm ls --json`"),
            "{refusal}"
        );

        let mut acknowledged = restoring.clone();
        acknowledged.restore_acknowledged = true;
        ensure_restore_acknowledged(&acknowledged)
            .expect("a clone whose restore was acknowledged was refused");

        // A state from before the acknowledgement was recorded: its owner published the
        // lifecycle, which it does only after the acknowledgement.
        let mut published = restoring.clone();
        published.lifecycle_ready = true;
        ensure_restore_acknowledged(&published)
            .expect("a published clone of an fcvm from before the field was refused");

        // A VM that was booted, during its setup and after: unchanged.
        let mut booted = make_vm_state("vm-booted", None);
        assert_eq!(
            booted.config.process_type,
            Some(crate::state::ProcessType::Vm)
        );
        ensure_restore_acknowledged(&booted).expect("a booted VM in setup was refused");
        booted.lifecycle_ready = true;
        ensure_restore_acknowledged(&booted).expect("a booted VM was refused");
    }

    /// The acknowledgement that admits a snapshot is the owner's one locked write: a create
    /// that reads the clone's state before it refuses, and one that reads it after is
    /// admitted. A state that has passed to another process is not marked.
    #[tokio::test]
    async fn the_owners_record_of_the_acknowledgement_is_what_admits_a_snapshot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let manager = crate::state::StateManager::new(tmp.path().to_path_buf());
        manager.init().await.unwrap();
        let pid = std::process::id();

        let mut clone = saved_restoring_clone(&manager, "vm-admit").await;
        let on_disk = manager.load_state_by_pid(pid).await.unwrap();
        assert!(ensure_restore_acknowledged(&on_disk).is_err());

        publish_restore_acknowledged(&manager, &mut clone)
            .await
            .unwrap();
        assert!(clone.restore_acknowledged);
        let on_disk = manager.load_state_by_pid(pid).await.unwrap();
        assert!(on_disk.restore_acknowledged && !on_disk.lifecycle_ready);
        validate_snapshot_vm_identity(&clone, &on_disk).unwrap();
        ensure_restore_acknowledged(&on_disk).unwrap();

        let mut stale = saved_restoring_clone(&manager, "vm-admit-stale").await;
        stale.pid_start_time = stale.pid_start_time.map(|start| start + 1);
        assert!(publish_restore_acknowledged(&manager, &mut stale)
            .await
            .is_err());
        assert!(
            !manager
                .load_state("vm-admit-stale")
                .await
                .unwrap()
                .restore_acknowledged,
            "a stale process identity recorded an acknowledgement"
        );
    }

    /// Why `snapshot create` needs no lock against a restore: a state that reads
    /// acknowledged never reads restoring again, whatever writes the state afterwards. The
    /// owner saving a copy of the state it made before the acknowledgement, a health update,
    /// a later publication and a closure that clears the flag outright all leave it set, and
    /// a save does the same for `lifecycle_ready`. Another process's state under the same
    /// VM id starts unacknowledged.
    ///
    /// RED BEFORE THE FIX: `save_state` wrote the copy it was given, so the stale copy
    /// cleared both flags, and `update_state` wrote what the closure left.
    #[tokio::test]
    async fn an_acknowledged_restore_is_never_taken_back_by_a_later_write() {
        let tmp = tempfile::TempDir::new().unwrap();
        let manager = crate::state::StateManager::new(tmp.path().to_path_buf());
        manager.init().await.unwrap();
        let vm_id = "vm-sticky";
        let mut clone = saved_restoring_clone(&manager, vm_id).await;
        let before = clone.clone();

        publish_restore_acknowledged(&manager, &mut clone)
            .await
            .unwrap();
        publish_lifecycle_ready(&manager, &mut clone).await.unwrap();

        // A save of the copy made before either was written.
        manager.save_state(&before).await.unwrap();
        let on_disk = manager.load_state(vm_id).await.unwrap();
        assert!(
            on_disk.restore_acknowledged && on_disk.lifecycle_ready,
            "a save of a stale copy took the publication back"
        );

        // The writers that follow an acknowledgement in a clone's life.
        manager
            .update_health_status(vm_id, crate::state::HealthStatus::Healthy, None)
            .await
            .unwrap();
        manager.bump_vsock_epoch(vm_id).await.unwrap();
        record_restore_failed(&manager, vm_id).await;
        assert!(
            manager
                .load_state(vm_id)
                .await
                .unwrap()
                .restore_acknowledged
        );

        // Another save of that copy, which has the epoch of before the snapshot.
        manager.save_state(&before).await.unwrap();
        assert_eq!(
            manager.load_state(vm_id).await.unwrap().vsock_epoch,
            1,
            "a save of a stale copy took a snapshot's mark back"
        );

        // A closure that clears it.
        manager
            .update_state(vm_id, |state| state.restore_acknowledged = false)
            .await
            .unwrap();
        assert!(
            manager
                .load_state(vm_id)
                .await
                .unwrap()
                .restore_acknowledged,
            "an update took the acknowledgement back"
        );

        // An update that hands the state to another process does not hand it the flag.
        let start = clone.pid_start_time.unwrap();
        manager
            .update_state(vm_id, move |state| {
                state.pid_start_time = Some(start + 1);
                state.restore_acknowledged = false;
            })
            .await
            .unwrap();
        assert!(
            !manager
                .load_state(vm_id)
                .await
                .unwrap()
                .restore_acknowledged,
            "an update kept the acknowledgement for another process's state"
        );

        // Nor is a state with no start time on record this restore's: a PID alone does not
        // say which process. A file left by a process that is gone, then a save for the
        // same PID.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let gone = child.id();
        child.wait().unwrap();
        let mut left = restoring_clone("vm-sticky-gone");
        left.pid = Some(gone);
        left.pid_start_time = None;
        left.restore_acknowledged = true;
        left.lifecycle_ready = true;
        // Written where `save_state` reads the state it replaces, or the save below would
        // find nothing to inherit from and prove nothing.
        let left_file = manager.state_file("vm-sticky-gone");
        std::fs::create_dir_all(left_file.parent().unwrap()).unwrap();
        std::fs::write(&left_file, serde_json::to_string(&left).unwrap()).unwrap();
        left.restore_acknowledged = false;
        left.lifecycle_ready = false;
        manager.save_state(&left).await.unwrap();
        let on_disk = manager.load_state("vm-sticky-gone").await.unwrap();
        assert!(
            !on_disk.restore_acknowledged && !on_disk.lifecycle_ready,
            "a state with no start time inherited another's publication"
        );
    }

    /// A create asked for when a clone's restored record appears waits for the clone's
    /// owner, which holds the per-VM snapshot lock until it has published the clone, and
    /// gives up with an error that says so when the owner does not publish within the
    /// limit. Behind any other holder of the lock it waits as long as that takes.
    ///
    /// RED BEFORE THE FIX: the create took the lock with no regard to who held it and no
    /// bound, so behind an owner that never published it waited for ever.
    #[tokio::test]
    async fn a_create_waits_for_the_owners_publication_and_no_longer_than_its_limit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let manager = crate::state::StateManager::new(tmp.path().join("state"));
        manager.init().await.unwrap();
        let runtime = tmp.path().join("vm-held");
        std::fs::create_dir_all(&runtime).unwrap();
        let vm_id = "vm-held";
        let limit = std::time::Duration::from_secs(1);

        // The owner: acknowledged, holding the lock, not yet published.
        let mut clone = saved_restoring_clone(&manager, vm_id).await;
        let held = acquire_vm_snapshot_lock(&runtime).await.unwrap();
        publish_restore_acknowledged(&manager, &mut clone)
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let gave_up = tokio::time::timeout(
            limit * 10,
            acquire_vm_snapshot_lock_for_create(&runtime, &manager, vm_id, limit),
        )
        .await
        .expect("a create waited behind an owner that had not published, past its limit")
        .expect_err("a create got the lock its clone's owner holds")
        .to_string();
        assert!(started.elapsed() >= limit);
        assert!(
            gave_up.contains("has not finished its own checks")
                && gave_up.contains("vm-held-name")
                && gave_up.contains("\"lifecycle_ready\": true"),
            "{gave_up}"
        );

        // Published while the create waits: it gets the lock when the owner lets go.
        let waiting = acquire_vm_snapshot_lock_for_create(&runtime, &manager, vm_id, limit);
        let owner = async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            publish_lifecycle_ready(&manager, &mut clone).await.unwrap();
            drop(held);
        };
        let (got, ()) = tokio::join!(waiting, owner);
        let got = got.expect("a create did not get the lock its clone's owner gave back");

        // Behind another holder (here the lock just taken) there is no limit to run into:
        // the VM is published, so the wait is the ordinary one.
        let waiting = acquire_vm_snapshot_lock_for_create(&runtime, &manager, vm_id, limit);
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(limit * 3, &mut waiting).await.is_err(),
            "a create gave up, or got a lock that was held"
        );
        drop(got);
        tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
            .await
            .expect("the lock was free and the create did not get it")
            .unwrap();
    }

    /// `--await-restore` waits for the owner's record of the acknowledgement and no longer:
    /// it returns the acknowledged state once the owner has written it, and gives the
    /// refusal at the deadline, or at once when the restore is recorded as failed, the owner
    /// has exited or the state is gone. Without the flag an unacknowledged clone is refused
    /// at once.
    #[tokio::test]
    async fn awaiting_a_restore_ends_at_its_acknowledgement_its_failure_or_the_deadline() {
        let tmp = tempfile::TempDir::new().unwrap();
        let manager = crate::state::StateManager::new(tmp.path().to_path_buf());
        manager.init().await.unwrap();
        let long = std::time::Duration::from_secs(60);
        // With no poll to fall back on, a wait ends before its deadline only when the watch
        // on the state file wakes it.
        let never = std::time::Duration::from_secs(3600);
        // A host that cannot give a watch fails here, at once, and not at the end of a
        // wait that nothing wakes.
        drop(
            manager
                .watch_state("vm-await-probe")
                .expect("this test needs an inotify watch on the state directory"),
        );
        let ended_early = |started: std::time::Instant| {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(20),
                "the wait ran to its deadline"
            );
        };

        // No wait: refused at once, with the plain refusal.
        let clone = saved_restoring_clone(&manager, "vm-await-none").await;
        let refusal = await_restore_acknowledged(&manager, clone, std::time::Duration::ZERO)
            .await
            .unwrap_err();
        assert!(
            refusal.to_string().starts_with("cannot snapshot VM"),
            "{refusal:#}"
        );

        // Acknowledged while the create waits: the acknowledged state comes back, woken by
        // the owner's write. Another VM's write in between wakes nothing.
        let mut clone = saved_restoring_clone(&manager, "vm-await-acknowledged").await;
        let started = std::time::Instant::now();
        let waited = await_restore_acknowledged_polling(&manager, clone.clone(), long, never);
        let written = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            saved_restoring_clone(&manager, "vm-await-bystander").await;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            publish_restore_acknowledged(&manager, &mut clone)
                .await
                .unwrap();
        };
        let (admitted, ()) = tokio::join!(waited, written);
        assert!(admitted.unwrap().restore_acknowledged);
        ended_early(started);

        // Recorded as failed while the create waits.
        saved_restoring_clone(&manager, "vm-await-failed").await;
        let clone = manager.load_state("vm-await-failed").await.unwrap();
        let started = std::time::Instant::now();
        let waited = await_restore_acknowledged_polling(&manager, clone, long, never);
        let failed = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            record_restore_failed(&manager, "vm-await-failed").await;
        };
        let (refused, ()) = tokio::join!(waited, failed);
        let refusal = format!("{:#}", refused.unwrap_err());
        assert!(refusal.contains("restore failed"), "{refusal}");
        ended_early(started);

        // The state removed while the create waits, as the owner's teardown does.
        let clone = saved_restoring_clone(&manager, "vm-await-gone").await;
        let started = std::time::Instant::now();
        let waited = await_restore_acknowledged_polling(&manager, clone, long, never);
        let removed = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            manager.delete_state("vm-await-gone").await.unwrap();
        };
        let (refused, ()) = tokio::join!(waited, removed);
        let refusal = format!("{:#}", refused.unwrap_err());
        assert!(refusal.contains("state is gone"), "{refusal}");
        ended_early(started);

        // An owner that has exited: nothing will ever acknowledge.
        let mut orphan = restoring_clone("vm-await-orphan");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        orphan.pid = Some(child.id());
        child.wait().unwrap();
        manager.save_state(&orphan).await.unwrap();
        let started = std::time::Instant::now();
        let refusal = format!(
            "{:#}",
            await_restore_acknowledged(&manager, orphan, long)
                .await
                .unwrap_err()
        );
        assert!(refusal.contains("has exited"), "{refusal}");
        ended_early(started);

        // Never acknowledged: refused at the deadline, which the refusal names.
        let clone = saved_restoring_clone(&manager, "vm-await-deadline").await;
        let started = std::time::Instant::now();
        let refusal = format!(
            "{:#}",
            await_restore_acknowledged(&manager, clone, std::time::Duration::from_secs(1))
                .await
                .unwrap_err()
        );
        assert!(started.elapsed() >= std::time::Duration::from_secs(1));
        assert!(
            refusal.contains("within the 1 s of --await-restore")
                && refusal.contains("cannot snapshot VM"),
            "{refusal}"
        );

        // A booted VM is never waited for.
        let mut booted = make_vm_state("vm-await-booted", None);
        booted.pid = Some(std::process::id());
        let started = std::time::Instant::now();
        await_restore_acknowledged(&manager, booted, long)
            .await
            .unwrap();
        ended_early(started);
    }

    #[tokio::test]
    async fn lifecycle_ready_publication_is_atomic_and_identity_guarded() {
        let tmp = tempfile::TempDir::new().unwrap();
        let manager = crate::state::StateManager::new(tmp.path().to_path_buf());
        manager.init().await.unwrap();

        let pid = std::process::id();
        let start = crate::utils::process_start_time(pid).unwrap();
        let mut state = make_vm_state("vm-ready", None);
        state.pid = Some(pid);
        state.pid_start_time = Some(start);
        manager.save_state(&state).await.unwrap();

        publish_lifecycle_ready(&manager, &mut state).await.unwrap();
        assert!(state.lifecycle_ready);
        assert!(
            manager
                .load_state("vm-ready")
                .await
                .unwrap()
                .lifecycle_ready
        );

        manager
            .update_state("vm-ready", |persisted| persisted.lifecycle_ready = false)
            .await
            .unwrap();
        let mut stale = state.clone();
        stale.lifecycle_ready = false;
        stale.pid_start_time = Some(start + 1);
        assert!(publish_lifecycle_ready(&manager, &mut stale).await.is_err());
        assert!(
            !manager
                .load_state("vm-ready")
                .await
                .unwrap()
                .lifecycle_ready,
            "a stale process identity must not publish readiness"
        );
    }

    /// A shutdown request reaches every gate of the process: one registered
    /// before it is cancelled by it, and one created after it is created
    /// cancelled. A gate that already claimed publication keeps it; its token
    /// is still cancelled, which is how a published VM learns to stop.
    #[test]
    fn a_shutdown_request_cancels_gates_created_before_and_after_it() {
        let registry = ShutdownRegistry::new();
        let earlier = registry.gate();
        let published = registry.gate();
        assert_eq!(
            published.claim_terminal_publication().unwrap(),
            LifecycleReadyOutcome::Published
        );
        drop(registry.gate());
        assert!(!earlier.cancellation_token().is_cancelled());

        registry.request_shutdown();
        let later = registry.gate();

        for (name, gate) in [("earlier", &earlier), ("later", &later)] {
            assert!(gate.cancellation_token().is_cancelled(), "{name}");
            assert_eq!(
                gate.claim_terminal_publication().unwrap(),
                LifecycleReadyOutcome::Cancelled,
                "{name}"
            );
        }
        assert!(published.cancellation_token().is_cancelled());
        assert_eq!(
            published.claim_terminal_publication().unwrap(),
            LifecycleReadyOutcome::Published
        );
    }

    #[tokio::test]
    async fn cancellation_between_precheck_and_ready_claim_prevents_publication() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let manager = crate::state::StateManager::new(state_dir.clone());
        manager.init().await.unwrap();

        let pid = std::process::id();
        let start = crate::utils::process_start_time(pid).unwrap();
        let mut state = make_vm_state("vm-ready-cancelled", None);
        state.pid = Some(pid);
        state.pid_start_time = Some(start);
        manager.save_state(&state).await.unwrap();

        let gate = LifecycleReadyGate::new();
        let publisher_gate = gate.clone();
        let publisher_cancel = gate.cancellation_token();
        let (checked_tx, checked_rx) = tokio::sync::oneshot::channel();
        let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
        let publisher = tokio::spawn(async move {
            // Reproduce the old call-site interleave exactly: setup observes no
            // cancellation, then the signal handler wins before the async save.
            assert!(!publisher_cancel.is_cancelled());
            checked_tx.send(()).unwrap();
            continue_rx.await.unwrap();

            let manager = crate::state::StateManager::new(state_dir);
            let outcome = publisher_gate.publish(&manager, &mut state).await.unwrap();
            (outcome, state)
        });

        checked_rx.await.unwrap();
        gate.cancel();
        continue_tx.send(()).unwrap();

        let (outcome, state) = publisher.await.unwrap();
        assert_eq!(outcome, LifecycleReadyOutcome::Cancelled);
        assert!(!state.lifecycle_ready);
        assert!(gate.cancellation_token().is_cancelled());
        assert!(
            !manager
                .load_state("vm-ready-cancelled")
                .await
                .unwrap()
                .lifecycle_ready,
            "cancellation that wins the lifecycle gate must leave persisted readiness false"
        );
    }

    /// What a pool key holds of the holder's id maps changes with every input that decides
    /// them: the ids, the sudo invoker, and each subordinate id file.
    #[test]
    fn the_holders_id_inputs_follow_the_subordinate_id_files() {
        let grants = b"root:100000:65536\n";
        let other = b"someone:100000:65536\n";
        let base = holder_id_inputs_of(0, 0, &[(1000, 1000)], Some(grants), Some(grants));
        assert_eq!(
            base,
            holder_id_inputs_of(0, 0, &[(1000, 1000)], Some(grants), Some(grants))
        );
        for changed in [
            holder_id_inputs_of(0, 0, &[(1000, 1000)], Some(other), Some(grants)),
            holder_id_inputs_of(0, 0, &[(1000, 1000)], Some(grants), Some(other)),
            holder_id_inputs_of(0, 0, &[(1000, 1000)], None, Some(grants)),
            holder_id_inputs_of(0, 0, &[(1001, 1000)], Some(grants), Some(grants)),
            holder_id_inputs_of(0, 0, &[], Some(grants), Some(grants)),
            holder_id_inputs_of(1000, 1000, &[], Some(grants), Some(grants)),
        ] {
            assert_ne!(base, changed);
        }
    }

    /// A root run without sudo maps the data directory's owner, so the pool key changes with
    /// that owner: a pooled holder that maps an old owner must not serve a clone whose runtime
    /// directory belongs to a new one (it binds with EACCES). RED BEFORE THE FIX
    /// (PRRT_kwDOQSXJos69GTo4): the key held the sudo invoker only, and both owners matched.
    #[test]
    fn the_holders_id_inputs_follow_the_store_owner_a_root_run_maps() {
        let grants = b"root:100000:65536\n";
        let key = |invoker, owner| {
            holder_id_inputs_of(
                0,
                0,
                &namespace_users(0, invoker, Some(owner)),
                Some(grants),
                Some(grants),
            )
        };
        assert_ne!(key(None, (1000, 1000)), key(None, (1001, 1001)));
        assert_eq!(key(None, (1000, 1000)), key(None, (1000, 1000)));
        // With a sudo invoker the owner is mapped too, so the key follows it as well.
        assert_ne!(
            key(Some((1002, 1002)), (1000, 1000)),
            key(Some((1002, 1002)), (1001, 1001))
        );
        // The pmem store's owner rule reads the same list (RunIds::of_run).
        let pmem = include_str!("../storage/pmem_store.rs");
        let of_run = &pmem[pmem.find("pub(crate) fn of_run(").unwrap()..];
        let of_run = &of_run[..of_run.find("\n    }\n").unwrap()];
        assert!(
            of_run.contains("crate::commands::common::mapped_users(own.0)"),
            "RunIds::of_run must read the holder's mapped users:\n{of_run}"
        );
        let source = include_str!("common.rs");
        let body = &source[source
            .find("pub(crate) fn holder_id_inputs() -> String {")
            .unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(
            body.contains("mapped_users(uid)"),
            "the pool key must read the user the holder maps: {body}"
        );
    }

    /// A restore works out its mount redirects before it starts a namespace holder, and a
    /// failure after the holder starts kills it. RED BEFORE THE FIX
    /// (PRRT_kwDOQSXJos69GTpD): an unpooled rootless restore whose snapshot it could not
    /// redirect returned with `?` after spawning its holder, and the holder lived until fcvm
    /// exited; the backing directory's creation had the same gap.
    #[test]
    fn a_restore_refuses_a_snapshot_it_cannot_redirect_before_it_starts_a_holder() {
        let source = include_str!("common.rs");
        let code = &source[..source.find(concat!("#[cfg", "(test)]\nmod tests")).unwrap()];
        let body = &code[code.find("async fn prepare_clone_substrate(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let pairs = body.find("clone_redirect_pairs(").unwrap();
        let holder = body.find("spawn_namespace_holder()").unwrap();
        assert!(
            pairs < holder,
            "the redirect pairs are worked out after a holder starts"
        );
        let backing = &body[body
            .find("creating disks backing dir inside the vsock target")
            .unwrap()..];
        assert!(
            backing[..backing.find("return Err(").unwrap()]
                .contains("cleanup_failed_clone_holder("),
            "a failed backing directory returns without killing the holder"
        );
    }

    /// Root maps the sudo invoker and the data directory's owner beside itself, the owner only
    /// when it is not root and not the invoker; anyone else maps nobody beside itself. RED
    /// BEFORE THE FIX (CodeRabbit on #2258, src/commands/common.rs:390): a sudo run by one user
    /// for a store another user owns mapped only the invoker, and the VMM could not enter the
    /// owner's 0700 runtime base.
    #[test]
    fn root_maps_the_sudo_invoker_and_the_stores_owner() {
        assert_eq!(
            namespace_users(0, Some((1000, 1000)), Some((1001, 1001))),
            [(1000, 1000), (1001, 1001)]
        );
        assert_eq!(
            namespace_users(0, Some((1000, 1000)), Some((1000, 1000))),
            [(1000, 1000)]
        );
        assert_eq!(namespace_users(0, None, Some((1001, 1002))), [(1001, 1002)]);
        assert_eq!(
            namespace_users(0, Some((1000, 1000)), Some((0, 0))),
            [(1000, 1000)]
        );
        assert_eq!(namespace_users(0, None, None), []);
        assert!(namespace_users(1000, None, Some((1000, 1000))).is_empty());
        assert!(namespace_users(1000, Some((1001, 1001)), None).is_empty());
        // Both get a line of the map, the invoker at 65536 and the owner at 65537.
        let line = |inside, outside| IdMapLine {
            inside,
            outside,
            count: 1,
        };
        assert_eq!(
            holder_id_map(0, false, &[1000, 1001]),
            [line(0, 0), line(65536, 1000), line(65537, 1001)]
        );
    }

    /// The holder namespace's id maps: unchanged without a sudo invoker, and with one, the
    /// invoker's id at 65536 in both layouts unless a line already maps it.
    #[test]
    fn holder_id_maps_add_the_sudo_invoker_outside_both_layouts() {
        let line = |inside, outside, count| IdMapLine {
            inside,
            outside,
            count,
        };
        // A rootless run: no invoker.
        assert_eq!(
            holder_id_map(1000, true, &[]),
            [line(0, 1000, 1), line(1, 100000, 65535)]
        );
        assert_eq!(holder_id_map(1000, false, &[]), [line(0, 1000, 1)]);
        // A root run started with sudo by uid 2000.
        assert_eq!(
            holder_id_map(0, true, &[2000]),
            [line(0, 0, 1), line(1, 100000, 65535), line(65536, 2000, 1)]
        );
        let single = holder_id_map(0, false, &[2000]);
        assert_eq!(single, [line(0, 0, 1), line(65536, 2000, 1)]);
        assert_eq!(id_map_text(&single), "0 0 1\n65536 2000 1\n");
        assert_eq!(id_map_args(&single), ["0", "0", "1", "65536", "2000", "1"]);
        // An invoker a line already maps gets no second line: the kernel refuses a map
        // whose host ranges overlap.
        assert_eq!(holder_id_map(0, false, &[0]), [line(0, 0, 1)]);
        assert_eq!(
            holder_id_map(0, true, &[100500]),
            [line(0, 0, 1), line(1, 100000, 65535)]
        );
        assert_eq!(
            holder_id_map(0, false, &[100500]),
            [line(0, 0, 1), line(65536, 100500, 1)]
        );
    }

    /// The pmem store uses an entry of an owner other than the run's own uid only when the
    /// entry's uid is in the holder's uid map and its gid in its gid map, in either layout, so
    /// the store's rule and the maps cannot drift apart. The uids tried are the run's, the
    /// invoker's and one neither maps, and the gids the same; entries only ever belong to the
    /// first two.
    #[test]
    fn the_pmem_store_owner_rule_matches_the_holder_maps() {
        use crate::storage::pmem_store::entry_owner_is_mapped;
        let maps = |lines: &[IdMapLine], id: u32| {
            lines.iter().any(|line| {
                (u64::from(line.outside)..u64::from(line.outside) + u64::from(line.count))
                    .contains(&u64::from(id))
            })
        };
        const UNMAPPED: u32 = 3000;
        type Ids = (u32, u32);
        let cases: [(Ids, &[Ids]); 5] = [
            ((1000, 1000), &[]),
            ((0, 0), &[]),
            ((0, 0), &[(1000, 1001)]),
            ((0, 0), &[(100500, 100501)]),
            ((0, 0), &[(1000, 1001), (2000, 2001)]),
        ];
        for (own, mapped) in cases {
            let others_uids: Vec<u32> = mapped.iter().map(|(uid, _)| *uid).collect();
            let others_gids: Vec<u32> = mapped.iter().map(|(_, gid)| *gid).collect();
            let uids: Vec<u32> = [own.0, UNMAPPED]
                .into_iter()
                .chain(others_uids.clone())
                .collect();
            let gids: Vec<u32> = [own.1, UNMAPPED]
                .into_iter()
                .chain(others_gids.clone())
                .collect();
            for extended in [false, true] {
                let uid_map = holder_id_map(own.0, extended, &others_uids);
                let gid_map = holder_id_map(own.1, extended, &others_gids);
                for &uid in &uids {
                    for &gid in &gids {
                        let in_maps = maps(&uid_map, uid) && maps(&gid_map, gid);
                        assert_eq!(
                            entry_owner_is_mapped((uid, gid), own, mapped),
                            uid == own.0 || in_maps,
                            "own {own:?}, mapped {mapped:?}, extended {extended}: an entry of \
                             uid {uid}, gid {gid}"
                        );
                    }
                }
            }
        }
    }

    /// /etc/subuid on a host that gives 100000-165535 to another user and nothing to root.
    const SUBUID_WITHOUT_ROOT: &str = "alice:100000:65536\nbob:165536:65536\n";
    /// What root writes to a map with the sudo invoker 2000, in each layout.
    const EXTENDED_WITH_INVOKER: &str = "0 0 1\n1 100000 65535\n65536 2000 1\n";
    const SINGLE_WITH_INVOKER: &str = "0 0 1\n65536 2000 1\n";

    /// Root's writes to one map with the sudo invoker 2000, given the subordinate id file's
    /// text, through a writer that refuses the first write with `refuse` when it is set.
    /// Returns the outcome and every text the writer was given.
    fn root_id_map_writes(
        subordinate_file: Option<&str>,
        refuse: Option<i32>,
    ) -> (Result<InvokerIdMap, Option<i32>>, Vec<String>) {
        let mut writes = Vec::new();
        let result = write_id_map_with_invoker(0, &[2000], subordinate_file, |text| {
            writes.push(text.to_string());
            match refuse {
                Some(errno) if writes.len() == 1 => Err(std::io::Error::from_raw_os_error(errno)),
                _ => Ok(()),
            }
        });
        (result.map_err(|error| error.raw_os_error()), writes)
    }

    /// Only an entry for root, named `root` or `0`, that covers 100000-165534 on its own
    /// grants the extended layout's host range.
    #[test]
    fn subordinate_range_is_granted_only_by_a_root_entry_covering_it() {
        let cases = [
            ("root entry covering the range", "root:100000:65536\n", true),
            ("root entry of exactly the range", "root:100000:65535", true),
            ("root entry starting earlier", "root:1:200000\n", true),
            ("uid form 0:", "0:100000:65536\n", true),
            (
                "root entry after another user's",
                "alice:200000:65536\nroot:100000:65536\n",
                true,
            ),
            (
                "comments and blank lines",
                "# subordinate ids\n\nroot:100000:65536\n\n# end\n",
                true,
            ),
            ("root entry covering only part", "root:100000:1000\n", false),
            ("root entry starting inside", "root:100001:65536\n", false),
            (
                "two root entries covering it together",
                "root:100000:30000\nroot:130000:35535\n",
                false,
            ),
            (
                "another user's entry over the range",
                SUBUID_WITHOUT_ROOT,
                false,
            ),
            ("commented-out root entry", "#root:100000:65536\n", false),
            ("blank lines only", "\n\n", false),
            ("empty file", "", false),
            ("start shadow reads as octal", "root:0100000:65536\n", false),
            (
                "line ending in a carriage return",
                "root:100000:65536\r\n",
                false,
            ),
            ("a fourth field", "root:100000:65536:1\n", false),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter(|(_, text, granted)| subordinate_range_granted_to_root(text) != *granted)
            .map(|(name, _, granted)| format!("{name}: expected {granted}"))
            .collect();
        assert!(wrong.is_empty(), "wrong grant decisions: {wrong:#?}");
    }

    /// Root writes a map with the sudo invoker in the extended layout when the file grants
    /// root the range, and in the single layout only after the kernel refuses the extended
    /// one with EPERM; any other error is returned without a second write.
    #[test]
    fn root_writes_the_extended_map_and_falls_back_only_on_eperm() {
        let granted = Some("root:100000:65536\n");
        let extended = EXTENDED_WITH_INVOKER.to_string();
        let single = SINGLE_WITH_INVOKER.to_string();
        assert_eq!(
            root_id_map_writes(granted, None),
            (Ok(InvokerIdMap::Extended), vec![extended.clone()])
        );
        assert_eq!(
            root_id_map_writes(granted, Some(libc::EPERM)),
            (Ok(InvokerIdMap::Refused), vec![extended.clone(), single])
        );
        assert_eq!(
            root_id_map_writes(granted, Some(libc::EACCES)),
            (Err(Some(libc::EACCES)), vec![extended])
        );
    }

    /// A file that does not grant root the range, or one that could not be read, makes the
    /// single layout with the invoker the first and only write, and an error from that write
    /// is returned without another.
    #[test]
    fn root_writes_only_the_single_map_when_the_range_is_not_granted() {
        let single = SINGLE_WITH_INVOKER.to_string();
        for file in [Some(SUBUID_WITHOUT_ROOT), Some("root:100000:1000\n"), None] {
            assert_eq!(
                root_id_map_writes(file, None),
                (Ok(InvokerIdMap::NotGranted), vec![single.clone()]),
                "subordinate file {file:?}"
            );
            assert_eq!(
                root_id_map_writes(file, Some(libc::EPERM)),
                (Err(Some(libc::EPERM)), vec![single.clone()]),
                "subordinate file {file:?}"
            );
        }
    }

    /// A VM started by an fcvm from before the container start notification (#1161) is
    /// not snapshotted: its fc-agent never reports its container's start after a
    /// restore, so its clones would never be healthy. A VM this fcvm started is.
    #[test]
    fn a_vm_whose_fc_agent_does_not_report_its_container_start_is_not_snapshotted() {
        let mut state = make_vm_state("vm-OLD", None);
        state.config.container_start_version = None;
        let error = build_snapshot_config(
            &state,
            "test-key",
            SnapshotType::User,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            None,
        )
        .expect_err("a VM without the container start notification was snapshotted");
        let message = format!("{error:#}");
        assert!(message.contains("vm-OLD"), "{message}");
        assert!(message.contains("restart it with this fcvm"), "{message}");

        let config = build_snapshot_config(
            &make_vm_state("vm-NEW", None),
            "test-key",
            SnapshotType::User,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        assert_eq!(
            config.container_start_version,
            crate::storage::snapshot::SNAPSHOT_CONTAINER_START_VERSION
        );
    }

    /// An fcvm from before --host-loopback-ports drops the limit from every file it rewrites.
    /// It must not make a restorable snapshot of a limited VM, and this fcvm must not take
    /// what such a rewrite left for a VM without a limit. That fcvm refuses to snapshot a VM
    /// whose state has no `container_start_version`, and to load a snapshot whose version is
    /// not 1, so those are what a limited VM's files hold. An unlimited VM's say 1, as before.
    #[test]
    fn a_limit_an_older_fcvm_dropped_is_never_restored_as_no_limit() {
        let build = |state: &VmState| {
            let (snapshot, dir) = (SnapshotType::User, Path::new("/tmp/snap"));
            build_snapshot_config(state, "test-key", snapshot, dir, vec![], vec![], None)
        };
        let parse = |config: &serde_json::Value| {
            let json = serde_json::to_vec(config).unwrap();
            crate::storage::snapshot::parse_snapshot_config("test-key", &json)
        };
        let mut state = make_vm_state("vm-LIM", None);
        let unlimited = serde_json::to_value(&state).unwrap();
        assert_eq!(unlimited["config"]["container_start_version"], 1);
        assert!(unlimited["config"].get("host_loopback_ports").is_none());
        let config = serde_json::to_value(build(&state).unwrap()).unwrap();
        assert!(config["metadata"].get("host_loopback_ports").is_none());
        assert_eq!(config["container_start_version"], 1);
        parse(&config).unwrap();

        for ports in ["", "8080"] {
            let limit = ports.parse().unwrap();
            state.config.limit_host_loopback_ports(Some(limit));
            let mut written = serde_json::to_value(&state).unwrap();
            assert!(written["config"]["container_start_version"].is_null());
            let mut config = serde_json::to_value(build(&state).unwrap()).unwrap();
            assert_eq!(config["container_start_version"], 2);
            assert_eq!(
                parse(&config).unwrap().metadata.host_loopback_ports,
                state.config.host_loopback_ports
            );

            let object = written["config"].as_object_mut().unwrap();
            object.remove("host_loopback_ports").unwrap();
            let rewritten: VmState = serde_json::from_value(written).unwrap();
            let error = build(&rewritten).unwrap_err().to_string();
            assert!(error.contains("--host-loopback-ports"), "{error}");
            let object = config["metadata"].as_object_mut().unwrap();
            object.remove("host_loopback_ports").unwrap();
            let error = parse(&config).unwrap_err().to_string();
            assert!(error.contains("--host-loopback-ports"), "{error}");
        }
    }

    /// The snapshot records what its VM's fc-agent speaks, not what the fcvm that takes the
    /// snapshot does: `snapshot create` can be a newer binary than the VM's own.
    #[test]
    fn a_snapshot_records_the_protocols_of_the_vm_it_was_taken_from() {
        let recorded = |state: &VmState| {
            build_snapshot_config(
                state,
                "test-key",
                SnapshotType::User,
                Path::new("/tmp/snap"),
                vec![],
                vec![],
                None,
            )
            .unwrap()
            .guest_protocols
        };
        let mut state = make_vm_state("vm-1", None);
        assert_eq!(recorded(&state), Some(crate::guest_protocols::ours()));
        let mut older = crate::guest_protocols::ours();
        older.insert("volumes".to_string(), 1);
        for theirs in [Some(older), None] {
            state.config.guest_protocols = theirs.clone();
            assert_eq!(recorded(&state), theirs);
        }
    }

    /// A snapshot of a clone carries the clone's pmem devices, so a clone of that
    /// snapshot attaches the same images and checks them against the same identity.
    #[test]
    fn test_build_snapshot_config_carries_pmem_devices() {
        let mut state = make_vm_state("vm-CCC", Some("vm-AAA"));
        let device = crate::state::types::PmemDevice {
            path: "/mnt/fcvm-btrfs/pmem/0000000000000000000000000000000000000000000000000000000000000000.img"
                .to_string(),
            source: "/images/cache.ext4".to_string(),
            mount_path: "/mnt/cache".to_string(),
            identity: "12:134217728:1700000000.000000000".to_string(),
        };
        state.config.pmem_devices = vec![device.clone()];
        let config = build_snapshot_config(
            &state,
            "test-key",
            SnapshotType::System,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        assert_eq!(config.metadata.pmem_devices, vec![device]);
    }

    #[test]
    fn test_build_snapshot_config_fresh_vm() {
        // Fresh VM: no original_vsock_vm_id → falls back to vm_id
        let state = make_vm_state("vm-AAA", None);
        let config = build_snapshot_config(
            &state,
            "test-key",
            SnapshotType::System,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        assert_eq!(config.vm_id, "vm-AAA");
        assert_eq!(config.original_vsock_vm_id, Some("vm-AAA".to_string()));
        assert_eq!(config.metadata.image, "nginx:alpine");
        assert_eq!(config.metadata.memory_mib, 1024);
        assert_eq!(
            config.metadata.health_check_url,
            Some("http://localhost/".to_string())
        );
    }

    #[test]
    fn test_build_snapshot_config_cache_restored_vm() {
        // Cache-restored VM: original_vsock_vm_id set → preserved in config
        let state = make_vm_state("vm-BBB", Some("vm-AAA"));
        let config = build_snapshot_config(
            &state,
            "test-startup",
            SnapshotType::System,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        assert_eq!(config.vm_id, "vm-BBB");
        // Critical: original_vsock_vm_id must be vm-AAA (the ORIGINAL), not vm-BBB
        assert_eq!(config.original_vsock_vm_id, Some("vm-AAA".to_string()));
    }

    #[test]
    fn snapshot_config_preserves_vmm_source_vsock_path_not_clone_listener() {
        let mut state = make_vm_state("vm-clone", Some("vm-source"));
        state.config.vsock_socket_path = Some(PathBuf::from("/runtime/vm-clone/vsock.sock"));
        state.config.source_vsock_socket_path =
            Some(PathBuf::from("/srv/custom-source/vsock.sock"));

        let config = build_snapshot_config(
            &state,
            "grand-clone-source",
            SnapshotType::User,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        assert_eq!(
            config.source_vsock_socket_path,
            PathBuf::from("/srv/custom-source/vsock.sock")
        );
    }

    #[test]
    fn test_build_snapshot_config_user_snapshot() {
        let state = make_vm_state("vm-CCC", Some("vm-AAA"));
        let config = build_snapshot_config(
            &state,
            "my-snapshot",
            SnapshotType::User,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        assert_eq!(config.vm_id, "vm-CCC");
        assert_eq!(config.original_vsock_vm_id, Some("vm-AAA".to_string()));
        assert!(matches!(config.snapshot_type, SnapshotType::User));
    }

    /// A snapshot records the balloon target of the VM it was taken from. The
    /// cold boots from that snapshot, a disk-only clone and a restored clone's
    /// relaunch after a guest reboot, attach the device from this record. Without
    /// it they came up with no balloon device (#1052).
    #[test]
    fn a_snapshot_records_its_vms_balloon() {
        let mut state = make_vm_state("vm-AAA", None);
        state.config.balloon_mib = Some(512);
        state.config.balloon_free_page_reporting = true;
        let config = build_snapshot_config(
            &state,
            "key",
            SnapshotType::User,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        assert_eq!(config.metadata.balloon_mib, Some(512));
        assert!(
            config.metadata.balloon_free_page_reporting,
            "the snapshot of a VM whose balloon reports free pages records that it does not"
        );
    }

    /// A VM cold-booted with --free-page-reporting whose guest never brought the
    /// balloon up fails its run. The error names the flag and the known causes, and
    /// carries Firecracker's own message. A timeout and a dead VMM are none of those
    /// causes, and are not explained as one.
    #[test]
    fn an_inactive_balloon_is_explained_by_the_flag_and_its_known_causes() {
        let refusal = |status| {
            anyhow::Error::new(crate::firecracker::api::ApiRefusal {
                status,
                reply:
                    r#"{"fault_message":"Balloon update error: Balloon: Device not activated yet."}"#
                        .to_string(),
            })
        };
        let refused = format!(
            "{:#}",
            inactive_balloon_failure(refusal(hyper::StatusCode::BAD_REQUEST))
        );
        for part in [
            "--free-page-reporting",
            "init_on_free",
            "page poisoning",
            "balloon driver",
            "Device not activated yet",
        ] {
            assert!(refused.contains(part), "no `{part}` in: {refused}");
        }
        for other in [
            refusal(hyper::StatusCode::INTERNAL_SERVER_ERROR),
            anyhow::anyhow!("Firecracker API PATCH /balloon timed out after 30s"),
        ] {
            let message = format!("{:#}", inactive_balloon_failure(other));
            assert!(message.contains("--free-page-reporting"), "{message}");
            assert!(!message.contains("init_on_free"), "{message}");
        }
    }

    /// A cache hit sets its run's balloon target on the loaded, paused VM: after
    /// the load, because the device comes back with the saved VM state, and before
    /// the resume, so the guest never runs at the target of the run that made the
    /// snapshot. The restore then reads the device back for the VM's state, after
    /// the target is set, so the record is the device's. No fake VMM can drive the
    /// restore, so the order is pinned by its source.
    /// `test_balloon_target_honored_on_snapshot_cache_hit` is the VM test.
    /// A load of memory that arrives waits for the pages it touches, and the memory server kills
    /// the VMM with the reason once the sender is not there, falls silent or leaves. The load's
    /// own timeout must not end it first, or the error is only that timeout (#2726): the
    /// `snapshot run --memory-from` path asks for this backend, and the load is sent with its
    /// timeout.
    #[test]
    fn a_load_of_arriving_memory_outwaits_its_memory_server() {
        let server = crate::uffd::ArrivingMemory::GIVES_UP_WITHIN;
        let socket_path = PathBuf::from("uffd.sock");
        let arriving = MemoryBackend::Arriving {
            socket_path: socket_path.clone(),
            stop: tokio_util::sync::CancellationToken::new(),
        };
        let arriving = load_timeout(&arriving, false);
        assert!(
            arriving > server,
            "the load gives up after {arriving:?}, the memory server after {server:?}"
        );
        let usual = crate::firecracker::api::DEFAULT_REQUEST_TIMEOUT;
        let prefault = prefault_of(false);
        let within = prefault.within;
        let held = |prefault| MemoryBackend::UffdMinor {
            socket_path: socket_path.clone(),
            prefault,
        };
        assert_eq!(load_timeout(&held(None), false), usual);
        // A Firecracker that takes no list is sent none, and has nothing to do in the time for one.
        let with_list = held(Some(prefault));
        assert_eq!(load_timeout(&with_list, false), usual);
        assert_eq!(load_timeout(&with_list, true), usual + within);
        assert_eq!(
            load_timeout(&MemoryBackend::Uffd { socket_path }, false),
            usual
        );

        let source = include_str!("common.rs");
        let start = source
            .find("pub async fn restore_from_snapshot(")
            .expect("no Firecracker restore");
        let body = &source[start..];
        let timed = body
            .find("client.with_timeout(load_timeout(&restore_config.memory_backend, with_list))")
            .expect("the load is not sent with its timeout");
        let load = body.find(".load_snapshot(").expect("no load");
        assert!(timed < load, "the load is sent before its timeout is set");
        let awaited = body
            .find("until_stopped(load, &restore_config.memory_backend)")
            .expect("the load is not awaited through until_stopped");
        assert!(load < awaited, "the load is awaited before it is made");

        let snapshot = include_str!("snapshot.rs");
        let bound = snapshot
            .find("crate::uffd::ArrivingMemory::bind(")
            .expect("no server of arriving memory");
        let backend = snapshot[bound..]
            .find("MemoryBackend::")
            .map(|at| &snapshot[bound + at..]);
        assert!(
            backend.is_some_and(|rest| rest.starts_with("MemoryBackend::Arriving {")),
            "`snapshot run --memory-from` does not load with MemoryBackend::Arriving"
        );
    }

    fn prefault_of(map: bool) -> Prefault {
        Prefault {
            list: PathBuf::from("/vm-disks/vm-1/prefault.pipe"),
            listed: true,
            map,
            wait: false,
            within: std::time::Duration::from_secs(600),
            stop: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// A SIGTERM while a load of arriving memory waits ends the load at once: that load may
    /// wait the memory server's bound, longer than any other load (#2738 review). So may one that
    /// puts a list of pages in.
    #[tokio::test(start_paused = true)]
    async fn a_stop_ends_a_load_that_waits_for_arriving_memory() {
        let prefault = prefault_of(false);
        let stop = prefault.stop.clone();
        let socket_path = PathBuf::from("uffd.sock");
        let backends = [
            MemoryBackend::Arriving {
                socket_path: socket_path.clone(),
                stop: stop.clone(),
            },
            MemoryBackend::UffdMinor {
                socket_path,
                prefault: Some(prefault),
            },
        ];
        stop.cancel();
        for backend in &backends {
            let never = std::future::pending::<Result<()>>();
            let ended = tokio::time::timeout(
                std::time::Duration::from_secs(120),
                until_stopped(never, backend),
            )
            .await
            .expect("the load went on after the stop");
            let error = format!("{:#}", ended.unwrap_err());
            assert_eq!(error, "stopped while the load waited for the VM's memory");
        }
    }

    #[test]
    fn the_restore_sets_the_balloon_target_between_load_and_resume() {
        let source = include_str!("common.rs");
        let start = source
            .find("pub async fn restore_from_snapshot(")
            .expect("no Firecracker restore");
        let end = source[start..]
            .find("pub async fn restore_from_snapshot_ch(")
            .expect("no Cloud Hypervisor restore after the Firecracker one");
        let body = &source[start..start + end];
        let steps = [
            ".load_snapshot(",
            ".patch_balloon(",
            ".balloon_device()",
            "failpoint::hit_async(\"restore.post_network_pre_resume\")",
            "state: \"Resumed\".to_string()",
        ];
        let offsets: Vec<usize> = steps
            .iter()
            .map(|step| {
                body.find(step)
                    .unwrap_or_else(|| panic!("the Firecracker restore has no `{step}`"))
            })
            .collect();
        assert!(
            offsets.windows(2).all(|pair| pair[0] < pair[1]),
            "the Firecracker restore does not run {steps:?} in that order: offsets {offsets:?}"
        );
    }

    /// A diff snapshot's new memory file shares the parent's extents and none of its page
    /// cache, so the create reads the parent's cached pages into it (`storage::inherit`): from
    /// when the file exists, on the in-place path once it is known to take the diff and on the
    /// merge path once the base is copied, until just before publication, which can remove the
    /// parent. `the_new_file_caches_the_pages_the_parent_cached` is the mechanism's test; no
    /// fake VMM can drive a create, so where the create calls it is pinned by its source.
    #[test]
    fn a_diff_snapshot_inherits_the_parents_page_cache_until_it_publishes() {
        let source = include_str!("common.rs");
        let start = source
            .find("pub async fn create_snapshot_core(")
            .expect("no Firecracker snapshot create");
        let end = source[start..]
            .find("pub async fn create_snapshot_ch(")
            .expect("no Cloud Hypervisor create after the Firecracker one");
        // Compared without whitespace, so rustfmt's line breaks do not move a step.
        let flat = |text: &str| text.split_whitespace().collect::<String>();
        let body = flat(&source[start..start + end]);
        let steps = [
            "Some(base) if has_base && diff_in_place => crate::storage::inherit::inherit_page_cache(",
            "tokio::fs::copy(base_source, &final_memory_path)",
            "crate::storage::inherit::inherit_page_cache(&snapshot_config.name, base_source, &final_memory_path",
            "inheritance.finish().await",
            "publish_snapshot_dir(",
        ];
        let offsets: Vec<usize> = steps
            .iter()
            .map(|step| {
                body.find(&flat(step))
                    .unwrap_or_else(|| panic!("the snapshot create has no `{step}`"))
            })
            .collect();
        assert!(
            offsets.windows(2).all(|pair| pair[0] < pair[1]),
            "the snapshot create does not run {steps:?} in that order: offsets {offsets:?}"
        );
    }

    /// A File-backed restore maps the memory file in its VMM and starts no memory server, so
    /// its VM manager marks the file in use (`uffd::release`, #1068): after the VMM starts,
    /// because a start ends the previous process's mark, and before the load, which is the
    /// first read. A load Firecracker rejects ends in the kill below, which ends the mark
    /// and closes the file before the cache path deletes the snapshot and cold-boots.
    /// `the_memory_mark_ends_when_the_vmm_is_killed` and its siblings in
    /// `firecracker::vm` pin the manager's side. No fake VMM can drive the restore, so the
    /// order is pinned by its source. The read-ahead of the memory file
    /// (`VmManager::read_memory_ahead`, which returns at once) starts after the mark, so a
    /// release pass cannot drop what it reads, and before the load, so its pages arrive while
    /// Firecracker loads; the kill ends it with the mark.
    #[test]
    fn a_file_backed_restore_marks_its_memory_file_on_the_vmm_manager() {
        let source = include_str!("common.rs");
        let start = source
            .find("pub async fn restore_from_snapshot(")
            .expect("no Firecracker restore");
        let end = source[start..]
            .find("pub async fn restore_from_snapshot_ch(")
            .expect("no Cloud Hypervisor restore after the Firecracker one");
        let body = &source[start..start + end];
        let steps = [
            ".start(&firecracker_bin, None, firecracker_args.as_deref())",
            "MemoryBackend::File { memory_path, .. } = &restore_config.memory_backend",
            "vm_manager.mark_memory_in_use(memory_path)",
            "vm_manager.read_memory_ahead(memory_path, &lock_dir)",
            ".load_snapshot(",
            "if let Err(e) = post_start {",
            "Err(kill_err) = vm_manager.kill().await",
        ];
        let offsets: Vec<usize> = steps
            .iter()
            .map(|step| {
                body.find(step)
                    .unwrap_or_else(|| panic!("the Firecracker restore has no `{step}`"))
            })
            .collect();
        assert!(
            offsets.windows(2).all(|pair| pair[0] < pair[1]),
            "the Firecracker restore does not run {steps:?} in that order: offsets {offsets:?}"
        );
    }

    /// A VMM that ends on a signal it catches exits with a code of its own, so a restore whose
    /// request it never answered names the signal beside the status.
    #[tokio::test(start_paused = true)]
    async fn a_restore_request_a_crashed_vmm_never_answered_names_its_signal() {
        use std::os::unix::process::ExitStatusExt;
        let sigsegv = std::process::ExitStatus::from_raw(150 << 8);
        let unanswered =
            anyhow::anyhow!("connection closed before message completed").context(LOADING_SNAPSHOT);
        let error = with_a_failed_restores_vmm_exit(unanswered, async { Ok(sigsegv) }).await;
        let line = format!("{error:#}");
        assert!(line.contains("SIGSEGV (exit status: 150)"), "{line}");
    }

    /// A failed PATCH of the balloon target always says what was being done. It
    /// explains what Firecracker refuses, and names --no-snapshot, only when
    /// Firecracker answered 400: a timeout or another status has other causes.
    /// #3243: a resume or MMDS request that a dying VMM never answered keeps the VMM's exit,
    /// so the clone waits for the reason its memory server records after it. A request the
    /// VMM answered with a refusal waits for nothing.
    #[tokio::test(start_paused = true)]
    async fn a_restore_request_a_dying_vmm_left_unanswered_waits_for_the_servers_reason() {
        use std::os::unix::process::ExitStatusExt;
        let sigbus = std::process::ExitStatus::from_raw(149 << 8);
        let dir = tempfile::tempdir().unwrap();
        let unanswered = anyhow::anyhow!("connection closed before message completed")
            .context("updating MMDS with restore-epoch");
        let error = with_a_failed_restores_vmm_exit(unanswered, async { Ok(sigbus) }).await;
        let (reason, ()) = tokio::join!(
            crate::uffd::failure::reason_for_error(dir.path(), &error, true),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                crate::uffd::failure::write_failure(dir.path(), "the pool is used up").unwrap();
            }
        );
        assert_eq!(reason.as_deref(), Some("the pool is used up"));

        let started = tokio::time::Instant::now();
        let refused = anyhow::Error::new(crate::firecracker::api::ApiRefusal {
            status: hyper::StatusCode::BAD_REQUEST,
            reply: "no".into(),
        });
        let error = with_a_failed_restores_vmm_exit(refused, std::future::pending()).await;
        assert!(error
            .downcast_ref::<crate::uffd::failure::VmmExited>()
            .is_none());
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);

        let source = include_str!("common.rs");
        let body = &source[source
            .find("pub async fn restore_from_snapshot(")
            .expect("no Firecracker restore")..];
        let failed = &body[body
            .find("if let Err(e) = post_start {")
            .expect("no error path")..];
        // The restore's own code, not this test's text.
        let failed = &failed[..failed
            .find("FirecrackerBackend::from_vm_manager")
            .expect("no end of the restore")];
        let taken = failed
            .find("with_a_failed_restores_vmm_exit(e, vm_manager.wait()).await")
            .expect("the error path does not take the VMM's exit");
        assert!(taken < failed.find("vm_manager.kill()").expect("no kill"));
    }

    #[test]
    fn a_failed_balloon_target_explains_a_refusal_and_nothing_else() {
        use crate::firecracker::api::ApiRefusal;
        let refusal = |status| {
            anyhow::Error::new(ApiRefusal {
                status,
                reply: "the reason".to_string(),
            })
        };
        let refused = format!(
            "{:#}",
            balloon_target_failure(refusal(hyper::StatusCode::BAD_REQUEST), 512)
        );
        assert!(
            refused.contains("setting the balloon target to 512 MiB on the restored VM")
                && refused.contains("never activated")
                && refused.contains("--no-snapshot")
                && refused.contains("400 Bad Request - the reason"),
            "{refused}"
        );
        for other in [
            refusal(hyper::StatusCode::INTERNAL_SERVER_ERROR),
            anyhow::anyhow!("Firecracker API PATCH /balloon timed out after 30s"),
        ] {
            let message = format!("{:#}", balloon_target_failure(other, 512));
            assert!(
                message.contains("setting the balloon target to 512 MiB on the restored VM"),
                "{message}"
            );
            assert!(
                !message.contains("--no-snapshot") && !message.contains("never activated"),
                "{message}"
            );
        }
    }

    fn ch_pin(commit: &str) -> crate::setup::rootfs::CloudHypervisorConfig {
        crate::setup::rootfs::CloudHypervisorConfig {
            repo: "example/cloud-hypervisor".to_string(),
            commit: commit.to_string(),
            artifacts: Default::default(),
        }
    }

    /// A store holding another build (newer on disk, and it runs) and a `cloud-hypervisor`
    /// on PATH do not stand in for the configured commit: the lookup fails and names the
    /// command that builds it. Launch used to run the newest build in the store whatever
    /// the config named, so a host whose setup had not run after a pin change kept running
    /// the old VMM with no word of it.
    #[test]
    fn a_configured_commit_that_is_not_built_fails_and_names_setup() {
        let store = tempfile::tempdir().unwrap();
        let other = store.path().join("cloud-hypervisor-0123456789ab.bin");
        std::fs::write(&other, b"another build").unwrap();
        let pin = ch_pin(&"a".repeat(40));

        let error = find_cloud_hypervisor_in(
            Some(&pin),
            store.path(),
            |_| Some("cloud-hypervisor v0".to_string()),
            || Ok(std::path::PathBuf::from("/usr/bin/cloud-hypervisor")),
        )
        .expect_err("another build ran in place of the configured commit");
        let message = format!("{error:#}");
        assert!(
            message.contains("fcvm setup --cloud-hypervisor"),
            "{message}"
        );
        assert!(message.contains(&pin.commit), "{message}");
    }

    /// The build is looked up in the assets directory the config names, also in a process
    /// that started with the default paths, as `fcvm fleet` does. Its agent looked in the
    /// default store and refused to start with a build its `fcvm vm run` commands find.
    #[test]
    fn the_configured_build_is_found_in_the_configured_assets_dir() {
        crate::paths::init_with_defaults();
        let assets = tempfile::tempdir().unwrap();
        let mut plan: crate::setup::rootfs::Plan =
            toml::from_str(crate::setup::rootfs::EMBEDDED_CONFIG).unwrap();
        plan.paths.assets_dir = assets.path().to_str().unwrap().to_string();
        let pin = plan
            .cloud_hypervisor
            .as_ref()
            .expect("the embedded config pins Cloud Hypervisor");
        let store = assets.path().join("cloud-hypervisor");
        std::fs::create_dir_all(&store).unwrap();
        let built = crate::setup::kernel::cloud_hypervisor_path_in(&store, pin).unwrap();
        std::fs::write(&built, b"the configured build").unwrap();

        let found = find_configured_cloud_hypervisor(
            &plan,
            |_| Some("cloud-hypervisor v0".to_string()),
            || anyhow::bail!("PATH is not consulted when a commit is configured"),
        )
        .unwrap();
        assert_eq!(found, built);
    }

    /// The configured commit's build is the one that runs, whatever else the store holds,
    /// and another commit resolves to another file (the name the snapshot cache key
    /// carries, so a new pin never restores a cached snapshot the old build wrote).
    #[test]
    fn the_configured_commit_resolves_to_its_own_build() {
        let store = tempfile::tempdir().unwrap();
        let pin = ch_pin(&"a".repeat(40));
        let built = crate::setup::kernel::cloud_hypervisor_path_in(store.path(), &pin).unwrap();
        std::fs::write(&built, b"the configured build").unwrap();
        // Written after it, so it is the newest file in the store.
        std::fs::write(store.path().join("cloud-hypervisor-0123456789ab.bin"), b"x").unwrap();

        let found = find_cloud_hypervisor_in(
            Some(&pin),
            store.path(),
            |_| Some("cloud-hypervisor v0".to_string()),
            || anyhow::bail!("PATH is not consulted when a commit is configured"),
        )
        .unwrap();
        assert_eq!(found, built);

        let next = ch_pin(&"b".repeat(40));
        assert_ne!(
            crate::setup::kernel::cloud_hypervisor_path_in(store.path(), &next).unwrap(),
            built
        );
        // A build that does not run is an error, not a reason to look elsewhere.
        let broken = find_cloud_hypervisor_in(
            Some(&pin),
            store.path(),
            |_| None,
            || Ok(std::path::PathBuf::from("/usr/bin/cloud-hypervisor")),
        )
        .unwrap_err();
        assert!(format!("{broken:#}").contains("failed `--version`"));
        // An abbreviated commit is refused: it does not name one build.
        assert!(find_cloud_hypervisor_in(
            Some(&ch_pin("4969a51a3")),
            store.path(),
            |_| Some(String::new()),
            || anyhow::bail!("unused"),
        )
        .is_err());
    }

    /// A config with no `[cloud_hypervisor]` section names no build, so PATH is all there is.
    #[test]
    fn without_a_configured_commit_cloud_hypervisor_comes_from_path() {
        let store = tempfile::tempdir().unwrap();
        std::fs::write(store.path().join("cloud-hypervisor-0123456789ab.bin"), b"x").unwrap();
        let on_path = std::path::PathBuf::from("/usr/bin/cloud-hypervisor");
        let found = find_cloud_hypervisor_in(
            None,
            store.path(),
            |_| Some("cloud-hypervisor v0".to_string()),
            || Ok(on_path.clone()),
        )
        .unwrap();
        assert_eq!(found, on_path);
    }

    /// A Cloud Hypervisor without `copyonwrite` (only an override or a PATH binary can be one)
    /// fails at argument parsing with this stderr; the restore's error then says how to get a
    /// build that takes the options, and any other launch failure is left as it was.
    #[test]
    fn a_ch_that_rejects_the_restore_options_names_the_fix() {
        let bin = std::path::Path::new("/opt/old/cloud-hypervisor");
        let parse = anyhow::anyhow!(
            "Cloud Hypervisor exited with exit status: 1 before its API socket became ready; last stderr output:\n  \
             Error: Cloud Hypervisor exited with the following chain of errors:\n  \
             0: Error parsing restore\n  1: Error parsing --restore\n  \
             2: unable to convert copyonwrite for memory_restore_mode"
        )
        .context("launching Cloud Hypervisor --restore");
        let message = format!("{:#}", ch_restore_launch_error(parse, bin));
        assert!(
            message.starts_with(
                "/opt/old/cloud-hypervisor does not take the restore options fcvm passes"
            ),
            "{message}"
        );
        assert!(
            message.contains("fcvm setup --cloud-hypervisor"),
            "{message}"
        );
        assert!(
            message.contains("unable to convert copyonwrite for memory_restore_mode"),
            "{message}"
        );
        let other = anyhow::anyhow!("Cloud Hypervisor exited with signal 9")
            .context("launching Cloud Hypervisor --restore");
        assert_eq!(
            format!("{:#}", ch_restore_launch_error(other, bin)),
            "launching Cloud Hypervisor --restore: Cloud Hypervisor exited with signal 9"
        );
    }

    /// A snapshot restores only on the Cloud Hypervisor build that wrote it. One written by
    /// another build, and one from before snapshots recorded their build (every snapshot the
    /// v52-based fork builds wrote), is refused with both builds named, before the restore
    /// creates anything.
    #[test]
    fn a_ch_snapshot_another_build_wrote_is_refused() {
        let bin = std::path::Path::new("/assets/cloud-hypervisor/cloud-hypervisor-abc.bin");
        let running = "cloud-hypervisor v55.0-117-g4969a51a3d3f";
        ensure_ch_snapshot_written_by(Some(running), running, bin).unwrap();

        let other = ensure_ch_snapshot_written_by(
            Some("cloud-hypervisor v52.0-49-ga354afd77"),
            running,
            bin,
        )
        .unwrap_err()
        .to_string();
        assert!(other.contains("v52.0-49-ga354afd77"), "{other}");
        assert!(other.contains(running), "{other}");
        // The text `podman run` classifies a cached entry by.
        assert!(other.contains(CH_SNAPSHOT_OF_ANOTHER_BUILD), "{other}");
        assert!(other.contains("Create the snapshot again"), "{other}");

        let unrecorded = ensure_ch_snapshot_written_by(None, running, bin)
            .unwrap_err()
            .to_string();
        assert!(
            unrecorded.contains("records no Cloud Hypervisor build")
                && unrecorded.contains(CH_SNAPSHOT_OF_ANOTHER_BUILD),
            "{unrecorded}"
        );
        assert!(
            unrecorded.contains("Create the snapshot again"),
            "{unrecorded}"
        );

        let source = include_str!("common.rs");
        assert_in_order(
            "restore_from_snapshot_ch",
            body_of(source, "pub async fn restore_from_snapshot_ch("),
            &[
                "cloud_hypervisor_for_snapshot(",
                "prepare_clone_substrate(",
                ".spawn(&spec)",
            ],
        );
    }

    /// A restored Cloud Hypervisor clone's config names its own vsock base, so the
    /// source's vsock directory gets no redirect pair; a config without a vsock device (a
    /// raw guest) gets none.
    #[test]
    fn a_ch_restore_names_the_clone_s_own_vsock_socket() {
        let source = "/run/fcvm-0/k/boot-b/vm/0123456789abcdef/vsock.sock";
        let mut cfg = serde_json::json!({"vsock": {"cid": 3, "socket": source}});
        let clone = Path::new("/run/fcvm-0/k/boot-b/vm/fedcba9876543210/vsock.sock");
        point_ch_vsock_at(&mut cfg, clone);
        assert_eq!(
            cfg["vsock"],
            serde_json::json!({"cid": 3, "socket": clone.display().to_string()})
        );
        let mut raw = serde_json::json!({"vsock": null, "disks": []});
        point_ch_vsock_at(&mut raw, clone);
        assert_eq!(raw, serde_json::json!({"vsock": null, "disks": []}));
        // The restore rewrites it and tells the substrate the vsock needs no redirect.
        let source = include_str!("common.rs");
        let body = body_of(source, "pub async fn restore_from_snapshot_ch(");
        assert!(body.contains("point_ch_vsock_at(&mut cfg, socket)"));
        assert!(body.contains("LoadOverrides::Vsock,"));
        assert!(!body.contains("LoadOverrides::None,"));
    }

    /// The mapping check reads `/proc/<pid>/maps`: the memory file is there by inode and
    /// name when the VMM mapped it, also after the snapshot was replaced under the clone, and
    /// absent when the VMM copied it into anonymous memory.
    #[test]
    fn a_ch_restore_that_copied_the_memory_file_is_told_from_one_that_mapped_it() {
        let mapped = "\
aaaae0000000-aaaae0a00000 r-xp 00000000 00:1f 4242 /assets/cloud-hypervisor/cloud-hypervisor-abc.bin\n\
ffff40000000-ffff80000000 rw-p 00000000 00:1f 9001 /mnt/store/snapshots/s 1/ch/memory-ranges\n\
ffffb0000000-ffffb0021000 rw-p 00000000 00:00 0 [heap]\n";
        assert!(maps_names_file(mapped, 9001, CH_MEMORY_FILE));
        // Another file with that inode number, and that name under another inode.
        assert!(!maps_names_file(mapped, 4242, CH_MEMORY_FILE));
        assert!(!maps_names_file(mapped, 9002, CH_MEMORY_FILE));
        let replaced = mapped.replace("memory-ranges", "memory-ranges (deleted)");
        assert!(maps_names_file(&replaced, 9001, CH_MEMORY_FILE));
        let copied = "\
ffff40000000-ffff80000000 rw-p 00000000 00:00 0 \n\
ffffb0000000-ffffb0021000 rw-p 00000000 00:00 0 [heap]\n";
        assert!(!maps_names_file(copied, 9001, CH_MEMORY_FILE));

        // This process maps no memory file, so the check refuses it and says what happened.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(CH_MEMORY_FILE);
        std::fs::write(&file, b"x").unwrap();
        let ino = memory_file_inode(&file).unwrap();
        let error = ensure_ch_mapped_the_memory_file(std::process::id(), ino, &file)
            .unwrap_err()
            .to_string();
        assert!(error.contains("restored without mapping"), "{error}");
        // A VMM that has exited cannot be checked, which is an error too, not a pass.
        assert!(ensure_ch_mapped_the_memory_file(u32::MAX, ino, &file).is_err());
        // The inode is the snapshot's file, through the clone's link, read before the VMM
        // starts: a snapshot replaced under its tag afterwards does not change it.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert_eq!(memory_file_inode(&link).unwrap(), ino);
        let body = body_of(
            include_str!("common.rs"),
            "pub async fn restore_from_snapshot_ch(",
        );
        assert_in_order(
            "restore_from_snapshot_ch",
            body,
            &[
                "memory_file_inode(",
                ".spawn(&spec)",
                "ensure_ch_mapped_the_memory_file(",
            ],
        );
    }

    /// A Cloud Hypervisor clone maps the snapshot's memory file (`memory_restore_mode=copyonwrite`),
    /// and clones share its pages only through one inode: the clone's restore directory gets
    /// a link to the snapshot's memory file, never a copy, while every other snapshot file is the
    /// clone's own and config.json is left to the caller to rewrite.
    #[tokio::test]
    async fn a_ch_clone_links_the_snapshot_memory_file_and_copies_the_rest() {
        use std::os::unix::fs::MetadataExt;
        // The snapshot's other files are reflinked, which needs btrfs, so the files live on
        // the store. The build's target directory is not on it in the container tests. As in
        // production, the snapshot is a btrfs subvolume and the clone's directory is not, so
        // a hard link would be refused.
        let root = tempfile::tempdir_in(snapshot_fs_dir()).unwrap();
        let snapshot_root = root.path().join("snapshot");
        crate::storage::disk::create_dir_or_subvolume(&snapshot_root)
            .await
            .unwrap();
        let (snap, clone) = (snapshot_root.join("ch"), root.path().join("ch-restore"));
        std::fs::create_dir_all(&snap).unwrap();
        std::fs::create_dir_all(&clone).unwrap();
        std::fs::write(snap.join(CH_MEMORY_FILE), vec![7u8; 8192]).unwrap();
        std::fs::write(snap.join("state.json"), b"{}").unwrap();
        std::fs::write(snap.join("config.json"), b"{}").unwrap();

        prepare_ch_restore_files(&snap, &clone).await.unwrap();

        let ino = |p: &Path| std::fs::metadata(p).unwrap().ino();
        assert_eq!(
            ino(&clone.join(CH_MEMORY_FILE)),
            ino(&snap.join(CH_MEMORY_FILE)),
            "the clone's memory file is not the snapshot's inode"
        );
        assert_ne!(
            ino(&clone.join("state.json")),
            ino(&snap.join("state.json"))
        );
        assert_eq!(std::fs::read(clone.join("state.json")).unwrap(), b"{}");
        assert!(!clone.join("config.json").exists());
    }

    /// Every Cloud Hypervisor restore maps the memory file (`copy` read the whole guest into
    /// each clone before it ran: 8.7 s to the first desktop frame for eight Windows clones at
    /// once, against 3.0 s mapped), keeps the guest's clock where the snapshot left it
    /// (Cloud Hypervisor's default adds the snapshot's age to CLOCK_MONOTONIC), and checks
    /// after the resume that the VMM did map the file, since `copyonwrite` falls back to
    /// copying without failing.
    #[test]
    fn a_ch_restore_maps_the_memory_file_and_preserves_the_clock() {
        let args = ch_restore_args(Path::new("/clones/c1/ch-restore"));
        assert_eq!(
            args,
            "--restore source_url=file:///clones/c1/ch-restore,memory_restore_mode=copyonwrite,\
             clock_restore_mode=preserve,resume=false"
        );
        let body = body_of(
            include_str!("common.rs"),
            "pub async fn restore_from_snapshot_ch(",
        );
        assert!(body.contains("ch_restore_args(&clone_ch_dir)"));
        assert!(
            !body.contains("memory_restore_mode="),
            "restore_from_snapshot_ch builds its own --restore argument"
        );
        assert!(body.contains("prepare_ch_restore_files(&ch_dir, &clone_ch_dir)"));
        assert_in_order(
            "restore_from_snapshot_ch",
            body,
            &[
                ".resume()",
                "nudge_restored_guest(&vsock_socket)",
                "ensure_ch_mapped_the_memory_file(",
                "save_vm_state_with_network(",
            ],
        );
    }

    /// The nudge is a vsock CONNECT to the guest's nudge port through the VMM's socket, and a
    /// refusal is an error the restore logs and survives.
    #[test]
    fn the_restore_nudge_connects_to_the_guests_nudge_port() {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("vsock.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let mut asked = Vec::new();
            for answer in [&b"OK 1073741824\n"[..], &b"NO\n"[..]] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 64];
                let n = stream.read(&mut buf).unwrap();
                asked.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                stream.write_all(answer).unwrap();
            }
            asked
        });
        nudge_restored_guest(&socket).unwrap();
        assert!(nudge_restored_guest(&socket).is_err());
        assert_eq!(
            server.join().unwrap(),
            vec![format!("CONNECT {VSOCK_RESTORE_NUDGE_PORT}\n"); 2]
        );
    }

    /// The two ends of the nudge name one port, and it is none of the others.
    #[test]
    fn the_restore_nudge_port_matches_the_guest_agents() {
        let agent = include_str!("../../fc-agent/src/vsock.rs");
        assert!(agent.contains(&format!(
            "pub const RESTORE_NUDGE_PORT: u32 = {VSOCK_RESTORE_NUDGE_PORT};"
        )));
        for other in [
            VSOCK_STATUS_PORT,
            VSOCK_OUTPUT_PORT,
            VSOCK_TTY_PORT,
            VSOCK_BOOTPLAN_PORT,
            VSOCK_RESTORE_COMPLETE_PORT,
        ] {
            assert_ne!(other, VSOCK_RESTORE_NUDGE_PORT);
        }
    }

    /// `snapshot create --memory-dir`, in create_snapshot_core's order: the directory is made
    /// ready before the free-space check, so a new nested directory is checked too; the memory
    /// file is recorded for reclaim as a plain temporary before it is created, the record turns
    /// into one that spares the published file just before publication, and the owner is
    /// discarded after it. A create killed at any point leaves nothing for good and never has a
    /// published file removed, by this build's reclaim or an older one's. No fake VMM drives this function, so the
    /// order is pinned by its source.
    #[test]
    fn a_memory_dir_create_checks_records_and_hands_over_its_file_in_order() {
        let source = include_str!("common.rs");
        let core = body_of(source, "pub async fn create_snapshot_core(");
        assert_in_order(
            "create_snapshot_core",
            core,
            &[
                "crate::storage::disk::prepare_memory_dir(",
                "snapshot_space_available(space_dir",
                "begin_memory_file_owner(&target",
                "create_linked_memory_file(",
                "stage_snapshot_files(",
                "publish_snapshot_dir(",
                "owner.discard()",
            ],
        );
        assert_in_order(
            "begin_memory_file_owner",
            body_of(source, "fn begin_memory_file_owner("),
            &["Owner::begin(id)", "Resource::Temp {"],
        );
        assert_in_order(
            "publish_snapshot_dir",
            body_of(source, "async fn publish_snapshot_dir("),
            &["hand_memory_file_to_publication(", "atomic_replace_dir("],
        );
        assert_in_order(
            "hand_memory_file_to_publication",
            body_of(source, "fn hand_memory_file_to_publication("),
            &[
                "std::path::absolute(link)",
                "Resource::LinkedMemory {",
                "crate::reclaim::forget(",
            ],
        );
    }

    /// A restore gives the guest zeros where config.json says the memory is free, so a memory file
    /// that is still written after it has nothing recorded.
    #[tokio::test]
    async fn only_a_complete_memory_file_has_its_free_parts_recorded() {
        let config: crate::storage::snapshot::SnapshotConfig = serde_json::from_str(
            r#"{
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
        }"#,
        )
        .unwrap();
        let staging = tempfile::tempdir_in("/dev/shm").unwrap();
        std::fs::write(staging.path().join("disk.raw"), b"disk").unwrap();
        let memory = std::fs::File::create(staging.path().join("memory.bin")).unwrap();
        memory.set_len(6 << 20).unwrap();
        std::os::unix::fs::FileExt::write_all_at(&memory, b"guest", 2 << 20).unwrap();
        for (complete, recorded) in [
            (true, Some(vec![[0, 2 << 20], [4 << 20, 2 << 20]])),
            (false, None),
        ] {
            stage_snapshot_files(staging.path(), &config, Vec::new(), false, complete)
                .await
                .unwrap();
            let written: crate::storage::snapshot::SnapshotConfig =
                serde_json::from_slice(&std::fs::read(staging.path().join("config.json")).unwrap())
                    .unwrap();
            assert_eq!(written.free_ranges, recorded, "complete: {complete}");
        }
    }

    /// The VM's own pages go over its parent's memory file only when nothing but the publication
    /// is left that can fail: a disk that could not be copied would otherwise cost both
    /// generations. `test_a_failed_disk_copy_leaves_the_parent_whole` (tests/test_consume_parent.rs)
    /// fails a real one.
    #[test]
    fn the_parents_file_is_written_over_after_everything_that_can_fail() {
        let source = include_str!("common.rs");
        let core = body_of(source, "pub async fn create_snapshot_core(");
        assert_in_order(
            "create_snapshot_core",
            core,
            &[
                "source_disposition == SnapshotSourceDisposition::LeavePaused",
                "(ParentMemory::TakenOver(parent), Some(dir)) if stays_paused",
                "reflink_disks_to_snapshot(",
                "extra_files_while_paused(",
                "read_extra_files(",
                "stage_snapshot_files(",
                // The pages come after config.json, so what is free is not recorded in it.
                "in_place.is_none(),",
                "write_in_place(",
                "publish_snapshot_dir(",
            ],
        );
        assert_eq!(core.matches("write_in_place(").count(), 1);
    }

    /// A VM whose own pages cannot be told from the file's, or not from its page table, has a
    /// whole file written.
    #[test]
    fn a_vm_with_a_balloon_or_huge_pages_is_not_saved_in_place() {
        let says = "1.16.0+fcvm.mem-map";
        ensure_pages_can_be_saved_in_place(says, false, false).unwrap();
        for (version, balloon, hugepages, why) in [
            ("1.16.0", false, false, "cannot say where its memory is"),
            (says, true, false, "it has a balloon"),
            (says, false, true, "it is on huge pages"),
        ] {
            let error =
                ensure_pages_can_be_saved_in_place(version, balloon, hugepages).unwrap_err();
            assert!(error.to_string().contains(why), "{error:#}");
        }
    }

    /// Only the generation the VM recorded is its parent, not another one of the same name.
    #[test]
    fn a_replaced_parent_is_not_the_vms_parent() {
        let dir = tempfile::tempdir().unwrap();
        let (own, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let install = |generation: uuid::Uuid| {
            let config = serde_json::json!({ "name": "t", "generation_id": generation });
            std::fs::write(dir.path().join("config.json"), config.to_string()).unwrap();
        };
        assert!(!parent_generation_matches(dir.path(), None), "no snapshot");
        assert!(!parent_generation_matches(dir.path(), Some(own)), "removed");
        install(own);
        assert!(parent_generation_matches(dir.path(), Some(own)));
        assert!(!parent_generation_matches(dir.path(), None), "not recorded");
        install(other);
        assert!(
            !parent_generation_matches(dir.path(), Some(own)),
            "replaced"
        );
    }

    /// A parent whose memory file --memory-dir put elsewhere is not a diff base: the next
    /// snapshot is a full one, whose space check asks for the whole memory.
    #[test]
    fn a_linked_parent_memory_is_not_a_diff_base() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.bin");
        std::fs::write(&plain, b"m").unwrap();
        assert!(parent_memory_is_a_diff_base(&plain));
        let linked = dir.path().join("memory.bin");
        std::os::unix::fs::symlink(&plain, &linked).unwrap();
        assert!(!parent_memory_is_a_diff_base(&linked));
        assert!(!parent_memory_is_a_diff_base(&dir.path().join("missing")));
    }

    /// A function's source, from its signature to the first closing brace in
    /// column one.
    fn body_of<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("no `{signature}`"));
        let end = source[start..]
            .find("\n}\n")
            .unwrap_or_else(|| panic!("`{signature}` has no end"));
        &source[start..start + end]
    }

    /// `snapshot create --stop` works on a Cloud Hypervisor VM (the fleet's Windows gold
    /// snapshot uses it): nothing refuses a non-Firecracker source, the CH create gets the
    /// command's disposition, and a LeavePaused source is neither resumed nor has its guest
    /// network reopened, as on Firecracker.
    #[test]
    fn snapshot_create_stop_leaves_a_cloud_hypervisor_source_paused() {
        let commands = include_str!("snapshot.rs");
        let stop = body_of(commands, "async fn cmd_snapshot_create_and_stop(");
        assert!(
            !stop.contains("Backend::Firecracker"),
            "cmd_snapshot_create_and_stop refuses a Cloud Hypervisor source"
        );
        let create = body_of(commands, "async fn cmd_snapshot_create(");
        let ch_call = &create[create
            .find("create_snapshot_ch(")
            .expect("cmd_snapshot_create calls create_snapshot_ch")..];
        let ch_call = &ch_call[..ch_call.find(".await").expect("the call is awaited")];
        assert!(
            ch_call.contains("args.stop") && ch_call.contains("LeavePaused"),
            "create_snapshot_ch is not given --stop's disposition: {ch_call}"
        );
        let ch = body_of(
            include_str!("common.rs"),
            "pub async fn create_snapshot_ch(",
        );
        let after_save = &ch[ch.find(".snapshot_vm(").expect("the save")..];
        for (step, what) in [
            (".resume_vm()", "the VM resume"),
            (".resume(&snapshot_config.vm_id)", "the guest reopen"),
        ] {
            let at = after_save
                .find(step)
                .unwrap_or_else(|| panic!("no {what} after the save"));
            let arm = &after_save[..at];
            let arm = &arm[arm.rfind("match source_disposition").unwrap_or_else(|| {
                panic!("{what} after the save does not depend on the disposition")
            })..];
            assert!(
                after_save[at..]
                    .split_once(';')
                    .unwrap()
                    .0
                    .contains("LeavePaused => Ok(())")
                    || arm.contains("SnapshotSourceDisposition::Resume =>"),
                "{what} after the save does not skip a LeavePaused source"
            );
        }
    }

    /// The disk-only create's freeze and thaw scripts are left running by an agent started
    /// after the one that ran them died: a thaw ended halfway can leave the guest frozen with
    /// nothing left to thaw it (#2305). A user's command is not.
    #[test]
    fn the_freeze_and_thaw_scripts_outlive_a_restarted_agent() {
        for command in [
            freeze_guest_filesystems_command("tok"),
            thaw_guest_filesystems_command(Some("tok")),
            thaw_guest_filesystems_command(None),
        ] {
            assert!(
                exec_proto::outlives_its_agent(false, &command),
                "a restarted agent ends {command:?}"
            );
            assert!(!exec_proto::outlives_its_agent(true, &command));
        }
        for user in ["sleep 6000", "fsfreeze --freeze /data; sleep 6000"] {
            let user = ["sh", "-c", user].map(String::from);
            assert!(
                !exec_proto::outlives_its_agent(false, &user),
                "a restarted agent leaves a user's {user:?}"
            );
        }
        // Every `sh -c` the host sends, the freeze and thaw scripts among them, is built by
        // outliving_script: the only `"-c"` outside the tests is in it.
        let body = include_str!("common.rs");
        let code = &body[..body.find("#[cfg(test)]\nmod tests {").unwrap()];
        let shell = "\"-c\"";
        assert_eq!(
            code.matches(shell).count(),
            1,
            "a script is built without outliving_script"
        );
        let builder = code.find("fn outliving_script(").unwrap();
        let built = code.find(shell).unwrap();
        assert!(builder < built && !code[builder..built].contains("\n}\n"));
    }

    /// Runs the freeze and thaw scripts of one disk-only create against a fake `fsfreeze`
    /// that blocks the rootfs freeze until released, so each ordering is driven by events
    /// and not by timing. The fake records a filesystem as frozen from its freeze until an
    /// unfreeze finds it frozen.
    struct FakeFreezeGuest {
        dir: tempfile::TempDir,
    }

    impl FakeFreezeGuest {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            std::fs::create_dir(dir.path().join("run")).unwrap();
            let fsfreeze = bin.join("fsfreeze");
            std::fs::write(
                &fsfreeze,
                "#!/bin/sh\n\
                 f=\"$FAKE/frozen.$(echo \"$2\" | tr / _)\"\n\
                 case \"$1\" in\n\
                 --freeze) if [ \"$2\" = / ] && [ -z \"$FAKE_NOBLOCK\" ]; then echo in > \"$FAKE/entered\"; read go < \"$FAKE/go\"; fi; : > \"$f\"; echo \"froze $2\" >> \"$FAKE/log\";\n\
                 if [ \"$2\" = / ] && [ -n \"$FAKE_HOLD\" ]; then echo in > \"$FAKE/landed\"; read held < \"$FAKE/hold\"; fi;;\n\
                 --unfreeze) echo \"unfreeze $2\" >> \"$FAKE/log\"; [ -e \"$f\" ] || exit 1; rm \"$f\";;\n\
                 esac\n",
            )
            .unwrap();
            std::fs::set_permissions(&fsfreeze, std::fs::Permissions::from_mode(0o755)).unwrap();
            let findmnt = bin.join("findmnt");
            std::fs::write(&findmnt, "#!/bin/sh\nexit 1\n").unwrap();
            std::fs::set_permissions(&findmnt, std::fs::Permissions::from_mode(0o755)).unwrap();
            // flock, held before it takes the freeze's lock on descriptor 9 when FAKE_FLOCK_HOLD
            // is set: the freeze script has opened its lock file and not locked it yet.
            let real_flock = std::process::Command::new("sh")
                .args(["-c", "command -v flock"])
                .output()
                .unwrap();
            let real_flock = String::from_utf8(real_flock.stdout).unwrap();
            let flock = bin.join("flock");
            std::fs::write(
                &flock,
                format!(
                    "#!/bin/sh\n\
                     if [ \"$3\" = 9 ] && [ -n \"$FAKE_FLOCK_HOLD\" ]; then echo in > \"$FAKE/flock_entered\"; read go < \"$FAKE/flock_go\"; fi\n\
                     if [ \"$3\" != 9 ]; then : > \"$FAKE/thaw-flock\"; fi\n\
                     exec {} \"$@\"\n",
                    real_flock.trim()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&flock, std::fs::Permissions::from_mode(0o755)).unwrap();
            for fifo in [
                "entered",
                "go",
                "landed",
                "hold",
                "flock_entered",
                "flock_go",
            ] {
                let status = std::process::Command::new("mkfifo")
                    .arg(dir.path().join(fifo))
                    .status()
                    .unwrap();
                assert!(status.success());
            }
            Self { dir }
        }

        fn mark_dir(&self) -> String {
            self.dir.path().join("run").to_str().unwrap().to_string()
        }

        fn command(&self, command: &[String]) -> std::process::Command {
            let path = format!(
                "{}:{}",
                self.dir.path().join("bin").display(),
                std::env::var("PATH").unwrap()
            );
            let mut cmd = std::process::Command::new(&command[0]);
            cmd.args(&command[1..])
                .env("PATH", path)
                .env("FAKE", self.dir.path());
            cmd
        }

        fn run(&self, command: &[String]) -> std::process::Child {
            self.command(command).spawn().unwrap()
        }

        /// The freeze of the rootfs in the fake returns at once.
        fn run_unblocked(&self, command: &[String]) -> std::process::Child {
            self.command(command)
                .env("FAKE_NOBLOCK", "1")
                .spawn()
                .unwrap()
        }

        /// In a process group of its own, and held after its rootfs freeze has landed until
        /// the group is killed: a SIGKILL that arrives inside FIFREEZE takes effect there.
        fn run_held(&self, command: &[String]) -> std::process::Child {
            use std::os::unix::process::CommandExt;
            self.command(command)
                .env("FAKE_HOLD", "1")
                .process_group(0)
                .spawn()
                .unwrap()
        }

        /// What the fake did, in order: `froze <fs>` and `unfreeze <fs>` lines.
        fn log(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        /// Blocks until the held freeze has frozen the rootfs.
        fn wait_until_landed(&self) {
            std::fs::read_to_string(self.dir.path().join("landed")).unwrap();
        }

        /// Blocks until `thaw` has exited or has written its mark and started its wait for
        /// the freeze lock (the fake `flock` was called on the lock file by path). This reads
        /// no /proc/locks: on an overlay `/tmp`, as in the container lanes, the inode a lock
        /// is listed under is not the one `stat` returns, and the wait never saw the thaw
        /// blocked. Starting the wait is enough for the tests: the mark is written before it,
        /// and a lock released before `flock` asks for it is taken at once.
        fn wait_until_thaw_done_or_blocked(&self, thaw: &mut std::process::Child) {
            let started = self.dir.path().join("thaw-flock");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            loop {
                if thaw.try_wait().unwrap().is_some() || started.exists() {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the thaw neither exited nor started its lock wait within 120 s"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        fn frozen(&self) -> Vec<String> {
            let mut frozen: Vec<String> = std::fs::read_dir(self.dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|name| name.starts_with("frozen."))
                .collect();
            frozen.sort();
            frozen
        }

        /// Blocks until the freeze script is inside its rootfs freeze.
        fn wait_until_freezing(&self) {
            std::fs::read_to_string(self.dir.path().join("entered")).unwrap();
        }

        /// Lets the rootfs freeze in the fake return.
        fn release_freeze(&self) {
            std::fs::write(self.dir.path().join("go"), "go\n").unwrap();
        }
    }

    /// A thaw that runs while the freeze exec is still inside its last freeze (the guard
    /// thaws before fc-agent has seen the hangup and killed the exec) leaves the guest
    /// unfrozen: the freeze notices the thaw's mark after its last freeze and undoes it.
    /// RED WITHOUT THE MARK: the freeze lands after the thaw and `frozen._` stays.
    #[test]
    fn a_thaw_that_runs_during_the_freeze_leaves_the_guest_thawed() {
        let guest = FakeFreezeGuest::new();
        let dir = guest.mark_dir();
        let mut freeze = guest.run(&freeze_guest_filesystems_command_in(&dir, "tok"));
        guest.wait_until_freezing();
        let mut thaw = guest.run(&thaw_guest_filesystems_command_in(
            &dir,
            Some("tok"),
            GUEST_FREEZE_LOCK_WAIT_SECS,
        ));
        guest.wait_until_thaw_done_or_blocked(&mut thaw);
        assert!(guest.frozen().is_empty(), "nothing is frozen yet");
        guest.release_freeze();
        assert!(freeze.wait().unwrap().success());
        assert!(thaw.wait().unwrap().success());
        assert_eq!(guest.frozen(), Vec::<String>::new());
    }

    /// The freeze exec is SIGKILLed with its process group (fc-agent's `kill_on_disconnect`)
    /// while its rootfs freeze is inside FIFREEZE: the freeze lands and the script never gets
    /// to its second look for the mark. A thaw that started meanwhile waits for the killed
    /// freeze to be gone before it unfreezes, so the rootfs ends thawed.
    /// RED WITHOUT THE LOCK: the thaw has already unfrozen nothing and exited when the
    /// freeze lands, and `frozen._` stays.
    #[test]
    fn a_freeze_killed_inside_fifreeze_is_thawed_by_the_thaw_that_ran_meanwhile() {
        let guest = FakeFreezeGuest::new();
        let dir = guest.mark_dir();
        let mut freeze = guest.run_held(&freeze_guest_filesystems_command_in(&dir, "tok"));
        guest.wait_until_freezing();
        let mut thaw = guest.run(&thaw_guest_filesystems_command_in(
            &dir,
            Some("tok"),
            GUEST_FREEZE_LOCK_WAIT_SECS,
        ));
        guest.wait_until_thaw_done_or_blocked(&mut thaw);
        guest.release_freeze();
        guest.wait_until_landed();
        // SAFETY: kill(2) of the process group this test spawned.
        let pgid = freeze.id() as libc::pid_t;
        assert_eq!(unsafe { libc::kill(-pgid, libc::SIGKILL) }, 0);
        freeze.wait().unwrap();
        thaw.wait().unwrap();
        assert_eq!(
            guest.frozen(),
            Vec::<String>::new(),
            "log: {:?}",
            guest.log()
        );
        let froze = guest.log().iter().position(|l| l == "froze /").unwrap();
        assert!(
            guest.log()[..froze]
                .iter()
                .all(|l| !l.starts_with("unfreeze")),
            "the thaw unfroze before the freeze landed: {:?}",
            guest.log()
        );
    }

    /// A thaw that runs before the freeze exec has started at all cancels it: nothing is
    /// ever frozen. A thaw that runs after a completed freeze unfreezes it. A thaw of
    /// another create's token does not cancel this create's freeze.
    #[test]
    fn the_freeze_and_thaw_of_one_create_order_every_way_and_only_for_that_create() {
        let guest = FakeFreezeGuest::new();
        let dir = guest.mark_dir();
        // Thaw first.
        assert!(guest
            .run(&thaw_guest_filesystems_command_in(
                &dir,
                Some("a"),
                GUEST_FREEZE_LOCK_WAIT_SECS
            ))
            .wait()
            .unwrap()
            .success());
        assert!(guest
            .run(&freeze_guest_filesystems_command_in(&dir, "a"))
            .wait()
            .unwrap()
            .success());
        assert_eq!(guest.frozen(), Vec::<String>::new());
        // Freeze completes, then thaw.
        let mut freeze = guest.run(&freeze_guest_filesystems_command_in(&dir, "b"));
        guest.wait_until_freezing();
        guest.release_freeze();
        assert!(freeze.wait().unwrap().success());
        assert_eq!(guest.frozen(), ["frozen._"]);
        assert!(guest
            .run(&thaw_guest_filesystems_command_in(
                &dir,
                Some("b"),
                GUEST_FREEZE_LOCK_WAIT_SECS
            ))
            .wait()
            .unwrap()
            .success());
        assert_eq!(guest.frozen(), Vec::<String>::new());
        // Another create's mark cancels nothing here.
        assert!(guest
            .run(&thaw_guest_filesystems_command_in(
                &dir,
                Some("other"),
                GUEST_FREEZE_LOCK_WAIT_SECS
            ))
            .wait()
            .unwrap()
            .success());
        let mut freeze = guest.run(&freeze_guest_filesystems_command_in(&dir, "c"));
        guest.wait_until_freezing();
        guest.release_freeze();
        assert!(freeze.wait().unwrap().success());
        assert_eq!(guest.frozen(), ["frozen._"]);
    }

    /// A thaw whose mark cannot be written still unfreezes: dash ends a script when a
    /// redirection on a special builtin such as `:` fails.
    #[test]
    fn a_thaw_whose_mark_cannot_be_written_still_unfreezes() {
        let guest = FakeFreezeGuest::new();
        std::fs::write(guest.dir.path().join("frozen._"), "").unwrap();
        let command = thaw_guest_filesystems_command_in(
            "/proc/no-such-dir/fcvm",
            Some("t"),
            GUEST_FREEZE_LOCK_WAIT_SECS,
        );
        guest.run(&command).wait().unwrap();
        assert_eq!(guest.frozen(), Vec::<String>::new());
    }

    /// A thaw whose agent died, and with it the reader of its stderr, still unfreezes after
    /// it reports a failure there (#2305): the report fails with EPIPE instead of SIGPIPE
    /// ending the script before its unfreezes.
    /// RED WITHOUT `trap '' PIPE`: the shell dies of SIGPIPE on its `echo ... >&2` and
    /// `frozen._` stays.
    #[test]
    fn a_thaw_whose_stderr_reader_is_gone_still_unfreezes() {
        use std::os::fd::FromRawFd;
        let guest = FakeFreezeGuest::new();
        std::fs::write(guest.dir.path().join("frozen._"), "").unwrap();
        let mut ends = [0; 2];
        // SAFETY: a pipe into an array of two descriptors.
        assert_eq!(
            unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        // SAFETY: both descriptors were just made and are owned here.
        let (read, write) = unsafe {
            (
                std::os::fd::OwnedFd::from_raw_fd(ends[0]),
                std::os::fd::OwnedFd::from_raw_fd(ends[1]),
            )
        };
        drop(read);
        // The mark cannot be written, so the thaw reports it on stderr.
        let command = thaw_guest_filesystems_command_in(
            "/proc/no-such-dir/fcvm",
            Some("t"),
            GUEST_FREEZE_LOCK_WAIT_SECS,
        );
        let status = guest
            .command(&command)
            .stderr(std::process::Stdio::from(write))
            .status()
            .unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            None,
            "the thaw was ended by a signal: {status}"
        );
        assert_eq!(
            guest.frozen(),
            Vec::<String>::new(),
            "log: {:?}",
            guest.log()
        );
    }

    /// A thaw that cannot write its mark says so in its exit status, and a freeze of the
    /// same create that starts after it, with the same directory unwritable, freezes nothing:
    /// it cannot take the lock it needs before freezing, which is a file in that directory.
    /// RED WITHOUT THE LOCK: the thaw exits 0 and the later freeze freezes the rootfs.
    #[test]
    fn a_thaw_that_cannot_write_its_mark_fails_and_a_later_freeze_freezes_nothing() {
        let guest = FakeFreezeGuest::new();
        let dir = "/proc/no-such-dir/fcvm";
        let thaw = guest
            .run(&thaw_guest_filesystems_command_in(
                dir,
                Some("t"),
                GUEST_FREEZE_LOCK_WAIT_SECS,
            ))
            .wait()
            .unwrap();
        assert!(!thaw.success(), "a thaw without its mark reported success");
        let freeze = guest
            .run_unblocked(&freeze_guest_filesystems_command_in(dir, "t"))
            .wait()
            .unwrap();
        assert!(!freeze.success());
        assert_eq!(guest.frozen(), Vec::<String>::new());
    }

    /// The thaw runs on a guest whose rootfs is frozen, where a mkdir of any directory on the
    /// rootfs blocks until it is thawed, even one that exists. So it makes no directory but
    /// the mark's own, and only when that is missing.
    /// RED WITH `mkdir -p`: it calls mkdir on the existing mark directory, and coreutils
    /// `mkdir -p` calls mkdir on every ancestor (`/run` on the rootfs) first, which hung
    /// `test_lifecycle_interleave_killed_disk_only_create_thaws_its_source` until teardown.
    #[test]
    fn the_thaw_makes_no_directory_on_the_frozen_rootfs() {
        use std::os::unix::fs::PermissionsExt;
        let guest = FakeFreezeGuest::new();
        let mkdir = guest.dir.path().join("bin/mkdir");
        std::fs::write(
            &mkdir,
            "#!/bin/sh\necho \"$*\" >> \"$FAKE/mkdir.log\"\nexec /bin/mkdir \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&mkdir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = guest.dir.path().join("mkdir.log");
        // The mark directory exists: nothing is made.
        let dir = guest.mark_dir();
        assert!(guest
            .run(&thaw_guest_filesystems_command_in(
                &dir,
                Some("t"),
                GUEST_FREEZE_LOCK_WAIT_SECS
            ))
            .wait()
            .unwrap()
            .success());
        assert!(!log.exists(), "{:?}", std::fs::read_to_string(&log));
        // It is missing: only it is made, without -p.
        let missing = format!("{dir}/fcvm");
        assert!(guest
            .run(&thaw_guest_filesystems_command_in(
                &missing,
                Some("t"),
                GUEST_FREEZE_LOCK_WAIT_SECS
            ))
            .wait()
            .unwrap()
            .success());
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!("{missing}\n")
        );
        assert_eq!(
            std::fs::read(std::path::Path::new(&missing).join("freeze-lock.t")).unwrap(),
            b"c",
            "the thaw's mark is a byte appended to the freeze's lock file"
        );
    }

    /// The thaw runs on a guest whose `/run` has no inode left to give: the freeze's lock file
    /// took the last one, and the freeze has opened it but not locked it yet. The thaw's mark
    /// goes into that file, so the freeze then finds it and freezes nothing, and the thaw
    /// makes no new entry in the directory (#2351). Read-only stands in for out of inodes,
    /// and the listing holds the same for root, whom the mode does not stop.
    /// RED WITH A SEPARATE CANCEL FILE: the thaw cannot make it and exits 3, the freeze finds
    /// no mark and freezes the rootfs, and `frozen._` stays (as root: the thaw makes a new
    /// entry).
    #[test]
    fn a_thaw_that_can_make_no_file_still_cancels_a_freeze_that_opened_its_lock() {
        use std::os::unix::fs::PermissionsExt;
        let guest = FakeFreezeGuest::new();
        let dir = guest.mark_dir();
        let mut freeze = guest
            .command(&freeze_guest_filesystems_command_in(&dir, "tok"))
            .env("FAKE_FLOCK_HOLD", "1")
            .env("FAKE_NOBLOCK", "1")
            .spawn()
            .unwrap();
        std::fs::read_to_string(guest.dir.path().join("flock_entered")).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let listing = || {
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            names
        };
        let before = listing();
        assert_eq!(before, ["freeze-lock.tok"]);
        let thaw = guest
            .command(&thaw_guest_filesystems_command_in(&dir, Some("tok"), 1))
            .output()
            .unwrap();
        let after = listing();
        std::fs::write(guest.dir.path().join("flock_go"), "go\n").unwrap();
        assert!(freeze.wait().unwrap().success());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            guest.frozen(),
            Vec::<String>::new(),
            "thaw: {thaw:?}, log: {:?}",
            guest.log()
        );
        assert!(thaw.status.success(), "{thaw:?}");
        assert_eq!(
            after, before,
            "the thaw made a new entry in the mark directory"
        );
    }

    /// A lock file that takes no byte (`/dev/full` stands in for a `/run` with an inode left
    /// and no block): the thaw cannot write its mark and says so, and the freeze that follows
    /// freezes nothing, because it writes a byte of its own before it locks.
    /// RED WITH THE MARK AS A NON-EMPTY LOCK FILE: the freeze finds the file empty and freezes.
    #[test]
    fn a_lock_file_that_takes_no_byte_fails_the_thaw_and_the_freeze_freezes_nothing() {
        let guest = FakeFreezeGuest::new();
        let dir = guest.mark_dir();
        std::os::unix::fs::symlink("/dev/full", format!("{dir}/freeze-lock.tok")).unwrap();
        let thaw = guest
            .command(&thaw_guest_filesystems_command_in(&dir, Some("tok"), 1))
            .output()
            .unwrap();
        assert_eq!(thaw.status.code(), Some(3), "{thaw:?}");
        let freeze = guest
            .run_unblocked(&freeze_guest_filesystems_command_in(&dir, "tok"))
            .wait()
            .unwrap();
        assert!(!freeze.success());
        assert_eq!(
            guest.frozen(),
            Vec::<String>::new(),
            "log: {:?}",
            guest.log()
        );
    }

    /// The freeze exec is killed while its rootfs freeze is inside FIFREEZE, and the ioctl
    /// returns only after one thaw's lock wait has run out: that thaw unfreezes nothing (the
    /// freeze has not landed) and reports [`THAW_FREEZE_STILL_LOCKED`]. The next try, run
    /// once the freeze has landed and its lock is gone, unfreezes it (#2351).
    /// RED WITHOUT THE RETRY: the one thaw returns `exit 4` and `frozen._` stays.
    #[test]
    fn a_freeze_that_lands_after_one_thaws_wait_is_thawed_by_the_next_try() {
        let guest = FakeFreezeGuest::new();
        let dir = guest.mark_dir();
        let mut freeze = Some(guest.run_held(&freeze_guest_filesystems_command_in(&dir, "tok")));
        guest.wait_until_freezing();
        let thaw = thaw_guest_filesystems_command_in(&dir, Some("tok"), 1);
        let mut codes = Vec::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = runtime.block_on(thaw_until_the_freeze_lets_go(
            std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(2),
            |_limit| {
                if !codes.is_empty() {
                    if let Some(mut freeze) = freeze.take() {
                        guest.release_freeze();
                        guest.wait_until_landed();
                        // SAFETY: kill(2) of the process group this test spawned.
                        let pgid = freeze.id() as libc::pid_t;
                        assert_eq!(unsafe { libc::kill(-pgid, libc::SIGKILL) }, 0);
                        freeze.wait().unwrap();
                    }
                }
                let out = guest.command(&thaw).output().unwrap();
                let code = out.status.code().unwrap_or(-1);
                codes.push(code);
                std::future::ready(Ok((code, String::from_utf8_lossy(&out.stderr).to_string())))
            },
        ));
        if let Some(mut freeze) = freeze.take() {
            guest.release_freeze();
            guest.wait_until_landed();
            // SAFETY: kill(2) of the process group this test spawned.
            let pgid = freeze.id() as libc::pid_t;
            assert_eq!(unsafe { libc::kill(-pgid, libc::SIGKILL) }, 0);
            freeze.wait().unwrap();
        }
        assert_eq!(
            guest.frozen(),
            Vec::<String>::new(),
            "outcome: {outcome}, log: {:?}",
            guest.log()
        );
        assert_eq!(outcome, "ok");
        assert_eq!(codes, [THAW_FREEZE_STILL_LOCKED, 0]);
    }

    /// A guest that keeps reporting the freeze's lock held is asked at most `bound /
    /// try_needs` times, and never once `try_needs` of the bound is not left: the tries are
    /// bounded even when each returns at once.
    #[test]
    fn thaw_tries_stop_at_the_bound() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut tries = 0;
        let outcome = runtime.block_on(thaw_until_the_freeze_lets_go(
            std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(2),
            |_limit| {
                tries += 1;
                std::future::ready(Ok((THAW_FREEZE_STILL_LOCKED, "held".to_string())))
            },
        ));
        assert_eq!(tries, 5);
        assert_eq!(outcome, "exit 4: held (try 5 within 10s)");
        let mut tries = 0;
        let outcome = runtime.block_on(thaw_until_the_freeze_lets_go(
            std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(2),
            |_limit| {
                tries += 1;
                std::future::ready(Ok((3, "no mark".to_string())))
            },
        ));
        assert_eq!(tries, 1, "only a held lock is tried again");
        assert_eq!(outcome, "exit 3: no mark (try 1 within 10s)");
    }

    /// Fail unless each of `steps` appears in `body`, in that order.
    fn assert_in_order(name: &str, body: &str, steps: &[&str]) {
        let offsets: Vec<usize> = steps
            .iter()
            .map(|step| {
                body.find(step)
                    .unwrap_or_else(|| panic!("{name} has no `{step}`"))
            })
            .collect();
        assert!(
            offsets.windows(2).all(|pair| pair[0] < pair[1]),
            "{name} does not run {steps:?} in that order: offsets {offsets:?}"
        );
    }

    /// A source whose reopen fails is asked again until its gate is open, and one that is
    /// still gated when the bound has passed is reported by name with what it now refuses
    /// (#2142). A guest that refuses because a restore is under way in it is not asked
    /// again: its gate is that restore's.
    ///
    /// - The VM's state records the closed gate at the first try that fails, and the try
    ///   that opens the gate clears it. RED WITH THE RECORD WRITTEN WHEN THE LOOP GIVES
    ///   UP: a create interrupted while it asks leaves a gated source with no record, and
    ///   the next create prepares it.
    /// - Every try is cut off at what is left of the bound. RED WITHOUT THE CUT-OFF: a
    ///   try that never answers holds the create, with its locks, for as long as it
    ///   likes.
    ///
    /// RED BEFORE THE FIX: the resume one-shot ran once, and a source whose reopen failed
    /// stayed gated with an error that said only that the one-shot had failed.
    #[tokio::test]
    async fn a_source_is_asked_to_reopen_until_its_gate_is_open_or_the_bound_has_passed() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Mutex;
        use std::time::Duration;
        let spacing = (Duration::from_millis(5), Duration::from_millis(1));
        let recorded: Mutex<Vec<bool>> = Mutex::new(Vec::new());
        let record = |closed: bool| {
            recorded.lock().unwrap().push(closed);
            async {}
        };
        let take = || std::mem::take(&mut *recorded.lock().unwrap());

        // the exec server comes back, or the gate's removal lands, on the third try
        let tries = AtomicU32::new(0);
        reopen_until_open(
            "vm-source",
            Duration::from_secs(30),
            spacing,
            u32::MAX,
            false,
            |_| async {
                // the state holds the closed gate from before the first ask, so a create
                // interrupted in any try leaves the record
                assert_eq!(*recorded.lock().unwrap(), vec![true]);
                match tries.fetch_add(1, Ordering::SeqCst) {
                    0 | 1 => ReopenTry::Failed(anyhow::anyhow!("exec: connection refused")),
                    _ => ReopenTry::Open,
                }
            },
            record,
        )
        .await
        .unwrap();
        assert_eq!(tries.load(Ordering::SeqCst), 3);
        assert_eq!(
            take(),
            vec![true, false],
            "recorded once, and cleared by the open"
        );

        // a first try that opens the gate leaves the state as it found it
        let restarted = reopen_until_open(
            "vm-source",
            Duration::from_secs(30),
            spacing,
            u32::MAX,
            false,
            |_| async {
                assert_eq!(*recorded.lock().unwrap(), vec![true]);
                ReopenTry::Open
            },
            record,
        )
        .await
        .unwrap();
        assert!(!restarted);
        assert_eq!(take(), vec![true, false]);

        // open, by a resume that an agent started in the boundary answered: the gate is
        // recorded open, and the caller is told
        let restarted = reopen_until_open(
            "vm-source",
            Duration::from_secs(30),
            spacing,
            u32::MAX,
            false,
            |_| async { ReopenTry::OpenAfterAgentRestart },
            record,
        )
        .await
        .unwrap();
        assert!(restarted);
        assert_eq!(take(), vec![true, false]);

        // never: bounded, and loud
        let tries = AtomicU32::new(0);
        let started = std::time::Instant::now();
        let error = reopen_until_open(
            "vm-source",
            Duration::from_millis(60),
            spacing,
            u32::MAX,
            false,
            |_| async {
                tries.fetch_add(1, Ordering::SeqCst);
                ReopenTry::Failed(anyhow::anyhow!("nf_tables commit refused"))
            },
            record,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ReopenFailure::LeftGated(_)), "{error:?}");
        let error = format!("{:#}", error.into_error());
        assert!(
            tries.load(Ordering::SeqCst) > 2,
            "tried once and gave up: {error}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            error.contains("source VM vm-source is LEFT WITH ITS NETWORK GATE CLOSED")
                && error.contains("--resume-snapshot-network")
                && error.contains("the next `fcvm snapshot create` of it asks again")
                && error.contains("nf_tables commit refused"),
            "{error}"
        );
        assert_eq!(take(), vec![true]);

        // a try that never answers is cut off at what is left of the bound
        let limits: Mutex<Vec<Duration>> = Mutex::new(Vec::new());
        let started = std::time::Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            reopen_until_open(
                "vm-source",
                Duration::from_millis(200),
                (Duration::from_millis(5), Duration::from_millis(50)),
                u32::MAX,
                false,
                |limit| {
                    limits.lock().unwrap().push(limit);
                    async {
                        let first = limits.lock().unwrap().len() == 1;
                        if first {
                            return ReopenTry::Failed(anyhow::anyhow!("no exec server"));
                        }
                        std::future::pending::<ReopenTry>().await
                    }
                },
                record,
            ),
        )
        .await
        .expect("a try that never answers held the loop past its bound")
        .unwrap_err();
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(190) && took < Duration::from_secs(2),
            "the loop took {took:?} for a bound of 200 ms"
        );
        assert!(format!("{:#}", error.into_error()).contains("did not answer"));
        let limits = limits.into_inner().unwrap();
        assert_eq!(limits.len(), 2);
        assert!(limits[0] <= Duration::from_millis(200) && limits[1] < limits[0]);
        take();

        // refused: once, and nothing recorded
        let tries = AtomicU32::new(0);
        let error = reopen_until_open(
            "vm-clone",
            Duration::from_secs(30),
            spacing,
            u32::MAX,
            false,
            |_| async {
                tries.fetch_add(1, Ordering::SeqCst);
                ReopenTry::Refused(anyhow::anyhow!("exit code 3"))
            },
            record,
        )
        .await
        .unwrap_err();
        assert_eq!(tries.load(Ordering::SeqCst), 1);
        assert!(matches!(error, ReopenFailure::Refused(_)), "{error:?}");
        assert!(format!("{:#}", error.into_error()).contains("a restore is under way"));
        assert_eq!(
            take(),
            vec![true, false],
            "the gate of a restoring clone is not this create's to record"
        );

        // stale (#2159): the guest refused the resume as another boundary's, which says
        // nothing of the gate. Asked once, and the record written before the ask stays:
        // the gate can be this source's own, closed. Taken for the restore's refusal, the
        // record and the token were erased over a gated, frozen source.
        let tries = AtomicU32::new(0);
        let error = reopen_until_open(
            "vm-source",
            Duration::from_secs(30),
            spacing,
            u32::MAX,
            false,
            |_| async {
                tries.fetch_add(1, Ordering::SeqCst);
                ReopenTry::Stale(anyhow::anyhow!("exit code 5"), Some(Some("9f8e".into())))
            },
            record,
        )
        .await
        .unwrap_err();
        assert_eq!(tries.load(Ordering::SeqCst), 1);
        assert!(
            matches!(&error, ReopenFailure::Stale(_, Some(Some(owed))) if owed == "9f8e"),
            "{error:?}"
        );
        assert_eq!(
            take(),
            vec![true],
            "the record of a stale refusal was taken back"
        );
        // What the operator is told: the one command, with the token the guest's own
        // refusal reported. A `cat` of the mark would be refused by a restarted agent that
        // serves the resume alone, so the operator could not learn it.
        let told = format!(
            "{:#}",
            with_the_resume_by_hand(error, Some(4242), Some("0a1b")).into_error()
        );
        for part in [
            "the token this VM's state holds (0a1b) is not the one of the boundary its guest owes",
            "its guest's owed boundary has the token 9f8e",
            "`fcvm exec --pid 4242 --vm -- /usr/local/bin/fc-agent --resume-snapshot-network --boundary 9f8e`",
            "MAY BE LEFT WITH ITS NETWORK GATE CLOSED",
        ] {
            assert!(told.contains(part), "{part}\n{told}");
        }
        assert!(!told.contains("cat "), "{told}");
        let stale = |owed| ReopenFailure::Stale(anyhow::anyhow!("exit code 5"), owed);
        let told = |failure| {
            format!(
                "{:#}",
                with_the_resume_by_hand(failure, Some(4242), None).into_error()
            )
        };
        // a mark with no token: the resume with none
        let tokenless = told(stale(Some(None)));
        assert!(
            tokenless.contains(
                "`fcvm exec --pid 4242 --vm -- /usr/local/bin/fc-agent --resume-snapshot-network`"
            ) && tokenless.contains("(none)"),
            "{tokenless}"
        );
        // a guest that did not say: the mark is read, by absolute path
        let unsaid = told(stale(None));
        assert!(
            unsaid.contains(
                "`fcvm exec --pid 4242 --vm -- /usr/bin/cat /run/fcvm/snapshot-boundary-owed`"
            ),
            "{unsaid}"
        );
        // the report, as the guest writes it in its refusal
        let report = |stderr: &str| reported_owed_token(stderr);
        assert_eq!(
            report("refused: nothing was changed. owed-boundary-token=9f8e-01\n"),
            Some(Some("9f8e-01".to_string()))
        );
        assert_eq!(report("x owed-boundary-token=none\n"), Some(None));
        assert_eq!(report("refused, and nothing more"), None);
        assert_eq!(report("owed-boundary-token=\n"), None);
        assert_eq!(
            report(&format!("owed-boundary-token={}", "a".repeat(65))),
            None
        );
        // only what the guest's own argument check takes ends up in a printed command
        assert_eq!(
            report("owed-boundary-token=ab`rm -rf`"),
            Some(Some("ab".to_string()))
        );
        let told = format!(
            "{:#}",
            with_the_resume_by_hand(
                ReopenFailure::LeftGated(anyhow::anyhow!("LEFT WITH ITS NETWORK GATE CLOSED")),
                Some(4242),
                Some("0a1b")
            )
            .into_error()
        );
        assert!(
            told.starts_with(
                "to open the gate by hand: `fcvm exec --pid 4242 --vm -- /usr/local/bin/fc-agent --resume-snapshot-network --boundary 0a1b`: LEFT WITH"
            ),
            "{told}"
        );

        // What a later create gives a source recorded gated: one ask. Still closed, the
        // record stays as it is; open, it is cleared.
        let tries = AtomicU32::new(0);
        reopen_until_open(
            "vm-source",
            Duration::from_secs(30),
            spacing,
            1,
            true,
            |_| async {
                tries.fetch_add(1, Ordering::SeqCst);
                ReopenTry::Failed(anyhow::anyhow!("still closed"))
            },
            record,
        )
        .await
        .unwrap_err();
        assert_eq!(tries.load(Ordering::SeqCst), 1);
        assert_eq!(take(), Vec::<bool>::new());
        reopen_until_open(
            "vm-source",
            Duration::from_secs(30),
            spacing,
            1,
            true,
            |_| async { ReopenTry::Open },
            record,
        )
        .await
        .unwrap();
        assert_eq!(take(), vec![false]);

        // The create's loop and the later create's one ask, as the creators call them.
        let source = include_str!("common.rs");
        assert!(body_of(source, "async fn reopen_source_network(")
            .contains("SOURCE_REOPEN_BOUND,\n        u32::MAX,\n        false,"));
        let refuse = body_of(source, "async fn refuse_a_source_left_gated(");
        assert!(refuse.contains(".is_ok_and(|state| state.network_gate_closed);"));
        assert!(refuse.contains("SOURCE_REOPEN_ONE_ASK, 1, true)"));
        let ask = body_of(source, "async fn ask_source_to_reopen(");
        assert!(ask.contains("|closed| record_source_gate(vm_id, closed),"));
        // A create whose source's agent died in the boundary fails once the gate is
        // open, and both creators discard the image on that error.
        assert!(ask.contains("Ok(output) => reopen_try_of(vm_id, output),"));
        assert!(body_of(source, "fn reopen_try_of(").contains(
            "if output.stderr.contains(SOURCE_AGENT_RESTARTED_REPORT) {\n            ReopenTry::OpenAfterAgentRestart"
        ));
        let resume = body_of(source, "async fn resume_paused_source(");
        assert!(resume.contains("if reopen_source_network(vsock_socket, vm_id, true).await? {"));
        assert!(resume.contains("failed and its image is discarded"));
        // The refusal is each creator's first step: before the global permit and the
        // staging directory, and outside the prepare, whose failure runs the whole reopen
        // loop as its recovery.
        for creator in [
            "pub async fn create_snapshot_core(",
            "pub async fn create_snapshot_ch(",
        ] {
            let body = body_of(source, creator);
            let refusal = body
                .find("refuse_a_source_left_gated(")
                .or_else(|| body.find(".refuse_if_left_gated("))
                .unwrap_or_else(|| panic!("{creator} never refuses a source left gated"));
            for later in [
                "snapshot_semaphore()",
                "snapshot_sibling(snapshot_dir, \"creating\")",
            ] {
                assert!(
                    refusal < body.find(later).unwrap(),
                    "{creator} refuses after {later}"
                );
            }
            assert_eq!(
                body.matches("refuse_a_source_left_gated(").count()
                    + body.matches(".refuse_if_left_gated(").count(),
                1
            );
        }
        let guest = body_of(source, "impl<'a> ChSnapshotGuest<'a> {");
        let prepare = &guest[guest.find("async fn prepare(").unwrap()..];
        assert!(
            !prepare[..prepare.find("\n    }").unwrap()].contains("refuse_"),
            "the Cloud Hypervisor prepare refuses from inside itself"
        );
        // The state's field: absent while false, kept when true.
        let mut state = crate::state::VmState::new("vm-source".into(), "alpine".into(), 1, 128);
        assert!(!serde_json::to_string(&state)
            .unwrap()
            .contains("network_gate_closed"));
        state.network_gate_closed = true;
        let saved = serde_json::to_string(&state).unwrap();
        let loaded: crate::state::VmState = serde_json::from_str(&saved).unwrap();
        assert!(loaded.network_gate_closed);
        assert!(!saved.contains("boundary_token"));

        // The status the guest refuses with is the one the host reads: fc-agent's
        // `a_refused_one_shot_exits_with_the_status_the_host_reads` reads this constant.
        assert_eq!(ONE_SHOT_REFUSED_EXIT, 3);
        // The bound covers systemd's 90 s stop timeout as well, and the one ask covers
        // the exec's 54 s of connect retries.
        assert!(SOURCE_REOPEN_BOUND > Duration::from_secs(90 + 30));
        assert!(SOURCE_REOPEN_ONE_ASK > Duration::from_secs(54));
    }

    /// What the host takes a resume one-shot's result for. A resume that opened the gate
    /// and could not remove the manifest or the mark exits with a status of its own, and
    /// is an open gate: read as a failed try, it had the host record a closed gate over an
    /// open one and refuse every later snapshot of the VM.
    #[test]
    fn a_resume_that_opened_the_gate_and_could_not_clean_up_is_an_open_gate() {
        let said = |exit_code: i32, stderr: &str| {
            reopen_try_of(
                "vm-source",
                crate::commands::exec::ExecOutput {
                    stdout: String::new(),
                    stderr: stderr.to_string(),
                    exit_code,
                },
            )
        };
        assert!(matches!(said(0, "gate=open"), ReopenTry::Open));
        assert!(matches!(
            said(0, SOURCE_AGENT_RESTARTED_REPORT),
            ReopenTry::OpenAfterAgentRestart
        ));
        assert!(matches!(
            said(ONE_SHOT_OPEN_UNCLEAN_EXIT, "the gate is open, and"),
            ReopenTry::Open
        ));
        assert!(matches!(
            said(ONE_SHOT_OPEN_UNCLEAN_EXIT, SOURCE_AGENT_RESTARTED_REPORT),
            ReopenTry::OpenAfterAgentRestart
        ));
        assert!(matches!(
            said(ONE_SHOT_REFUSED_EXIT, ""),
            ReopenTry::Refused(_)
        ));
        assert!(matches!(
            said(ONE_SHOT_STALE_EXIT, "owed-boundary-token=9f8e"),
            ReopenTry::Stale(_, Some(Some(owed))) if owed == "9f8e"
        ));
        assert!(matches!(
            said(ONE_SHOT_STALE_EXIT, ""),
            ReopenTry::Stale(_, None)
        ));
        assert!(matches!(said(1, ""), ReopenTry::Failed(_)));
        // the left-gated and stale errors give the commands an operator would run:
        // `a_source_is_asked_to_reopen_until_its_gate_is_open_or_the_bound_has_passed`
    }

    /// A snapshot create's boundary has a token, on the VM's state from before its
    /// prepare until its gate is reported open (#2159).
    ///
    /// The prepare sends it to the guest, which writes it into its `owed` mark, and every
    /// resume reads it from the state and sends it: the reopen after the VMM resume, the
    /// reopen after a prepare whose reply was lost, and the one ask of a later create to
    /// a source recorded gated. A resume the host gave up on carries the token it read
    /// when it was sent, so one delivered into a later create's boundary carries the
    /// earlier token and the guest does nothing (fc-agent's
    /// `a_resume_acts_only_on_the_boundary_it_was_sent_for`).
    ///
    /// RED BEFORE THE FIX: no one-shot carried anything that said which snapshot it
    /// belonged to.
    #[tokio::test]
    async fn a_boundarys_token_is_on_the_state_from_its_prepare_until_its_gate_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let state_manager = crate::state::StateManager::new(dir.path().to_path_buf());
        state_manager.init().await.unwrap();
        // a VM with no state: no token, for the prepare and so for the resumes
        assert_eq!(
            begin_source_boundary(&state_manager, "vm-gone")
                .await
                .unwrap(),
            None
        );
        let token_of =
            |vm: &'static str| async { owed_boundary_token(&state_manager, vm).await.unwrap() };
        assert_eq!(token_of("vm-gone").await, None);
        assert_eq!(
            resume_args(&state_manager, "vm-gone", false).await.unwrap(),
            ["--resume-snapshot-network"]
        );

        let state = crate::state::VmState::new("vm-source".into(), "alpine".into(), 1, 128);
        state_manager.save_state(&state).await.unwrap();
        assert_eq!(token_of("vm-source").await, None);
        let first = begin_source_boundary(&state_manager, "vm-source")
            .await
            .unwrap()
            .expect("a VM with a state gets a token");
        // what fc-agent's `boundary_token` accepts
        assert!(first.len() == 32 && first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(token_of("vm-source").await.as_deref(), Some(first.as_str()));
        // every resume carries it, with the host's clock when a pause preceded it
        assert_eq!(
            resume_args(&state_manager, "vm-source", false)
                .await
                .unwrap(),
            ["--resume-snapshot-network", "--boundary", first.as_str()]
        );
        let after_pause = resume_args(&state_manager, "vm-source", true)
            .await
            .unwrap();
        assert_eq!(after_pause.len(), 5);
        assert_eq!(after_pause[1], "--host-time-ns");
        assert_eq!(after_pause[3..], ["--boundary", first.as_str()]);
        // left gated: the token stays for the later create's one ask
        record_source_gate_in(&state_manager, "vm-source", true).await;
        let gated = state_manager.load_state("vm-source").await.unwrap();
        assert!(gated.network_gate_closed);
        assert_eq!(gated.boundary_token.as_deref(), Some(first.as_str()));
        // open: nothing is owed, and the state is as it was before the create
        record_source_gate_in(&state_manager, "vm-source", false).await;
        let open = state_manager.load_state("vm-source").await.unwrap();
        assert!(!open.network_gate_closed && open.boundary_token.is_none());
        // the next create's boundary is another one
        let second = begin_source_boundary(&state_manager, "vm-source")
            .await
            .unwrap()
            .unwrap();
        assert_ne!(first, second);

        // A state that is there and cannot be read or written is an error on both
        // sides, never "no token". Sent without the token its mark holds, the guest
        // refuses the resume as stale, with the gate closed; a prepare sent tokenless
        // beside a state that holds an earlier token gets every resume refused.
        let state_file = state_manager.state_file("vm-source");
        let good = std::fs::read_to_string(&state_file).unwrap();
        std::fs::write(&state_file, "{ not a state").unwrap();
        assert!(owed_boundary_token(&state_manager, "vm-source")
            .await
            .is_err());
        assert!(resume_args(&state_manager, "vm-source", false)
            .await
            .is_err());
        let refused = begin_source_boundary(&state_manager, "vm-source")
            .await
            .unwrap_err();
        assert!(format!("{refused:#}").contains("nothing was sent to its guest"));
        // A prepare that was never sent has no gate to reopen. Both creators hand the
        // prepare's error to the reopen, which then asks the guest nothing; asked, it was
        // asked for the whole bound and the create ended by reporting a gate left closed
        // that had never been closed. (The socket here leads nowhere: an ask would not
        // return within the test's five seconds.)
        assert!(!prepare_was_sent(&refused));
        let as_the_creators_wrap_it = refused.context("preparing guest network boundary");
        assert!(!prepare_was_sent(&as_the_creators_wrap_it));
        assert!(prepare_was_sent(&anyhow::anyhow!("exec: no reply")));
        let nowhere = dir.path().join("no-vsock.sock");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            reopen_source_after_failed_prepare(&nowhere, "vm-source", &as_the_creators_wrap_it),
        )
        .await
        .expect("a reopen was asked of a guest that was sent no prepare")
        .unwrap();
        std::fs::write(&state_file, good).unwrap();
        assert_eq!(
            token_of("vm-source").await.as_deref(),
            Some(second.as_str())
        );

        // The prepare of both creators sends the token, and every resume reads it from
        // the state at its own try and sends it.
        let source = include_str!("common.rs");
        let prepare = body_of(source, "async fn run_snapshot_network_command(");
        assert!(
            prepare
                .find("begin_source_boundary(&state_manager, vm_id)")
                .unwrap()
                < prepare
                    .find("args.extend([\"--boundary\", token]);")
                    .unwrap()
        );
        // The prepare is not sent when the token could not be written, and a try whose
        // arguments cannot be read from the state is a failed try, which is tried again.
        assert!(prepare.contains("begin_source_boundary(&state_manager, vm_id).await?;"));
        assert!(body_of(source, "pub async fn create_snapshot_core(").contains(
            "reopen_source_after_failed_prepare(\n            vsock_socket_path,\n            &snapshot_config.vm_id,\n            &operation_error,"
        ));
        assert!(body_of(source, "pub async fn create_snapshot_ch(")
            .contains(".reopen_after_failed_prepare(&snapshot_config.vm_id, &operation_error)"));
        let ask = body_of(source, "async fn ask_source_to_reopen(");
        assert!(ask.contains(
            "let args = match resume_args(state_manager, vm_id, pause_preceded).await {\n                Ok(args) => args,\n                Err(error) => return ReopenTry::Failed(error),"
        ));
        for creator in [
            "pub async fn create_snapshot_core(",
            "async fn prepare(&self, vm_id: &str)",
        ] {
            assert!(
                body_of(source, creator).contains("run_snapshot_network_command("),
                "{creator} does not prepare through the token"
            );
        }
    }

    /// Only a startup snapshot's prepare has the guest's udevd retire its workers. A user's
    /// `snapshot create` of a running VM, on either backend, and a pre-start snapshot leave
    /// the guest's processes alone.
    #[test]
    fn only_a_startup_snapshot_retires_the_guests_udev_workers() {
        assert!(SourceGuest::InUse.prepare_args().is_empty());
        let [arg] = SourceGuest::JustStarted.prepare_args() else {
            panic!("the startup snapshot's prepare is given one argument");
        };
        assert!(include_str!("../../fc-agent/src/udev.rs")
            .contains(&format!("RETIRE_UDEV_WORKERS_ARG: &str = \"{arg}\";")));
        let user = include_str!("snapshot.rs");
        let user = &user[..user.find("#[cfg(test)]\nmod tests {").unwrap()];
        assert!(user.contains("SourceGuest::InUse") && !user.contains("JustStarted"));
        assert!(user.contains("ChSnapshotGuest::of(&vm_state"));
    }

    /// Every reopen of the source's network after a pause has been invoked sets the
    /// source's clock to the host's (`resume_paused_source`), on both backends. Where
    /// the VMM freezes the guest's clock during the pause (the arm64 `nested` profile),
    /// a source reopened without the step stays behind the host by the pause until
    /// chronyd corrects it. The reopen after a failed prepare comes before any pause and
    /// does not step. No fake VMM can drive these functions, so this is pinned by their
    /// source; `test_source_clock_matches_the_host_after_snapshot_create` measures it.
    #[test]
    fn every_reopen_after_a_pause_sets_the_sources_clock() {
        let source = include_str!("common.rs");
        // Cloud Hypervisor reaches the guest through `ChSnapshotGuest`, whose fc-agent
        // steps are the calls the Firecracker creator makes directly.
        for (name, pause, failed_prepare_reopen, reopen) in [
            (
                "create_snapshot_core",
                "state: \"Paused\".to_string()",
                "reopen_source_after_failed_prepare(",
                "resume_paused_source(",
            ),
            (
                "create_snapshot_ch",
                ".pause_vm()",
                ".reopen_after_failed_prepare(",
                ".resume(&snapshot_config.vm_id)",
            ),
        ] {
            let body = body_of(source, &format!("pub async fn {name}("));
            let (before, after) = body.split_at(
                body.find(pause)
                    .unwrap_or_else(|| panic!("{name} has no `{pause}`")),
            );
            assert_eq!(
                before.matches(failed_prepare_reopen).count(),
                1,
                "{name}: the reopen after a failed prepare changed"
            );
            assert!(
                !after.contains("reopen_source_after_failed_prepare(")
                    && !after.contains(".reopen_after_failed_prepare("),
                "{name} reopens the source after its pause without setting its clock"
            );
            assert_eq!(
                after.matches(reopen).count(),
                2,
                "{name} must reopen through {reopen} after a failed pause and after the save"
            );
        }
        let guest = body_of(source, "impl<'a> ChSnapshotGuest<'a> {");
        let step = |name: &str| {
            let start = guest
                .find(&format!("async fn {name}("))
                .unwrap_or_else(|| panic!("ChSnapshotGuest has no `{name}`"));
            // The last method ends where `body_of` cuts the impl, without its newline.
            let end = guest[start..].find("\n    }").unwrap();
            &guest[start..start + end]
        };
        assert!(step("reopen_after_failed_prepare")
            .contains("reopen_source_after_failed_prepare(vsock_socket_path"));
        assert!(step("resume").contains("resume_paused_source(vsock_socket_path"));
        assert!(!step("resume").contains("reopen_source_after_failed_prepare("));
        // Both go through the one loop, and only the reopen after a pause sends the clock.
        assert!(body_of(source, "async fn resume_paused_source(")
            .contains("reopen_source_network(vsock_socket, vm_id, true)"));
        assert!(
            body_of(source, "async fn reopen_source_after_failed_prepare(")
                .contains("reopen_source_network(vsock_socket, vm_id, false)")
        );
        assert!(body_of(source, "async fn reopen_source_network(").contains(
            "ask_source_to_reopen(\n        vsock_socket,\n        vm_id,\n        pause_preceded,"
        ));
        assert!(body_of(source, "async fn ask_source_to_reopen(")
            .contains("resume_args(state_manager, vm_id, pause_preceded)"));
        // The clock goes with a resume exactly when a pause preceded it, read at that
        // try: `a_boundarys_token_is_on_the_state_from_its_prepare_until_its_gate_is_open`
        // runs `resume_args` both ways.
        let args = body_of(source, "async fn resume_args(");
        assert!(args.contains("if pause_preceded {\n        let host_time = crate::utils::host_clock_now().as_nanos().to_string();"));
    }

    /// A create whose source keeps running holds a source guard from before its first
    /// change until after its own reopen, on both backends, and hands the guard the per-VM
    /// snapshot lock (#1936, `snapshot_guard`). The guard is armed before the prepare, told
    /// before the pause, and stood down only after the reopen on each of the three paths
    /// that reopen (failed prepare, failed pause, after the save), so a create killed
    /// anywhere between the first and the last is undone by the guard. A guard that cannot
    /// be told of the pause reopens the guest and returns before the pause. No fake VMM can
    /// drive these functions; `test_lifecycle_interleave_killed_snapshot_create_resumes_its_source`
    /// kills one.
    #[test]
    fn a_source_that_keeps_running_is_guarded_from_its_prepare_to_its_reopen() {
        let source = include_str!("common.rs");
        for (name, prepare, pause, lost_guard_reopen, reopens) in [
            (
                "create_snapshot_core",
                "\"--prepare-snapshot-network\"",
                "state: \"Paused\".to_string()",
                "reopen_source_network(vsock_socket_path, &snapshot_config.vm_id, false)",
                [
                    "reopen_source_after_failed_prepare(",
                    "resume_paused_source(",
                    "resume_paused_source(",
                ],
            ),
            (
                "create_snapshot_ch",
                "guest.prepare(",
                ".pause_vm()",
                ".reopen_after_lost_guard(",
                [
                    ".reopen_after_failed_prepare(",
                    ".resume(&snapshot_config.vm_id)",
                    ".resume(&snapshot_config.vm_id)",
                ],
            ),
        ] {
            let body = body_of(source, &format!("pub async fn {name}("));
            assert_in_order(
                name,
                body,
                &[
                    if name == "create_snapshot_core" {
                        "SnapshotSourceDisposition::Resume => Some(match lent_guard {"
                    } else {
                        "SnapshotSourceDisposition::Resume => Some(super::snapshot_guard::SourceGuard::spawn("
                    },
                    "SnapshotSourceDisposition::LeavePaused => None,",
                    "guard.arm().await",
                    prepare,
                    "guard.mark(super::snapshot_guard::PAUSE)",
                    pause,
                ],
            );
            let spawn = &body[body.find("SourceGuard::spawn(").unwrap()..];
            let spawn = &spawn[..spawn.find("LeavePaused => None").unwrap()];
            assert!(
                spawn.contains("vm_lock,"),
                "{name} hands the guard its lock"
            );
            assert_eq!(body.matches("guard.disarm().await").count(), 3, "{name}");
            // A failed PAUSE mark reopens the guest and returns before the pause.
            let marked = body
                .find("guard.mark(super::snapshot_guard::PAUSE)")
                .unwrap();
            let between = &body[marked..body.find(pause).unwrap()];
            assert!(
                between.contains(lost_guard_reopen)
                    && between.contains("return combine_snapshot_boundary_results("),
                "{name} pauses the VM after its guard could not be told about the pause"
            );
            let mut from = 0;
            for reopen in reopens {
                let at = from
                    + body[from..]
                        .find(reopen)
                        .unwrap_or_else(|| panic!("{name}: no {reopen} after offset {from}"));
                let disarm = at + body[at..].find("guard.disarm().await").unwrap();
                let result = at
                    + body[at..]
                        .find("combine_snapshot_boundary_results(")
                        .unwrap();
                assert!(
                    disarm < result,
                    "{name}: the guard stands down after {reopen} only once the path has returned"
                );
                from = disarm;
            }
        }
        // The guard's undo is the create's own reopen, the one that records the gate on the
        // VM's state and reads the boundary's token from it.
        let guard = include_str!("snapshot_guard.rs");
        assert!(guard.contains("super::common::reopen_source_network(vsock, vm_id, paused)"));
        // `cmd_snapshot_create` also hands it to the disk-only creator, whose guard holds it.
        for (file, caller, creators) in [
            (
                include_str!("snapshot.rs"),
                "async fn cmd_snapshot_create(",
                // the disk-only creator, the memory creator, and the warm path's guard
                4,
            ),
            (
                include_str!("podman/snapshot.rs"),
                "async fn create_podman_snapshot(",
                2,
            ),
        ] {
            let body = body_of(file, caller);
            assert_eq!(
                body.matches("&_vm_lock,").count(),
                creators,
                "{caller} hands every creator the per-VM snapshot lock it holds"
            );
        }
    }

    /// A memory snapshot's balloon record is read from the VMM inside
    /// `create_snapshot_core`: after the pause, so nothing can change the target
    /// between the read and the save, and before the save, so the record is the
    /// target the saved device holds. The read is `snapshot_balloon_device`, which
    /// also sends a device with free page reporting the target it has, and so
    /// refuses a device the guest left inactive. The save comes after it, so no
    /// snapshot holds such a device. Every creator of a Firecracker memory
    /// snapshot comes through that function and holds the per-VM snapshot lock.
    /// No fake VMM can drive it, so the order is pinned by its source.
    #[test]
    fn a_memory_snapshot_reads_the_balloon_between_the_pause_and_the_save() {
        let source = include_str!("common.rs");
        assert_in_order(
            "create_snapshot_core",
            body_of(source, "pub async fn create_snapshot_core("),
            &[
                "state: \"Paused\".to_string()",
                "snapshot_balloon_device(&pause_client)",
                ".create_snapshot(SnapshotCreate {",
            ],
        );
        assert_in_order(
            "snapshot_balloon_device",
            body_of(source, "async fn snapshot_balloon_device("),
            &[".balloon_device()", "reporting_balloon_must_be_active("],
        );
        assert_in_order(
            "reporting_balloon_must_be_active",
            body_of(source, "async fn reporting_balloon_must_be_active("),
            &[".balloon_stats()", ".patch_balloon("],
        );
        // The check a cold boot makes goes through the same test, under the lock.
        assert_in_order(
            "require_active_balloon",
            body_of(source, "pub(crate) async fn require_active_balloon("),
            &[
                "acquire_vm_snapshot_lock(",
                ".balloon_device()",
                "reporting_balloon_must_be_active(",
            ],
        );
    }

    /// Measuring a published memory file walks its data runs with two lseek calls
    /// per run, and a 128 GiB guest whose 4 KiB pages alternate between zero and
    /// nonzero has about 16.8 million runs. Nothing may wait on that walk.
    /// `create_snapshot_core` holds the global snapshot permit for its whole body,
    /// so it does not walk: it opens the memory file once the atomic rename has
    /// published it and returns it unmeasured. Each caller holds the snapshot's
    /// generation locks and the per-VM snapshot lock, and gives them back before
    /// it walks the file. No fake VMM can drive these functions, so the order is
    /// pinned by their source.
    #[test]
    fn a_snapshot_create_walks_its_memory_file_after_publishing_and_unlocking() {
        let source = include_str!("common.rs");
        let core = body_of(source, "pub async fn create_snapshot_core(");
        assert!(
            !core.contains("data_run_bytes(") && !core.contains(".log_data_runs()"),
            "create_snapshot_core walks the memory file's data runs, so the walk holds the \
             snapshot permit and the caller's generation locks"
        );
        assert_in_order(
            "create_snapshot_core",
            core,
            &[
                "let _permit = snapshot_semaphore()",
                "publish_snapshot_dir(",
                "PublishedMemoryFile::open(",
            ],
        );
        assert_in_order(
            "PublishedMemoryFile::log_data_runs",
            body_of(source, "pub fn log_data_runs("),
            &["spawn_blocking(", "data_run_bytes("],
        );
        for (name, source, signature) in [
            (
                "cmd_snapshot_create",
                include_str!("snapshot.rs"),
                "async fn cmd_snapshot_create(",
            ),
            (
                "create_podman_snapshot",
                include_str!("podman/snapshot.rs"),
                "pub async fn create_podman_snapshot(",
            ),
        ] {
            assert_in_order(
                name,
                body_of(source, signature),
                &[
                    "create_snapshot_core(",
                    "drop(_vm_lock)",
                    "drop(_generation_locks)",
                    ".log_data_runs()",
                ],
            );
        }
        // A serve waiting on the new snapshot's generation lock loads its working set when it
        // starts, so the create writes the inherited set before it gives that lock back.
        assert_in_order(
            "cmd_snapshot_create",
            body_of(include_str!("snapshot.rs"), "async fn cmd_snapshot_create("),
            &[
                "create_snapshot_core(",
                "drop(_vm_lock)",
                "inherit_working_set(&parent",
                "drop(_generation_locks)",
            ],
        );
    }

    /// A memory snapshot of a VM with volumes carries their inode tables on every backend
    /// (#1200, #1684): a clone restored without them answers an error for every inode the
    /// guest held through a volume. `cmd_snapshot_create` hands each backend's creator the
    /// hook that fetches the tables from the VM's fcvm process, each creator calls it while the
    /// VM is paused, and hands the tables it read to `stage_snapshot_files`, which writes them
    /// before `publish_snapshot_dir` renames the directory into place. No fake VMM can
    /// drive these functions, so the wiring is pinned by their source.
    #[test]
    fn every_memory_snapshot_backend_saves_the_volume_inode_tables_while_paused() {
        /// The text of the first call to `callee` in `body`, through its `.await`.
        fn call<'a>(name: &str, body: &'a str, callee: &str) -> &'a str {
            let start = body
                .find(callee)
                .unwrap_or_else(|| panic!("{name} does not call `{callee}`"));
            let end = body[start..]
                .find(".await")
                .unwrap_or_else(|| panic!("{name}'s call to `{callee}` is not awaited"));
            &body[start..start + end]
        }

        let create = body_of(include_str!("snapshot.rs"), "async fn cmd_snapshot_create(");
        let without_tables: Vec<&str> = ["create_snapshot_core(", "create_snapshot_ch("]
            .into_iter()
            .filter(|creator| {
                !call("cmd_snapshot_create", create, creator).contains("inode_tables")
            })
            .collect();
        assert!(
            without_tables.is_empty(),
            "cmd_snapshot_create does not hand the volumes' inode tables to {without_tables:?}"
        );

        let source = include_str!("common.rs");
        for signature in [
            "pub async fn create_snapshot_core(",
            "pub async fn create_snapshot_ch(",
        ] {
            let body = body_of(source, signature);
            assert!(
                !body.contains("atomic_replace_dir("),
                "{signature} publishes its directory without `publish_snapshot_dir`"
            );
            assert!(
                call(signature, body, "stage_snapshot_files(").contains("extra_files"),
                "{signature} does not hand its extra files to `stage_snapshot_files`"
            );
            // The tables must describe the inodes the saved guest holds, so they are captured
            // before the guest runs again: a resumed guest closes and forgets files at once
            // (#1684, gym_pairs_20: a clone's FLUSH named an inode the resumed source had
            // forgotten before its table was read). Their paths are read after the resume, so
            // the pause does not grow with the number of inodes held.
            assert_in_order(
                signature,
                body,
                &[
                    "reflink_disks_to_snapshot(",
                    "extra_files_while_paused(",
                    "let hypervisor_resume_result = match source_disposition",
                    "read_extra_files(extra_files_reader)",
                    "stage_snapshot_files(",
                    "publish_snapshot_dir(",
                ],
            );
        }
        // The boundary times the guest's pause; the tables' paths are read after the resume, so
        // their read is timed apart (a pbox run once charged 3.6 s of path reading to resume_ms).
        assert_in_order(
            "create_snapshot_core",
            body_of(source, "pub async fn create_snapshot_core("),
            &[
                "boundary.resume_ms = boundary.lap(boundary_started);",
                "\"snapshot boundary timings\"",
                "read_extra_files(extra_files_reader)",
            ],
        );
        assert_in_order(
            "stage_snapshot_files",
            body_of(source, "async fn stage_snapshot_files("),
            &["in extra_files", "\"config.json\""],
        );
    }

    /// A SIGKILLed snapshot create leaves its staging directory, with a memory image of up
    /// to the guest's size in it, so each creator records the directory for reclaim before
    /// it clears a leftover one or makes its own (`record_snapshot_staging`), and keeps the
    /// record for its whole body. Nothing else names the staging directory. No fake VMM can
    /// drive the creators, so this is pinned by their source;
    /// `a_sigkilled_snapshot_create_leaves_its_staging_directory_to_the_next_launch`
    /// (tests/test_reclaim.rs) kills a real one.
    #[test]
    fn every_snapshot_creator_records_its_staging_directory_before_making_it() {
        let source = include_str!("common.rs");
        for signature in [
            "pub async fn create_disk_only_snapshot_core(",
            "pub async fn create_snapshot_core(",
            "pub async fn create_snapshot_ch(",
        ] {
            assert_in_order(
                signature,
                body_of(source, signature),
                &[
                    "ensure_the_vms_disks_are_whole(disk_path, image_disk)?;",
                    "let _staging = record_snapshot_staging(",
                    "clear_staging(",
                    "create_dir_or_subvolume(",
                ],
            );
        }
        let production = &source[..source.find("\n#[cfg(test)]\nmod tests {").unwrap()];
        assert_eq!(
            production.matches(", \"creating\")").count(),
            4,
            "a function other than record_snapshot_staging_in and the three creators names a \
             snapshot's staging directory: record it there and list it here"
        );
    }

    /// A disk-only create arms its source guard before the freeze and stands it down only
    /// after its own unfreeze, so a create killed anywhere in between has its guest thawed
    /// by the guard (#1939). `killed_disk_only_create_thaws_its_source`
    /// (tests/test_lifecycle_interleave.rs) kills a real one at the failpoint named here.
    #[test]
    fn a_disk_only_create_is_guarded_from_its_freeze_to_its_unfreeze() {
        let source = include_str!("common.rs");
        let body = body_of(source, "pub async fn create_disk_only_snapshot_core(");
        assert_in_order(
            "create_disk_only_snapshot_core",
            body,
            &[
                "SourceGuard::spawn(",
                "source_guard.mark(super::snapshot_guard::FREEZE)",
                "let freeze_out =",
                "failpoint::hit_async(\"snapshot.disk_only.frozen\")",
                "let unfreeze_result =",
                "let disarmed = source_guard.disarm().await;",
                "captured?;",
            ],
        );
        assert_eq!(
            body.matches("source_guard.disarm().await").count(),
            2,
            "a way out of the freeze window that does not stand the guard down"
        );
    }

    /// A Cloud Hypervisor snapshot asks the guest for nothing except through
    /// `ChSnapshotGuest`, and a raw guest's asks nothing: no network boundary over fc-agent
    /// before the pause, no vsock reset bookkeeping, no reopen after the resume. A Windows
    /// guest is raw even with a vsock path at hand, and a Linux guest without one is refused.
    #[tokio::test]
    async fn a_raw_guests_snapshot_asks_nothing_of_the_guest() {
        let source = include_str!("common.rs");
        let create = body_of(source, "pub async fn create_snapshot_ch(");
        for direct in [
            "run_snapshot_network_command(",
            "resume_paused_source(",
            "record_vsock_reset_for_snapshot(",
            "run_fc_agent",
        ] {
            assert!(
                !create.contains(direct),
                "create_snapshot_ch calls `{direct}` without going through ChSnapshotGuest"
            );
        }
        assert_in_order(
            "create_snapshot_ch",
            create,
            &[
                "guest.prepare(",
                ".pause_vm()",
                ".snapshot_vm(",
                "reflink_disks_to_snapshot(",
                "guest\n        .record_pause(",
                "\"resuming Cloud Hypervisor VM after snapshot\"",
                "SnapshotSourceDisposition::Resume => guest\n            .resume(",
            ],
        );

        let mut state = make_vm_state("vm-raw", None);
        let vsock = Path::new("/srv/vm-raw/vsock.sock");
        assert!(matches!(
            ChSnapshotGuest::of(&state, Some(vsock)).unwrap(),
            ChSnapshotGuest::FcAgent {
                vsock_socket_path,
                source: SourceGuest::InUse,
            } if vsock_socket_path == vsock
        ));
        assert!(ChSnapshotGuest::of(&state, None).is_err());
        state.config.guest = crate::state::Guest::Windows;
        let raw = ChSnapshotGuest::of(&state, Some(vsock)).unwrap();
        assert!(matches!(raw, ChSnapshotGuest::Raw));
        // Nothing to reach: every step succeeds without a socket.
        raw.prepare("vm-raw").await.unwrap();
        raw.reopen_after_failed_prepare("vm-raw", &anyhow::anyhow!("prepare"))
            .await
            .unwrap();
        raw.resume("vm-raw").await.unwrap();

        // `snapshot create` reads the fc-agent socket only for a guest that runs fc-agent.
        let create_cmd = body_of(include_str!("snapshot.rs"), "async fn cmd_snapshot_create(");
        let read = create_cmd
            .find("recorded_vsock_socket_path(&fresh_state)")
            .expect("cmd_snapshot_create no longer reads the recorded vsock socket");
        let gate = create_cmd[..read]
            .rfind("if fresh_state.config.guest.runs_fc_agent()")
            .expect("the recorded vsock socket is read without asking whether fc-agent runs");
        assert!(
            read - gate < 120,
            "the vsock read is not inside the fc-agent gate"
        );
        assert!(create_cmd.contains("ChSnapshotGuest::of(&vm_state"));
    }

    /// A raw clone's namespace helper starts after the network's post-start (which adds the
    /// namespace's 10.0.2.1) and before the restored guest resumes.
    #[test]
    fn a_raw_restore_serves_the_helper_before_the_guest_resumes() {
        let body = body_of(
            include_str!("common.rs"),
            "pub async fn restore_from_snapshot_ch(",
        );
        assert_in_order(
            "restore_from_snapshot_ch",
            body,
            &[
                ".post_start(post_start_pid)",
                "NsHelper::start(",
                ".resume()",
            ],
        );
    }

    /// A whole new file is completed from the parent's for a VM that cannot say what it changed,
    /// and for `--full`. Confinement, a balloon, memory that maps a file (a restore from the file, or from a
    /// memory server in minor mode), a Firecracker without the field or without an answer, and a
    /// parent file that is not the store's own or has another length each rule it out. So does a
    /// reason for a difference, but not for `--full`.
    #[tokio::test]
    async fn a_whole_file_is_completed_from_the_parent_when_nothing_rules_it_out() {
        const TRACKED: &str = r#"{"balloon":null,"machine-config":{"track_dirty_pages":true}}"#;
        const UNTRACKED: &str = r#"{"balloon":null,"machine-config":{"track_dirty_pages":false}}"#;
        const BALLOON: &str = r#"{"balloon":{"amount_mib":0,"free_page_reporting":false},"machine-config":{"track_dirty_pages":false}}"#;
        const SERVED: &str = r#"{"balloon":null,"machine-config":{"track_dirty_pages":false,"mem_backend":{"backend_path":"/s","backend_type":"Uffd"}}}"#;
        const FILE: &str = r#"{"balloon":null,"machine-config":{"track_dirty_pages":false,"mem_backend":{"backend_path":"/m","backend_type":"File"}}}"#;
        const MINOR: &str = r#"{"balloon":null,"machine-config":{"track_dirty_pages":false,"mem_backend":{"backend_path":"/s","backend_type":"UffdMinor"}}}"#;
        const NEW: &str = r#"{"firecracker_version":"1.17.0-dev+fcvm.drive-overrides.save-base"}"#;
        const OLD: &str = r#"{"firecracker_version":"1.17.0-dev+fcvm.drive-overrides"}"#;
        const BYTES: u64 = 8192;

        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        let linked = dir.path().join("linked");
        std::fs::create_dir(&parent).unwrap();
        std::fs::create_dir(&linked).unwrap();
        let memory = parent.join("memory.bin");
        std::fs::write(&memory, vec![1u8; BYTES as usize]).unwrap();
        std::os::unix::fs::symlink(&memory, linked.join("memory.bin")).unwrap();
        let (diff, source) = (
            ParentMemory::DiffBase(&parent),
            ParentMemory::Source(&parent),
        );

        for (row, (version, config, parent, bytes, reason, whole)) in [
            (NEW, UNTRACKED, diff, BYTES, None, true),
            (NEW, UNTRACKED, diff, BYTES, Some("a reason"), false),
            (NEW, TRACKED, diff, BYTES, None, false),
            (NEW, BALLOON, diff, BYTES, None, false),
            (OLD, UNTRACKED, diff, BYTES, None, false),
            (NEW, UNTRACKED, diff, BYTES * 2, None, false),
            (
                NEW,
                UNTRACKED,
                ParentMemory::DiffBase(&linked),
                BYTES,
                None,
                false,
            ),
            (NEW, UNTRACKED, ParentMemory::Unused, BYTES, None, false),
            (NEW, TRACKED, source, BYTES, None, true),
            (NEW, UNTRACKED, source, BYTES, Some("a reason"), true),
            (NEW, BALLOON, source, BYTES, None, false),
            (OLD, TRACKED, source, BYTES, None, false),
            (NEW, SERVED, diff, BYTES, None, true),
            (NEW, SERVED, source, BYTES, None, true),
            (NEW, FILE, diff, BYTES, None, false),
            (NEW, FILE, source, BYTES, None, false),
            (NEW, MINOR, diff, BYTES, None, false),
            (NEW, MINOR, source, BYTES, None, false),
            ("not json", UNTRACKED, source, BYTES, None, false),
            (NEW, "not json", source, BYTES, None, false),
        ]
        .into_iter()
        .enumerate()
        {
            let socket = dir.path().join(format!("api-{row}.sock"));
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let app = axum::Router::new()
                .route(
                    "/version",
                    axum::routing::get(move || async move { version }),
                )
                .route(
                    "/vm/config",
                    axum::routing::get(move || async move { config }),
                );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = crate::firecracker::FirecrackerClient::new(socket).unwrap();
            let from =
                whole_file_from_parent(&client, parent, false, bytes, std::future::ready(reason))
                    .await
                    .ok();
            let confined =
                whole_file_from_parent(&client, parent, true, bytes, std::future::ready(reason))
                    .await
                    .ok();
            server.abort();
            assert_eq!(from, whole.then(|| memory.clone()), "row {row}");
            assert_eq!(confined, None, "row {row}, confined");
        }
    }

    /// `--consume-parent` of a VM whose memory maps a file (a restore from the file) is refused
    /// with the reason and the restore that can be consumed, and one served by fcvm's memory
    /// server in copy mode is not refused (#2722).
    #[tokio::test]
    async fn a_parent_that_cannot_be_consumed_is_refused_with_the_reason() {
        const FILE: &str = r#"{"balloon":null,"machine-config":{"track_dirty_pages":false,"mem_backend":{"backend_path":"/m","backend_type":"File"}}}"#;
        const SERVED: &str = r#"{"balloon":null,"machine-config":{"track_dirty_pages":false,"mem_backend":{"backend_path":"/s","backend_type":"Uffd"}}}"#;
        const NEW: &str = r#"{"firecracker_version":"1.17.0-dev+fcvm.drive-overrides.save-base"}"#;
        const BYTES: u64 = 8192;

        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(parent.join("memory.bin"), vec![1u8; BYTES as usize]).unwrap();
        for (row, config) in [FILE, SERVED].into_iter().enumerate() {
            let socket = dir.path().join(format!("api-{row}.sock"));
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let app = axum::Router::new()
                .route("/version", axum::routing::get(|| async { NEW }))
                .route(
                    "/vm/config",
                    axum::routing::get(move || async move { config }),
                );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = crate::firecracker::FirecrackerClient::new(socket).unwrap();
            let asked = ensure_parent_can_be_consumed(&client, &parent, false, BYTES).await;
            server.abort();
            if config == FILE {
                let error = format!("{:#}", asked.unwrap_err());
                assert!(error.contains("its memory maps a file"), "{error}");
                assert!(error.contains("FCVM_UFFD_MODE=copy"), "{error}");
                assert!(!error.contains("the log says why"), "{error}");
            } else {
                asked.unwrap();
            }
        }
    }

    /// A clone that has touched little of a large parent is saved as a difference, and so is one
    /// whose store has no room, or whose memory cannot be read.
    #[test]
    fn a_difference_is_better_for_a_vm_with_little_memory_or_a_store_without_room() {
        const GIB: u64 = 1 << 30;
        let whole =
            |vm, parent, free| why_a_difference_is_better(vm, parent, free, 128 * GIB).is_none();
        let free = Some(500 * GIB);
        assert!(whole(Some(33 * GIB), Some(68 * GIB), free));
        assert!(whole(Some(10 * GIB), Some(80 * GIB), free));
        assert!(!whole(Some(10 * GIB - 1), Some(80 * GIB), free));
        assert!(!whole(Some(GIB), Some(78 * GIB), free));
        assert!(!whole(Some(33 * GIB), Some(68 * GIB), Some(127 * GIB)));
        assert!(whole(Some(33 * GIB), Some(68 * GIB), None));
        assert!(!whole(None, Some(68 * GIB), free));
        assert!(!whole(Some(33 * GIB), None, free));
    }

    /// Memory that a process touches counts as its own, and a process that is gone has no answer.
    #[test]
    fn a_process_has_the_memory_it_touched() {
        const BYTES: usize = 64 << 20;
        // Without the black boxes an optimised build leaves out memory that nothing reads.
        let mut held = vec![1u8; BYTES];
        std::hint::black_box(&mut held);
        let bytes = process_memory_bytes(std::process::id()).expect("this process has memory");
        std::hint::black_box(&held);
        assert!(bytes >= BYTES as u64, "{bytes} bytes");
        drop(held);
        assert_eq!(process_memory_bytes(u32::MAX), None);
    }

    /// Firecracker's refusal of the parent's file is told from a save that failed: only after
    /// the refusal is the VM saved without the file.
    #[test]
    fn a_refusal_of_the_parents_memory_is_not_a_failed_save() {
        let refused = anyhow::anyhow!(
            "Create snapshot error: Cannot take absent pages from base_mem_file_path: guest \
             memory is not all anonymous memory of the boot"
        );
        assert!(refused_the_parents_memory(
            &refused.context("creating Firecracker snapshot")
        ));
        assert!(!refused_the_parents_memory(&anyhow::anyhow!(
            "Create snapshot error: Cannot write memory file: No space left on device"
        )));
    }

    /// A memory snapshot is not taken of a VM whose guest left its balloon device
    /// inactive. `snapshot_balloon_device` is the read `create_snapshot_core` makes
    /// with the VM paused. It reads the statistics of a device with free page
    /// reporting. A device that holds memory, or whose guest has sent statistics,
    /// is active and is sent nothing. Any other is sent the target just read, and
    /// Firecracker's refusal of that comes back as the error that names the flag
    /// and the known causes, so the caller skips the save. A device the guest
    /// brought up is returned for the record. A device without free page reporting
    /// is sent nothing: a guest's refusal of the feature cannot have left it
    /// inactive.
    #[tokio::test]
    async fn a_memory_snapshot_refuses_a_reporting_balloon_the_guest_left_inactive() {
        use crate::firecracker::BalloonDevice;
        const REPORTING: &str = r#"{"balloon":{"amount_mib":96,"deflate_on_oom":true,"free_page_reporting":true},"drives":[]}"#;
        const PLAIN: &str = r#"{"balloon":{"amount_mib":96,"deflate_on_oom":true,"free_page_reporting":false},"drives":[]}"#;
        const INACTIVE: (hyper::StatusCode, &str) = (
            hyper::StatusCode::BAD_REQUEST,
            r#"{"fault_message":"Balloon update error: Balloon: Device not activated yet."}"#,
        );
        const ACTIVE: (hyper::StatusCode, &str) = (hyper::StatusCode::NO_CONTENT, "");
        // The statistics of a balloon that holds nothing, and of one the guest has
        // inflated to 64 MiB.
        const EMPTY: &str =
            r#"{"target_pages":24576,"actual_pages":0,"target_mib":96,"actual_mib":0}"#;
        const HELD: &str =
            r#"{"target_pages":24576,"actual_pages":16384,"target_mib":96,"actual_mib":64}"#;
        // A balloon that holds nothing, whose guest has sent its memory counters.
        const HEARD: &str = r#"{"target_pages":24576,"actual_pages":0,"target_mib":96,"actual_mib":0,"free_memory":536870912,"total_memory":1073741824}"#;
        // The three requests as the fake VMM below writes them down.
        const READ: &str = "GET /vm/config ";
        const SIZE: &str = "GET /balloon/statistics ";
        const TEST: &str = r#"PATCH /balloon {"amount_mib":96}"#;

        // What `snapshot_balloon_device` returns from a VMM that answers
        // `PATCH /balloon` with `patch`, `GET /balloon/statistics` with `stats` and
        // everything else with `config`, and the requests that VMM saw: method,
        // path and body.
        async fn asked(
            config: &'static str,
            stats: &'static str,
            patch: (hyper::StatusCode, &'static str),
        ) -> (Result<Option<BalloonDevice>>, Vec<String>) {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("api.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let (seen, mut requests) = tokio::sync::mpsc::unbounded_channel();
            let app = axum::Router::new().fallback(
                move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
                    let seen = seen.clone();
                    async move {
                        seen.send(format!("{method} {} {body}", uri.path()))
                            .unwrap();
                        if method == axum::http::Method::PATCH && uri.path() == "/balloon" {
                            patch
                        } else if uri.path() == "/balloon/statistics" {
                            (hyper::StatusCode::OK, stats)
                        } else {
                            (hyper::StatusCode::OK, config)
                        }
                    }
                },
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = crate::firecracker::FirecrackerClient::new(socket).unwrap();
            let device = snapshot_balloon_device(&client).await;
            server.abort();
            let mut saw = Vec::new();
            while let Ok(request) = requests.try_recv() {
                saw.push(request);
            }
            (device, saw)
        }

        let (device, saw) = asked(REPORTING, EMPTY, INACTIVE).await;
        let refused = match device {
            Err(error) => format!("{error:#}"),
            Ok(device) => panic!(
                "a snapshot of a VM whose guest left its reporting balloon inactive is not \
                 refused: the read returned {device:?} after the requests {saw:?}"
            ),
        };
        for part in [
            "--free-page-reporting",
            "init_on_free",
            "Device not activated yet",
        ] {
            assert!(refused.contains(part), "no `{part}` in: {refused}");
        }
        assert_eq!(saw, [READ, SIZE, TEST], "an inactive reporting device");

        let (device, saw) = asked(REPORTING, EMPTY, ACTIVE).await;
        assert_eq!(
            device.unwrap(),
            Some(BalloonDevice {
                target_mib: 96,
                free_page_reporting: true,
            })
        );
        assert_eq!(saw, [READ, SIZE, TEST], "an active reporting device");

        // A balloon that holds memory was inflated by the guest's driver, so the
        // device is active and it is sent nothing. This VMM would refuse a PATCH.
        let (device, saw) = asked(REPORTING, HELD, INACTIVE).await;
        assert_eq!(
            device.unwrap(),
            Some(BalloonDevice {
                target_mib: 96,
                free_page_reporting: true,
            })
        );
        assert_eq!(saw, [READ, SIZE], "a reporting device that holds memory");

        // A device whose guest has sent statistics has served a queue, so it is
        // active whatever its balloon holds, and it is sent nothing. A balloon
        // deflated to nothing under memory pressure is this case: a PATCH would
        // make its guest inflate it again.
        let (device, saw) = asked(REPORTING, HEARD, INACTIVE).await;
        assert_eq!(
            device.unwrap(),
            Some(BalloonDevice {
                target_mib: 96,
                free_page_reporting: true,
            })
        );
        assert_eq!(
            saw,
            [READ, SIZE],
            "a reporting device that holds nothing and whose guest has sent statistics"
        );

        let (device, saw) = asked(PLAIN, EMPTY, INACTIVE).await;
        assert_eq!(
            device.unwrap(),
            Some(BalloonDevice {
                target_mib: 96,
                free_page_reporting: false,
            })
        );
        assert_eq!(saw, [READ], "a device without free page reporting");
    }

    /// A Cloud Hypervisor restore sets the run's balloon target on the restored, paused VM
    /// (`vm.resize`) before it resumes it, as a Firecracker restore sets it on the loaded VM,
    /// so runs at different targets share one pre-start snapshot (#806).
    #[test]
    fn a_cloud_hypervisor_restore_sets_the_balloon_target_before_it_resumes() {
        let source = include_str!("common.rs");
        let start = source
            .find("pub async fn restore_from_snapshot_ch(")
            .expect("no Cloud Hypervisor restore");
        let end = source[start..]
            .find("pub fn build_snapshot_config(")
            .expect("build_snapshot_config no longer follows the Cloud Hypervisor restore");
        let body = &source[start..start + end];
        let set = body
            .find("backend.set_balloon_target(target_mib)")
            .expect("the Cloud Hypervisor restore does not set the balloon target");
        let resumed = body[set..]
            .find(".resume()")
            .expect("the Cloud Hypervisor restore does not resume after setting the target");
        assert!(resumed > 0);
        // The clone's state is its balloon record, which a snapshot of it copies: it must name
        // the target the run set, not the one the restored snapshot recorded.
        assert!(
            body[set..set + resumed].contains("vm_state.config.balloon_mib = Some(target_mib);"),
            "the Cloud Hypervisor restore leaves the snapshot's balloon target in the clone's state"
        );
    }

    #[test]
    fn test_build_snapshot_config_paths() {
        let state = make_vm_state("vm-AAA", None);
        let config = build_snapshot_config(
            &state,
            "key",
            SnapshotType::System,
            Path::new("/mnt/snap/key"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        assert_eq!(config.memory_path, Path::new("/mnt/snap/key/memory.bin"));
        assert_eq!(config.vmstate_path, Path::new("/mnt/snap/key/vmstate.bin"));
        assert_eq!(config.disk_path, Path::new("/mnt/snap/key/disk/disk.raw"));
    }

    #[test]
    fn snapshot_records_the_firecracker_binary_the_vm_runs_on() {
        let mut state = make_vm_state("vm-AAA", None);
        state.config.firecracker_bin = Some(PathBuf::from("/fc/firecracker-default-abc.bin"));
        let config = build_snapshot_config(
            &state,
            "key",
            SnapshotType::User,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        assert_eq!(
            config.metadata.firecracker_bin,
            Some(PathBuf::from("/fc/firecracker-default-abc.bin"))
        );
    }

    /// What the Firecracker pinned from upstream main says for a snapshot of another layout:
    /// one an earlier build wrote (no layout mark) and one a build of the chain with another
    /// layout number wrote. Both are refused before anything is decoded, and both get the
    /// re-create hint when the binary is not the one the snapshot recorded.
    #[test]
    fn a_snapshot_of_another_layout_gets_the_recreate_hint() {
        let bin = Path::new("/fc/firecracker-default-new.bin");
        for refusal in [
            "Invalid data version: the snapshot has no layout mark, so another Firecracker \
             build wrote it",
            "Invalid data version: the snapshot's state has layout 2 and this build reads \
             layout 1",
        ] {
            let error = anyhow::anyhow!(
                "Firecracker API error: 400 Bad Request - {{\"fault_message\":\"Load snapshot \
                 error: Failed to restore from snapshot: Failed to get snapshot state from \
                 file: Failed to load snapshot state from file: {refusal}\"}}"
            )
            .context("loading snapshot");
            for choice in [
                FirecrackerChoice::NotRecorded,
                FirecrackerChoice::RecordedMissing(PathBuf::from("/fc/older.bin")),
            ] {
                let hint = choice
                    .load_failure_hint(&error, bin)
                    .unwrap_or_else(|| panic!("no hint for {refusal:?} under {choice:?}"));
                assert!(hint.contains("re-create the snapshot"), "{hint}");
                assert!(hint.contains("--firecracker-bin"), "{hint}");
            }
            assert_eq!(
                FirecrackerChoice::Recorded.load_failure_hint(&error, bin),
                None
            );
        }
    }

    #[test]
    fn load_failure_hint_names_the_cause_only_for_a_version_rejection_on_an_unrecorded_binary() {
        let bin = Path::new("/fc/firecracker-default-newer.bin");
        let rejected = anyhow::anyhow!(
            "Firecracker API error: 400 Bad Request - {{\"fault_message\":\"Load snapshot error: \
             Failed to restore from snapshot: Invalid data version: 11.0.0\"}}"
        )
        .context("loading snapshot");
        // What v1.17.0 reports for a format 11 snapshot: its bytes fail to decode
        // before the version check runs.
        let undecodable = anyhow::anyhow!(
            "Firecracker API error: 400 Bad Request - {{\"fault_message\":\"Load snapshot error: \
             Failed to restore from snapshot: Failed to get snapshot state from file: Failed to \
             load snapshot state from file: An error occurred during bitcode serialization: \
             bitcode error\"}}"
        )
        .context("loading snapshot");
        let other = anyhow::anyhow!(
            "Firecracker API error: 400 Bad Request - {{\"fault_message\":\"Load snapshot error: \
             No such file or directory\"}}"
        )
        .context("loading snapshot");
        let hint = FirecrackerChoice::NotRecorded
            .load_failure_hint(&rejected, bin)
            .unwrap();
        for expected in [
            "predates recorded binaries",
            "older Firecracker",
            "re-create the snapshot",
            "--firecracker-bin",
            "/fc/firecracker-default-newer.bin",
        ] {
            assert!(hint.contains(expected), "missing {expected:?} in {hint}");
        }
        assert_eq!(
            FirecrackerChoice::NotRecorded.load_failure_hint(&other, bin),
            None
        );
        assert!(
            FirecrackerChoice::NotRecorded
                .load_failure_hint(&undecodable, bin)
                .is_some(),
            "a snapshot the binary cannot decode must get the hint"
        );
        let missing = FirecrackerChoice::RecordedMissing(PathBuf::from("/fc/older.bin"))
            .load_failure_hint(&rejected, bin)
            .unwrap();
        assert!(missing.contains("/fc/older.bin"), "{missing}");
        assert_eq!(
            FirecrackerChoice::Recorded.load_failure_hint(&rejected, bin),
            None
        );
        assert_eq!(
            FirecrackerChoice::Requested.load_failure_hint(&rejected, bin),
            None
        );
    }

    /// An executable that answers `--version` like Firecracker, for tests that
    /// resolve a binary through find_firecracker.
    fn fake_firecracker(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("firecracker-fake.bin");
        std::fs::write(&path, "#!/bin/sh\necho 'Firecracker v1.17.0'\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// find_firecracker's minimum-version check treats a pre-release of the minimum
    /// as older than it: a -dev build can predate what the release shipped.
    #[test]
    fn find_firecracker_rejects_a_prerelease_of_the_minimum_version() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let reporting = |name: &str, version: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\necho 'Firecracker v{version}'\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            find_firecracker_with_version(&RuntimeConfig {
                firecracker_bin: Some(path),
                ..Default::default()
            })
        };
        let (major, minor, patch) = MIN_FIRECRACKER_VERSION;
        let minimum = format!("{major}.{minor}.{patch}");

        let error = reporting("prerelease", &format!("{minimum}-dev"))
            .expect_err("a pre-release of the minimum version must be rejected");
        assert!(
            format!("{error:#}").contains(&format!("{minimum} (pre-release) is too old")),
            "{error:#}"
        );
        assert!(
            reporting("release", &minimum).is_ok(),
            "the minimum release itself must pass"
        );
        assert!(
            reporting("newer", &format!("{major}.{}.0", minor + 1)).is_ok(),
            "a newer release must pass"
        );
    }

    /// The minimum Firecracker is the first whose balloon has free page reporting.
    /// Its `GET /vm/config` reply says whether the device reports free pages, and
    /// every snapshot and restore of a VM with a balloon reads that member. An
    /// older build's reply has none and its `PUT /balloon` refuses the switch, so
    /// it is refused here, before any VM runs on it.
    #[test]
    fn firecracker_before_free_page_reporting_is_too_old() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let reporting = |name: &str, version: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\necho 'Firecracker v{version}'\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            find_firecracker_with_version(&RuntimeConfig {
                firecracker_bin: Some(path),
                ..Default::default()
            })
        };
        let refused = match reporting("before", "1.13.1") {
            Err(error) => format!("{error:#}"),
            Ok((_, version)) => panic!(
                "Firecracker 1.13.1, whose balloon has no free page reporting, is accepted: \
                 {version:?}"
            ),
        };
        for part in ["1.13.1 is too old", "Minimum required: 1.14.0"] {
            assert!(refused.contains(part), "no `{part}` in: {refused}");
        }
        assert!(
            reporting("first", "1.14.0").is_ok(),
            "1.14.0, the first release with free page reporting, must pass"
        );
    }

    /// The mock Firecracker's version has to pass the minimum check: CI's fc-mock
    /// job runs fcvm with the mock as its Firecracker. The mock is another crate,
    /// so this reads the line of its source that prints the version.
    #[test]
    fn the_mock_firecracker_reports_a_version_fcvm_accepts() {
        let source = include_str!("../../fc-mock/src/main.rs");
        let printed = source
            .lines()
            .find(|line| line.contains("\"Firecracker v"))
            .expect("fc-mock/src/main.rs prints no Firecracker version");
        let version = parse_firecracker_version(printed).unwrap();
        assert!(
            version.at_least(MIN_FIRECRACKER_VERSION),
            "the mock prints {printed:?}, which fcvm refuses: its minimum is {MIN_FIRECRACKER_VERSION:?} \
             and a suffixed version is a pre-release"
        );
    }

    /// The restore writer: a clone's state records the binary its restore runs on.
    #[test]
    fn restore_records_the_firecracker_it_runs_on_in_the_clone_state() {
        let dir = tempfile::tempdir().unwrap();
        let firecracker = fake_firecracker(dir.path());
        let runtime = RuntimeConfig {
            firecracker_bin: Some(firecracker.clone()),
            ..Default::default()
        };
        let mut state = make_vm_state("vm-clone", Some("vm-source"));
        let (used, version) =
            restore_firecracker_bin(&runtime, &FirecrackerChoice::Recorded, &mut state).unwrap();
        assert_eq!(used, firecracker);
        assert_eq!(version.release, (1, 17, 0));
        assert_eq!(state.config.firecracker_bin, Some(firecracker));
    }

    /// A VM booted before VmConfig recorded its binary still gets one recorded: the
    /// executable its Firecracker process runs.
    #[test]
    fn snapshot_records_the_executable_the_firecracker_process_runs() {
        let state = make_vm_state("vm-booted-before-recording", None);
        assert_eq!(state.config.firecracker_bin, None);
        let mut process = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let expected = std::fs::canonicalize(which::which("sleep").unwrap()).unwrap();
        // spawn() can return while /proc/<pid>/exe still names this test binary:
        // under the full suite on a loaded host the read below saw it on both tries.
        // The VMM a snapshot records has been running for seconds, so wait for the exec.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::fs::read_link(format!("/proc/{}/exe", process.id()))
            .ok()
            .as_deref()
            != Some(expected.as_path())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let config = build_snapshot_config(
            &state,
            "key",
            SnapshotType::User,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            Some(process.id()),
        );
        let _ = process.kill();
        let _ = process.wait();
        assert_eq!(config.unwrap().metadata.firecracker_bin, Some(expected));
    }

    #[test]
    fn snapshot_records_no_firecracker_for_a_cloud_hypervisor_vm() {
        let mut state = make_vm_state("vm-ch", None);
        state.config.hypervisor = crate::hypervisor::Backend::CloudHypervisor;
        assert_eq!(
            snapshot_firecracker_bin(&state, Some(std::process::id())),
            None
        );
    }

    /// A snapshot of a Cloud Hypervisor VM records its VMM's build or is not written: one
    /// with no record is refused by every restore, and `snapshot create --stop` would have
    /// stopped the VM to write it. The executable replaced under a running VMM (a rebuild of
    /// the pinned commit) and one that does not answer `--version` both fail the create. A
    /// Firecracker VM records none and is not asked.
    #[test]
    fn a_ch_snapshot_whose_build_cannot_be_named_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cloud-hypervisor-old.bin");
        let mut vmm = spawn_running_copy_of_sh(&path);
        std::fs::remove_file(&path).unwrap();
        let mut state = make_vm_state("vm-ch", None);
        state.config.hypervisor = crate::hypervisor::Backend::CloudHypervisor;
        let error = build_snapshot_config(
            &state,
            "key",
            SnapshotType::User,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            Some(vmm.id()),
        )
        .expect_err("a snapshot with no build recorded was configured");
        vmm.kill().unwrap();
        vmm.wait().unwrap();
        assert!(
            format!("{error:#}").contains("was replaced after it started"),
            "{error:#}"
        );

        let bin = Path::new("/assets/cloud-hypervisor/cloud-hypervisor-abc.bin");
        let silent = ch_version_for_snapshot(bin, None).unwrap_err();
        assert!(
            format!("{silent:#}").contains("failed `--version`"),
            "{silent:#}"
        );
        assert_eq!(
            ch_version_for_snapshot(bin, Some("cloud-hypervisor v1".to_string())).unwrap(),
            "cloud-hypervisor v1"
        );

        let firecracker = make_vm_state("vm-fc", None);
        assert_eq!(
            snapshot_cloud_hypervisor_version(&firecracker, Some(std::process::id())).unwrap(),
            None
        );
    }

    /// Copy `sh` to `path`, run the copy, and return once the copy is running.
    ///
    /// `Command::spawn` returns before the child's /proc/<pid>/exe names `path`.
    /// std spawns with posix_spawn, a CLONE_VM | CLONE_VFORK child running in this
    /// process's memory map, and the kernel lets the parent go at the start of
    /// exec_mmap (exec_mm_release), before it takes the old map's mmap lock and sets
    /// the child's mm to the new one. A read of the child's exe link in that window
    /// returns this test binary. Waiting for a line the copy prints itself puts the
    /// read after the exec has finished. The copy keeps running until its stdin
    /// closes or it is killed.
    fn spawn_running_copy_of_sh(path: &Path) -> std::process::Child {
        use std::io::BufRead;
        use std::os::unix::fs::PermissionsExt;
        std::fs::copy(which::which("sh").unwrap(), path).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = std::process::Command::new(path)
            .args(["-c", "echo running; read _"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(
            line,
            "running\n",
            "the copy of sh at {} did not start",
            path.display()
        );
        child
    }

    /// Threads that map and unmap memory contend for this process's mmap lock, which
    /// a posix_spawn child takes after the parent is let go and before its exe link
    /// names the new image. With spawn_running_copy_of_sh returning straight after
    /// `Command::spawn`, without waiting for the copy's line, 19 and 4 of the 300
    /// reads below named this test binary in two runs.
    #[test]
    fn a_running_copy_of_sh_names_its_own_image_under_mmap_lock_contention() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sh-copy.bin");
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let churn: Vec<_> = (0..4)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        // SAFETY: maps and unmaps a private anonymous region this
                        // thread owns; nothing else refers to it.
                        unsafe {
                            let len = 1 << 20;
                            let region = libc::mmap(
                                std::ptr::null_mut(),
                                len,
                                libc::PROT_READ | libc::PROT_WRITE,
                                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_POPULATE,
                                -1,
                                0,
                            );
                            assert_ne!(region, libc::MAP_FAILED);
                            libc::munmap(region, len);
                        }
                    }
                })
            })
            .collect();
        let mut wrong = Vec::new();
        for _ in 0..300 {
            let mut child = spawn_running_copy_of_sh(&path);
            let exe = std::fs::read_link(format!("/proc/{}/exe", child.id())).unwrap();
            let _ = child.kill();
            let _ = child.wait();
            if exe != path {
                wrong.push(exe);
            }
        }
        stop.store(true, Ordering::Relaxed);
        for thread in churn {
            thread.join().unwrap();
        }
        assert!(
            wrong.is_empty(),
            "{} of 300 reads of the child's exe link did not name {}: {:?}",
            wrong.len(),
            path.display(),
            wrong.first()
        );
    }

    /// A binary rebuilt at the same path while the VM runs: the path the state recorded
    /// at launch now names a different file than the one writing the snapshot.
    #[test]
    fn snapshot_records_no_firecracker_when_the_running_binary_was_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("firecracker-rebuilt.bin");
        let mut process = spawn_running_copy_of_sh(&path);
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"a different build").unwrap();
        let mut state = make_vm_state("vm-rebuilt-under-it", None);
        state.config.firecracker_bin = Some(path.clone());
        let config = build_snapshot_config(
            &state,
            "key",
            SnapshotType::User,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            Some(process.id()),
        );
        let _ = process.kill();
        let _ = process.wait();
        assert_eq!(
            config.unwrap().metadata.firecracker_bin,
            None,
            "the recorded path now names a different file than the running binary"
        );
    }

    #[test]
    fn an_overridden_vsock_gets_no_redirect_pair_and_skips_the_layout_checks() {
        let disk_dirs = vec![PathBuf::from("/runtime/source-vm")];
        let clone = Path::new("/runtime/clone");
        let target = Path::new("/srv/custom-vsock");
        let only_disks = vec![(
            PathBuf::from("/runtime/source-vm"),
            PathBuf::from("/runtime/clone"),
        )];
        // A vsock dir nested inside a disk dir: refused while the vsock is redirected,
        // harmless once the load overrides the vsock path.
        let nested = Path::new("/runtime/source-vm/custom/vsock.sock");
        assert!(build_clone_mount_redirects(&disk_dirs, nested, clone, target, true).is_err());
        assert_eq!(
            build_clone_mount_redirects(&disk_dirs, nested, clone, target, false).unwrap(),
            only_disks
        );
        // A vsock colocated with the disks gets no split pair either.
        let colocated = Path::new("/runtime/source-vm/vsock.sock");
        assert_eq!(
            build_clone_mount_redirects(&disk_dirs, colocated, clone, target, false).unwrap(),
            only_disks
        );
    }

    /// A Firecracker that does not know the field refuses the whole load for it, and the VM starts
    /// without the list as well.
    #[test]
    fn a_list_of_pages_goes_only_to_a_firecracker_that_takes_one() {
        let sent = |prefault: Option<&Prefault>, version| {
            prefault_to_send(prefault, parse_firecracker_version(version).unwrap()).unwrap()
        };
        let (copy, map) = (prefault_of(false), prefault_of(true));
        let list = Some(copy.list.display().to_string());
        let takes = "Firecracker v1.19.0-dev+fcvm.prefault.mem-map.prefault-list";
        let maps = &format!("{takes}.prefault-map");
        assert_eq!(sent(Some(&copy), takes), (list.clone(), None));
        assert_eq!(sent(Some(&map), takes), (list.clone(), None));
        assert_eq!(sent(Some(&copy), maps), (list.clone(), None));
        assert_eq!(sent(Some(&map), maps), (list, Some(true)));
        assert_eq!(sent(None, maps), (None, None));
        for other in [
            "Firecracker v1.19.0-dev+fcvm.prefault.mem-map",
            "Firecracker v1.19.0",
        ] {
            assert_eq!(sent(Some(&map), other), (None, None), "{other}");
            let overlay = Prefault {
                wait: true,
                ..prefault_of(false)
            };
            let vmm = parse_firecracker_version(other).unwrap();
            let refused = format!("{:#}", prefault_to_send(Some(&overlay), vmm).unwrap_err());
            assert!(refused.contains("does not wait"), "{refused}");
        }
    }

    #[tokio::test]
    async fn api_socket_peer_pid_names_the_listening_process() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("api.sock");
        let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
        assert_eq!(api_socket_peer_pid(&socket).await, Some(std::process::id()));
        assert_eq!(
            api_socket_peer_pid(&dir.path().join("missing.sock")).await,
            None
        );
    }

    #[test]
    fn restore_overrides_the_vsock_path_where_firecracker_supports_it() {
        let clone = Path::new("/mnt/fcvm-btrfs/vm-disks/vm-clone/vsock.sock");
        let expected = Some(crate::firecracker::api::VsockOverride {
            uds_path: clone.display().to_string(),
        });
        // The previous default build reports 1.17.0-dev and takes the field.
        for takes in [
            "Firecracker v1.17.0",
            "Firecracker v1.17.0-dev",
            "Firecracker v1.16.0",
        ] {
            let version = parse_firecracker_version(takes).unwrap();
            assert_eq!(
                snapshot_load_vsock_override(version, clone),
                expected,
                "{takes}"
            );
        }
        // A 1.16.0 pre-release can predate the change, and 1.15 rejects the field.
        for refuses in ["Firecracker v1.16.0-dev", "Firecracker v1.15.2"] {
            let version = parse_firecracker_version(refuses).unwrap();
            assert_eq!(
                snapshot_load_vsock_override(version, clone),
                None,
                "{refuses}"
            );
        }
    }

    #[test]
    fn a_clone_restored_with_an_override_records_its_own_vsock_path_as_the_source() {
        let ancestor = Path::new("/mnt/fcvm-btrfs/vm-disks/vm-source/vsock.sock");
        let clone = crate::firecracker::api::VsockOverride {
            uds_path: "/mnt/fcvm-btrfs/vm-disks/vm-clone/vsock.sock".to_string(),
        };
        assert_eq!(
            restored_vsock_source_path(Some(&clone), ancestor),
            PathBuf::from("/mnt/fcvm-btrfs/vm-disks/vm-clone/vsock.sock")
        );
        assert_eq!(restored_vsock_source_path(None, ancestor), ancestor);
    }

    /// Only an ejc3/firecracker build that says so in its build metadata takes
    /// `--numa-balancing-after-secs`; an older build or upstream would refuse the flag and
    /// not start.
    #[test]
    fn the_version_says_whether_firecracker_takes_a_write_set() {
        for takes in [
            "Firecracker v1.17.0+fcvm.drive-overrides.numa-window.write-set\n",
            "Firecracker v1.17.0+fcvm.drive-overrides.numa-window.write-set.fuzzing",
        ] {
            assert!(
                parse_firecracker_version(takes).unwrap().write_set,
                "{takes}"
            );
        }
        for other in [
            "Firecracker v1.17.0+fcvm.drive-overrides.numa-window",
            "Firecracker v1.17.0+other.write-set",
            "Firecracker v1.17.0",
        ] {
            assert!(
                !parse_firecracker_version(other).unwrap().write_set,
                "{other}"
            );
        }
    }

    /// Differential check: the hand-written `parse_firecracker_version` matches the exact
    /// grammar of the reference regex without calling `Regex::new`.
    #[test]
    fn parse_firecracker_version_matches_reference_regex() {
        let re = regex::Regex::new(r"v?(\d+)\.(\d+)\.(\d+)(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?")
            .unwrap();
        let reference = |output: &str| -> Result<FirecrackerVersion> {
            let caps = re
                .captures(output)
                .context("could not parse Firecracker version from output")?;
            let major: u32 = caps[1].parse()?;
            let minor: u32 = caps[2].parse()?;
            let patch: u32 = caps[3].parse()?;
            let build: Vec<&str> = caps
                .get(5)
                .map(|b| b.as_str()[1..].split('.').collect())
                .unwrap_or_default();
            Ok(FirecrackerVersion {
                release: (major, minor, patch),
                prerelease: caps.get(4).is_some(),
                drive_overrides: build.first() == Some(&"fcvm")
                    && build.contains(&"drive-overrides"),
                numa_window: build.first() == Some(&"fcvm") && build.contains(&"numa-window"),
                write_set: build.first() == Some(&"fcvm") && build.contains(&"write-set"),
                tap_fd: build.first() == Some(&"fcvm") && build.contains(&"tap-fd"),
                block_queues: build.first() == Some(&"fcvm") && build.contains(&"block-queues"),
                disk_arrival: build.first() == Some(&"fcvm") && build.contains(&"disk-arrival"),
                save_base: build.first() == Some(&"fcvm") && build.contains(&"save-base"),
                prefault: build.first() == Some(&"fcvm") && build.contains(&"prefault"),
                mem_map: build.first() == Some(&"fcvm") && build.contains(&"mem-map"),
                prefault_list: build.first() == Some(&"fcvm") && build.contains(&"prefault-list"),
                prefault_map: build.first() == Some(&"fcvm") && build.contains(&"prefault-map"),
                copy_ahead: build.first() == Some(&"fcvm") && build.contains(&"copy-ahead"),
                free_ranges: build.first() == Some(&"fcvm") && build.contains(&"free-ranges"),
            })
        };

        let cases = [
            "",
            "no version here",
            "v1.2",
            "v1.2.",
            "1.2.3",
            "v1.2.3",
            "vv1.2.3",
            "Firecracker v1.14.0\n",
            "Firecracker v1.17.0-dev+fcvm.drive-overrides.numa-window.write-set.tap-fd.block-queues\n",
            "Firecracker v1.17.0+fcvm.drive-overrides\n",
            "Firecracker v1.17.0+fcvm.block-queues.disk-arrival\n",
            "Firecracker v1.17.0+fcvm.block-queues.prefault\n",
            "Firecracker v1.17.0+other.prefault\n",
            "Firecracker v1.17.0-rc.1-2+fcvm.tap-fd\n",
            "Firecracker v1.17.0-\n",
            "Firecracker v1.17.0+\n",
            "Firecracker v1.17.0-dev+\n",
            "prefix 1.2.3.4 suffix",
            "utf8 café v2.0.1-alpha+fcvm.block-queues end",
            "99999999999999999999.1.2 v1.2.3",
            "a.b.c v0.0.0+other.fcvm.tap-fd",
        ];
        for case in cases {
            assert_eq!(
                parse_firecracker_version(case).ok(),
                reference(case).ok(),
                "mismatch on input {case:?}"
            );
        }
    }

    #[test]
    fn the_version_says_whether_firecracker_takes_the_numa_window() {
        for takes in [
            "Firecracker v1.17.0+fcvm.drive-overrides.numa-window\n",
            "Firecracker v1.17.0+fcvm.drive-overrides.numa-window.fuzzing",
        ] {
            assert!(
                parse_firecracker_version(takes).unwrap().numa_window,
                "{takes}"
            );
        }
        for other in [
            "Firecracker v1.17.0",
            "Firecracker v1.17.0+fcvm.drive-overrides",
            "Firecracker v1.17.0+other.numa-window",
        ] {
            assert!(
                !parse_firecracker_version(other).unwrap().numa_window,
                "{other}"
            );
        }
    }

    /// A Firecracker that does not wait for a disk's missing pieces would read zeros for them,
    /// so a restore on one is refused before it takes the disk.
    #[test]
    fn a_restore_on_an_arriving_disk_needs_a_vmm_that_waits() {
        let dir = tempfile::tempdir().unwrap();
        let disks = dir.path().join("disk");
        std::fs::create_dir(&disks).unwrap();
        let (root, image) = (disks.join("disk.raw"), dir.path().join("image"));
        let small = disks.join("disk-dir-0.raw");
        for arriving in [&root, &small, &image] {
            arriving_disk_needs_a_vmm_that_waits(&root, Some(&image), false).unwrap();
            let table = crate::storage::arrival::table_of(arriving);
            std::fs::write(&table, "table").unwrap();
            arriving_disk_needs_a_vmm_that_waits(&root, Some(&image), true).unwrap();
            let error = arriving_disk_needs_a_vmm_that_waits(&root, Some(&image), false)
                .unwrap_err()
                .to_string();
            assert!(error.contains("disk-arrival"), "{error}");
            assert!(error.contains(arriving.to_str().unwrap()), "{error}");
            std::fs::remove_file(&table).unwrap();
        }
        let source = include_str!("common.rs");
        for restore in [
            "pub async fn restore_from_snapshot(",
            "pub async fn restore_from_snapshot_ch(",
        ] {
            let body = body_of(source, restore);
            let asked = body.find("arriving_disk_needs_a_vmm_that_waits(");
            let taken = body.find("prepare_clone_substrate(");
            assert!(asked.is_some() && asked < taken, "{restore}");
        }
    }

    /// A virtio-pmem image disk is mapped, so nothing holds a read back for a missing piece:
    /// the restore waits for the whole file first.
    #[test]
    fn a_mapped_image_disk_is_waited_for_until_it_is_whole() {
        use crate::storage::arrival::{table_of, PRESENT};
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("image");
        std::fs::write(&disk, vec![0u8; 8192]).unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        wait_for_a_mapped_disk(&disk, &cancel).unwrap();
        let words = |state: u32| [4096u32, state, state].map(u32::to_ne_bytes).concat();
        std::fs::write(table_of(&disk), words(0)).unwrap();
        let (done, waited) = std::sync::mpsc::channel();
        let waiter = {
            let disk = disk.clone();
            std::thread::spawn(move || done.send(wait_for_a_mapped_disk(&disk, &cancel)).unwrap())
        };
        // The waiter has asked for both pieces once neither is 0 any more.
        let asked = std::time::Instant::now();
        while std::fs::read(table_of(&disk)).unwrap() == words(0) {
            assert!(waited.try_recv().is_err(), "it did not wait for the pieces");
            assert!(asked.elapsed().as_secs() < 120, "no piece was asked for");
            std::thread::yield_now();
        }
        assert!(waited.try_recv().is_err(), "it did not wait for the pieces");
        let table = std::fs::OpenOptions::new()
            .write(true)
            .open(table_of(&disk))
            .unwrap();
        std::os::unix::fs::FileExt::write_all_at(&table, &words(PRESENT)[4..], 4).unwrap();
        waited
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("it still waits for pieces that are there")
            .unwrap();
        waiter.join().unwrap();
    }

    /// A shutdown ends the wait for a disk whose pieces do not come.
    #[test]
    fn a_shutdown_ends_the_wait_for_a_mapped_image_disk() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("image");
        std::fs::write(&disk, vec![0u8; 8192]).unwrap();
        let words = [4096u32, 0, 0].map(u32::to_ne_bytes).concat();
        std::fs::write(crate::storage::arrival::table_of(&disk), words).unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let error = wait_for_a_mapped_disk(&disk, &cancel).unwrap_err();
        assert!(error.to_string().contains("interrupted"), "{error:#}");
    }

    /// Whoever fills the disk goes on writing to the file it has open, so the clone gets that
    /// file, also where a copy of the disks' directory put another one.
    #[test]
    fn a_clone_takes_an_arriving_disk_and_leaves_a_whole_one() {
        use crate::storage::arrival::{table_of, PRESENT};
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let (source, dest) = (dir.path().join("snapshot"), dir.path().join("clone"));
        let table = |state: u32| [4u32 << 20, state].map(u32::to_ne_bytes).concat();
        let inode = |path: &Path| std::fs::metadata(path).unwrap().ino();
        std::fs::write(&source, "disk").unwrap();
        std::fs::write(table_of(&source), table(PRESENT)).unwrap();
        assert!(!take_arriving_disk(&source, &dest).unwrap());
        assert!(source.exists() && !dest.exists());
        for copied in [false, true] {
            std::fs::write(&source, "disk").unwrap();
            std::fs::write(table_of(&source), table(0)).unwrap();
            if copied {
                std::fs::write(&dest, "copy").unwrap();
                std::fs::write(table_of(&dest), table(0)).unwrap();
            }
            let filled = (inode(&source), inode(&table_of(&source)));
            assert!(take_arriving_disk(&source, &dest).unwrap());
            assert_eq!((inode(&dest), inode(&table_of(&dest))), filled);
            assert!(!source.exists() && !table_of(&source).exists());
        }
    }

    /// A second clone of a snapshot whose arriving extra disk the first took is told so, with
    /// the first clone's disk, not sent to copy a disk that is not there.
    #[test]
    fn a_second_clone_of_a_taken_arriving_extra_disk_is_told_it_was_taken() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("disk-dir-0.raw");
        let (first, second) = (
            dir.path().join("one/disk-dir-0.raw"),
            dir.path().join("two/disk-dir-0.raw"),
        );
        std::fs::write(&source, "disk").unwrap();
        std::fs::write(
            crate::storage::arrival::table_of(&source),
            [4u32 << 20, 0].map(u32::to_ne_bytes).concat(),
        )
        .unwrap();
        std::fs::create_dir_all(first.parent().unwrap()).unwrap();
        std::fs::create_dir_all(second.parent().unwrap()).unwrap();
        assert!(take_arriving_disk(&source, &first).unwrap());
        let error = format!("{:#}", take_arriving_disk(&source, &second).unwrap_err());
        assert!(error.contains("an earlier clone took it"), "{error}");
        assert!(error.contains(&first.display().to_string()), "{error}");
        assert!(!second.exists());
    }

    /// cp fails for a missing source as it does on a filesystem that cannot clone; the error
    /// names the missing source and does not blame the filesystem.
    #[tokio::test]
    async fn a_reflink_copy_of_a_missing_source_does_not_blame_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("gone.raw");
        let error = format!(
            "{:#}",
            reflink_copy(&source, &dir.path().join("copy.raw"))
                .await
                .unwrap_err()
        );
        assert!(!error.contains("btrfs"), "{error}");
        assert!(error.contains("No such file or directory"), "{error}");
        assert!(error.contains(&source.display().to_string()), "{error}");
    }

    /// A store under `chattr +C`, whose directories make every new file nodatacow, with a root
    /// disk that is copy-on-write: `snapshot create` failed with "cp: failed to clone: Invalid
    /// argument", because btrfs clones only between files of one kind. The other way round, a
    /// file made under `chattr +c` has the flag for compression, which nodatacow is refused beside.
    #[tokio::test]
    async fn a_reflink_copy_takes_its_sources_nodatacow_flag() {
        use crate::storage::inode_flags::{
            is_nodatacow, make_nodatacow, set_inode_flags, FS_COMPR_FL,
        };
        let dir = tempfile::tempdir_in("/mnt/fcvm-btrfs").unwrap();
        let folder = |name: &str| {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).unwrap();
            (std::fs::File::open(&path).unwrap(), path)
        };
        let (_, ordinary) = folder("ordinary");
        let (flagged, plain_store) = folder("plain");
        assert!(make_nodatacow(&flagged));
        let (flagged, compressed) = folder("compressed");
        set_inode_flags(&flagged, FS_COMPR_FL).unwrap();
        let open = |path: &Path| std::fs::File::open(path).unwrap();
        let (cow, plain) = (dir.path().join("cow.raw"), dir.path().join("plain.raw"));
        std::fs::write(&cow, [1u8; 8192]).unwrap();
        assert!(make_nodatacow(&std::fs::File::create(&plain).unwrap()));
        std::fs::write(&plain, [2u8; 8192]).unwrap();
        for (source, into) in [
            (&cow, &plain_store),
            (&plain, &ordinary),
            (&plain, &compressed),
        ] {
            let dest = into.join("disk.raw");
            reflink_copy(source, &dest).await.unwrap();
            assert_eq!(
                std::fs::read(&dest).unwrap(),
                std::fs::read(source).unwrap()
            );
            assert_eq!(is_nodatacow(&open(&dest)), is_nodatacow(&open(source)));
        }
    }

    /// A VM is snapshotted once all of its disks are whole, not its root disk alone.
    #[test]
    fn a_vm_with_an_arriving_disk_beside_its_root_disk_is_not_snapshotted() {
        let dir = tempfile::tempdir().unwrap();
        let (root, small) = (
            dir.path().join("rootfs.raw"),
            dir.path().join("disk-dir-0.raw"),
        );
        for disk in [&root, &small] {
            std::fs::write(disk, "disk").unwrap();
        }
        ensure_the_vms_disks_are_whole(&root, None).unwrap();
        std::fs::write(crate::storage::arrival::table_of(&small), [0; 8]).unwrap();
        let refused = ensure_the_vms_disks_are_whole(&root, None).unwrap_err();
        assert!(refused.to_string().contains("disk-dir-0.raw"), "{refused}");
    }

    /// The snapshot would name an image disk that lacks pieces, and an import that dies leaves it so.
    #[test]
    fn a_vm_whose_image_disk_is_still_arriving_is_not_snapshotted() {
        let dir = tempfile::tempdir().unwrap();
        let (root, image) = (dir.path().join("vm/rootfs.raw"), dir.path().join("a.img"));
        std::fs::create_dir(dir.path().join("vm")).unwrap();
        for disk in [&root, &image] {
            std::fs::write(disk, "disk").unwrap();
        }
        ensure_the_vms_disks_are_whole(&root, Some(&image)).unwrap();
        std::fs::write(crate::storage::arrival::table_of(&image), [0; 8]).unwrap();
        let refused = ensure_the_vms_disks_are_whole(&root, Some(&image)).unwrap_err();
        assert!(refused.to_string().contains("a.img"), "{refused}");
        // `snapshot create` asks before it takes a lock or changes the VM.
        assert_in_order(
            "cmd_snapshot_create",
            body_of(include_str!("snapshot.rs"), "async fn cmd_snapshot_create("),
            &[
                "let image_disk = vm_state.config.image_disk_path.as_deref();",
                "ensure_the_vms_disks_are_whole(&vm_disk_path, image_disk)?;",
                "acquire_snapshot_create_generation_locks(",
            ],
        );
    }

    #[test]
    fn the_version_says_whether_a_drive_takes_discard() {
        for (output, takes) in [
            ("Firecracker v1.17.0", true),
            ("Firecracker v1.19.0-dev+fcvm.drive-overrides", true),
            // A pre-release of 1.17.0 can predate the change.
            ("Firecracker v1.17.0-dev+fcvm.drive-overrides", false),
            ("Firecracker v1.16.1", false),
        ] {
            let version = parse_firecracker_version(output).unwrap();
            assert_eq!(version.takes_discard(), takes, "{output}");
        }
    }

    #[test]
    fn the_version_says_whether_a_drive_takes_a_queue_count() {
        for takes in [
            "Firecracker v1.17.0+fcvm.drive-overrides.numa-window.write-set.tap-fd.pagemap-dirty.block-queues\n",
            "Firecracker v1.17.0+fcvm.block-queues.fuzzing",
        ] {
            assert!(
                parse_firecracker_version(takes).unwrap().block_queues,
                "{takes}"
            );
        }
        for other in [
            "Firecracker v1.17.0",
            "Firecracker v1.17.0+fcvm.drive-overrides.numa-window.write-set.tap-fd.pagemap-dirty",
            "Firecracker v1.17.0+other.block-queues",
        ] {
            assert!(
                !parse_firecracker_version(other).unwrap().block_queues,
                "{other}"
            );
        }
    }

    #[test]
    fn every_disk_of_a_recorded_clone_gets_a_table_and_the_image_a_path_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let (disks, image) = (dir.path().join("disks"), dir.path().join("image.img"));
        std::fs::create_dir(&disks).unwrap();
        for file in [
            &disks.join("rootfs.raw"),
            &disks.join("disk-dir-0.raw"),
            &image,
        ] {
            std::fs::write(file, "disk").unwrap();
        }
        let extra = [crate::storage::SnapshotExtraDisk {
            filename: "disk-dir-0.raw".to_string(),
            mount_path: "/data".to_string(),
            read_only: true,
            drive_id: "disk0".to_string(),
        }];
        let mut overrides = Vec::new();
        let list = dir.path().join("list");
        let start = |vmstate: &[u8], overrides: &mut Vec<_>| {
            record_the_disk_reads(&list, &disks, &extra, Some(&image), vmstate, overrides)
        };
        // With a --disk disk before it, the image disk is disk2.
        let refused = start(b"disk0 disk1 disk2", &mut overrides).map(drop);
        assert!(format!("{:#}", refused.unwrap_err()).contains("--disk"));
        // An image disk that the vmstate does not name is not taken for one in a path.
        start(b"rootfsdisk0/mnt/disk1/fcvm", &mut overrides)
            .map(drop)
            .unwrap_err();
        let vmstate = b"disk1rootfsdisk0/mnt/disk2/fcvm/vm-disks/rootfs.raw";
        let reads = start(vmstate, &mut overrides).unwrap();
        let link = disks.join("image.raw");
        assert_eq!(std::fs::read_link(&link).unwrap(), image);
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].drive_id, "disk1");
        assert_eq!(overrides[0].path_on_host, link.display().to_string());
        for disk in ["rootfs.raw", "disk-dir-0.raw", "image.raw"] {
            assert!(
                crate::storage::arrival::is_incomplete(&disks.join(disk)).unwrap(),
                "{disk}"
            );
        }
        assert!(!crate::storage::arrival::table_of(&image).exists());
        drop(reads);
    }

    /// The table of the recording would stand in for that of the disk, whose missing pieces the
    /// guest would then read as zeros. And the clone takes an arriving root disk with it, so the
    /// snapshot loses that disk when the restore is refused later.
    #[test]
    fn an_image_disk_that_is_still_arriving_is_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let disks = dir.path().join("disk");
        std::fs::create_dir(&disks).unwrap();
        let (root, image) = (disks.join("disk.raw"), dir.path().join("image.img"));
        let small = disks.join("disk-dir-0.raw");
        for file in [&root, &small, &image] {
            std::fs::write(file, "disk").unwrap();
        }
        for disk in [&root, &small, &image] {
            ensure_disk_reads_can_be_recorded(&root, Some(&image)).unwrap();
            let table = crate::storage::arrival::table_of(disk);
            std::fs::write(&table, [4096u32, 0].map(u32::to_ne_bytes).concat()).unwrap();
            let refused = ensure_disk_reads_can_be_recorded(&root, Some(&image)).unwrap_err();
            assert!(refused.to_string().contains("still arriving"), "{refused}");
            std::fs::remove_file(table).unwrap();
        }
        let source = include_str!("common.rs");
        assert_in_order(
            "restore_from_snapshot",
            body_of(source, "pub async fn restore_from_snapshot("),
            &[
                "ensure_disk_reads_can_be_recorded(",
                "prepare_clone_substrate(",
                "record_the_disk_reads(",
            ],
        );
    }

    /// Its vmstate would name the clone's own link to the image disk.
    #[test]
    fn a_vm_whose_disk_reads_are_recorded_is_not_snapshotted() {
        let dir = tempfile::tempdir().unwrap();
        let (root, image) = (dir.path().join("rootfs.raw"), dir.path().join("image.img"));
        for file in [&root, &image] {
            std::fs::write(file, "disk").unwrap();
        }
        ensure_the_vms_disks_are_whole(&root, None).unwrap();
        let link = dir.path().join(crate::storage::disk_reads::IMAGE_LINK);
        std::os::unix::fs::symlink(&image, link).unwrap();
        let refused = ensure_the_vms_disks_are_whole(&root, None).unwrap_err();
        assert!(
            refused.to_string().contains("--record-disk-reads"),
            "{refused}"
        );
    }

    /// `--prefault-memory` is refused for a build that would refuse the field, not left out.
    #[test]
    fn a_firecracker_without_prefault_is_refused() {
        let bin = Path::new("/bin/firecracker");
        ensure_prefault(bin, "Firecracker v1.17.0+fcvm.block-queues.prefault\n\n").unwrap();
        for version in [
            "Firecracker v1.17.0",
            "Firecracker v1.17.0+fcvm.block-queues",
            "Firecracker v1.17.0+other.prefault",
        ] {
            let error = ensure_prefault(bin, version).unwrap_err().to_string();
            assert!(
                error.contains("--prefault-memory") && error.contains(version),
                "{error}"
            );
        }
    }

    /// Only an ejc3/firecracker build that says so in its build metadata takes drive
    /// overrides; upstream 1.17.0 rejects the field.
    #[test]
    fn the_version_says_whether_the_load_takes_drive_overrides() {
        let fork = parse_firecracker_version("Firecracker v1.17.0+fcvm.drive-overrides\n").unwrap();
        assert_eq!(fork.release, (1, 17, 0));
        assert!(!fork.prerelease);
        assert!(fork.drive_overrides);
        let fuzzing =
            parse_firecracker_version("Firecracker v1.17.0+fcvm.drive-overrides.fuzzing").unwrap();
        assert!(fuzzing.drive_overrides);
        for other in [
            "Firecracker v1.17.0",
            "Firecracker v1.17.0+fuzzing",
            "Firecracker v1.17.0-dev",
            "Firecracker v1.17.0+other.drive-overrides",
        ] {
            assert!(
                !parse_firecracker_version(other).unwrap().drive_overrides,
                "{other}"
            );
        }
        let dev =
            parse_firecracker_version("Firecracker v1.17.0-dev+fcvm.drive-overrides").unwrap();
        assert!(dev.prerelease && dev.drive_overrides);
    }

    /// Only a Firecracker whose version says `tap-fd` is given a pooled namespace: any
    /// other VMM would attach to the TAP by name, and a pooled TAP is already attached.
    #[test]
    fn only_a_vmm_that_takes_a_tap_queue_is_pooled() {
        use crate::hypervisor::Backend;
        let version = |output: &str| Some(parse_firecracker_version(output).unwrap());
        let takes =
            version("Firecracker v1.17.0+fcvm.drive-overrides.numa-window.write-set.tap-fd\n");
        assert!(takes.unwrap().tap_fd && takes.unwrap().drive_overrides);
        assert!(vmm_takes_a_tap_queue(Backend::Firecracker, takes));
        assert!(vmm_takes_a_tap_queue(
            Backend::Firecracker,
            version("Firecracker v1.17.0+fcvm.drive-overrides.tap-fd.fuzzing")
        ));
        for other in [
            "Firecracker v1.17.0",
            "Firecracker v1.17.0+fcvm.drive-overrides",
            "Firecracker v1.17.0+fcvm.drive-overrides.numa-window",
            "Firecracker v1.17.0+fcvm.drive-overrides.numa-window.write-set",
            "Firecracker v1.17.0+other.tap-fd",
        ] {
            assert!(
                !vmm_takes_a_tap_queue(Backend::Firecracker, version(other)),
                "{other}"
            );
        }
        assert!(!vmm_takes_a_tap_queue(Backend::Firecracker, None));
        assert!(!vmm_takes_a_tap_queue(Backend::CloudHypervisor, takes));
    }

    /// A holder that misses its deadline is reported with where its start was, the host's
    /// load and the holder's own state: enough to tell a holder that never ran from one
    /// waiting in the kernel. The holder here is a program that never speaks.
    #[tokio::test]
    async fn a_holder_that_misses_its_deadline_says_where_it_was() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = tempfile::tempdir().unwrap();
        let silent = scratch.path().join("silent-holder");
        std::fs::write(&silent, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&silent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let within = std::time::Duration::from_millis(400);
        let deadline = tokio::time::Instant::now() + within;
        let failed = start_namespace_agent(&silent, deadline, within, 1, FailedAttempts::Warn)
            .await
            .expect_err("a holder that never speaks was called ready");
        assert!(matches!(failed, AttemptFailure::CutShort(_)), "{failed:?}");
        let text = format!("{:#}", failed.error());
        for part in [
            // The budget this start was given, not the default one.
            "namespace not ready within 400ms",
            "waiting for the agent to exec and unshare",
            "loadavg [",
            "holder state ",
            "wchan [",
            "stack [",
        ] {
            assert!(text.contains(part), "no {part:?} in: {text}");
        }
        assert!(!text.contains("likely"), "the error guesses: {text}");

        // The diagnosis of each step, and of a holder that is gone.
        let own = std::process::id();
        let waited = std::time::Duration::from_millis(5600);
        let mapping = holder_wait_diagnosis(own, HolderStep::Mapping, waited);
        assert!(mapping.contains("5600 ms after its spawn"), "{mapping}");
        assert!(mapping.contains("maps to be written"), "{mapping}");
        // This process's main thread, which is running or asleep.
        assert!(
            mapping.contains("holder state R") || mapping.contains("holder state S"),
            "{mapping}"
        );
        let confirming = holder_wait_diagnosis(own, HolderStep::Confirming, waited);
        assert!(
            confirming.contains("the agent to confirm its maps"),
            "{confirming}"
        );
        let gone = holder_wait_diagnosis(2_000_000_003, HolderStep::Unsharing, waited);
        assert!(
            gone.contains("holder state unreadable (entity not found)"),
            "{gone}"
        );
    }

    /// The last attempt can start at the deadline, with no time to fail for its own reason.
    /// The start's error is then that of the last attempt that ended by itself (#3148).
    /// The clock is paused, so the second attempt ends exactly at the deadline.
    #[tokio::test(start_paused = true)]
    async fn a_last_attempt_cut_short_does_not_hide_why_the_others_failed() {
        let within = HOLDER_RETRY_INTERVAL * 3 / 2;
        let mut attempts = 0;
        let error = retry_holder(within, FailedAttempts::Debug, |attempt, deadline| {
            attempts = attempt;
            async move {
                if attempt == 1 {
                    return Err::<(), _>(AttemptFailure::Ended(anyhow::anyhow!("the real reason")));
                }
                tokio::time::sleep_until(deadline).await;
                Err(AttemptFailure::CutShort(anyhow::anyhow!(
                    "0 ms after its spawn"
                )))
            }
        })
        .await
        .expect_err("no attempt succeeded");
        assert_eq!(attempts, 2);
        assert_eq!(error.root_cause().to_string(), "the real reason");
        // What the cut-short attempt said is still there.
        let text = format!("{error:#}");
        assert!(text.contains("after 2 attempt(s)"), "{text}");
        assert!(text.contains("0 ms after its spawn"), "{text}");
    }

    /// With no attempt that ended by itself, the cut-short one is all there is to report.
    #[tokio::test(start_paused = true)]
    async fn an_only_attempt_cut_short_is_reported() {
        let error = retry_holder(
            HOLDER_RETRY_TIMEOUT,
            FailedAttempts::Debug,
            |_, deadline| async move {
                tokio::time::sleep_until(deadline).await;
                Err::<(), _>(AttemptFailure::CutShort(anyhow::anyhow!("never ready")))
            },
        )
        .await
        .expect_err("no attempt succeeded");
        assert_eq!(error.root_cause().to_string(), "never ready");
    }

    /// A holder that cannot start is warned about at every attempt in a VM's own start, and at
    /// no warning from the pool, whose slots try again for as long as builds fail and whose
    /// own line sums them up (#2943). The error carries what the last attempt printed in both.
    #[tokio::test(flavor = "current_thread")]
    async fn the_pools_failed_holder_attempts_are_not_warnings() {
        #[derive(Clone, Default)]
        struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut warnings = Vec::new();
        for failed_attempts in [FailedAttempts::Warn, FailedAttempts::Debug] {
            let log = Log::default();
            let writer = log.clone();
            let logging = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::WARN)
                    .with_ansi(false)
                    .with_writer(move || writer.clone())
                    .finish(),
            );
            // `ls` takes the agent's arguments for file names: it prints that it cannot find
            // them and exits, as an agent that may not unshare does.
            let error = start_holder_within(
                Path::new("/bin/ls"),
                std::time::Duration::from_secs(1),
                failed_attempts,
            )
            .await
            .expect_err("ls became a namespace holder");
            drop(logging);
            let error = format!("{error:#}");
            assert!(error.contains("__netns-agent"), "{error}");
            warnings.push(String::from_utf8(log.0.lock().unwrap().clone()).unwrap());
        }
        let own_start = &warnings[0];
        assert!(own_start.contains("fcvm::holder"), "{own_start}");
        assert_eq!(warnings[1], "", "the pool's attempts were logged");
        // The pool asks for the quiet start.
        let pool = include_str!("../netpool/server.rs");
        let build = &pool[pool.find("    async fn build_for(").unwrap()..];
        let build = &build[..build.find("\n    }\n").unwrap()];
        assert!(build.contains("spawn_pooled_namespace_holder()"), "{build}");
    }

    /// The queue is left open in a VMM only together with the lease: the pool lends a
    /// namespace again when its lease reads end-of-file, so a process that had the queue
    /// and not the lease would still be on the TAP when the next VM runs. The one place
    /// that names the queue for the VMM's exec names the lease with it.
    #[test]
    fn the_queue_is_kept_open_only_where_the_lease_is() {
        let all = include_str!("common.rs");
        let production = &all[..all.find("#[cfg(test)]\nmod tests {").unwrap()];
        let keeps: Vec<&str> = production
            .lines()
            .filter(|line| line.contains("keep_fds") && line.contains("tap_fd()"))
            .collect();
        assert_eq!(
            keeps.iter().map(|line| line.trim()).collect::<Vec<_>>(),
            ["namespace.keep_fds = vec![lease.fd(), lease.tap_fd()];"]
        );
        // Nothing else in this file hands the queue's number to a child.
        assert_eq!(production.matches(".tap_fd()").count(), 1);
    }

    /// A queue goes only to a Firecracker that takes one, and the restore asks before it
    /// starts anything: before the clone's disk and namespace, the VMM and the snapshot load.
    #[test]
    fn a_queue_is_refused_before_the_load_when_the_binary_does_not_take_one() {
        let version = |output: &str| parse_firecracker_version(output).unwrap();
        let takes =
            version("Firecracker v1.17.0+fcvm.drive-overrides.numa-window.write-set.tap-fd");
        let lacks = version("Firecracker v1.17.0+fcvm.drive-overrides.numa-window.write-set");
        assert!(tap_queue_needs_its_capability(Some(7), takes).is_ok());
        assert!(tap_queue_needs_its_capability(None, lacks).is_ok());
        let refused = tap_queue_needs_its_capability(Some(7), lacks).unwrap_err();
        assert!(format!("{refused:#}").contains("no `tap-fd` in its version"));

        let source = include_str!("common.rs");
        let start = source
            .find("pub async fn restore_from_snapshot(")
            .expect("no Firecracker restore");
        let end = source[start..]
            .find("pub async fn restore_from_snapshot_ch(")
            .expect("no Cloud Hypervisor restore after the Firecracker one");
        let body = &source[start..start + end];
        let steps = [
            "restore_firecracker_bin(",
            "tap_queue_needs_its_capability(network_config.tap_fd, firecracker_version)?",
            "prepare_clone_substrate(",
            ".start(&firecracker_bin",
            ".load_snapshot(",
            "host_dev_fd: network_config.tap_fd",
        ];
        let offsets: Vec<usize> = steps
            .iter()
            .map(|step| {
                body.find(step)
                    .unwrap_or_else(|| panic!("the restore has no `{step}`"))
            })
            .collect();
        assert!(
            offsets.windows(2).all(|pair| pair[0] < pair[1]),
            "the restore's steps are out of order: {steps:?} at {offsets:?}"
        );
    }

    /// A load overrides the drives only when the binary takes the field, the vsock path is
    /// overridden too, and the vmstate names nothing else under a source directory.
    #[test]
    fn drive_overrides_cover_every_source_path_or_none_is_sent() {
        let capable = FirecrackerVersion {
            release: (1, 17, 0),
            prerelease: false,
            drive_overrides: true,
            numa_window: false,
            write_set: false,
            tap_fd: false,
            block_queues: false,
            disk_arrival: false,
            save_base: false,
            prefault: false,
            mem_map: false,
            prefault_list: false,
            prefault_map: false,
            copy_ahead: false,
            free_ranges: false,
        };
        let source = PathBuf::from("/data/vm-disks/vm-source");
        let sources = vec![source.clone()];
        let vsock = source.join("vsock.sock");
        let extra = vec![crate::storage::SnapshotExtraDisk {
            filename: "disk-dir-0.raw".to_string(),
            mount_path: "/data".to_string(),
            read_only: false,
            drive_id: "disk0".to_string(),
        }];
        let clone_disks = Path::new("/data/vm-disks/vm-clone/disks");
        let vmstate = |paths: &[&str]| -> Vec<u8> {
            let mut bytes = b"header".to_vec();
            // A length byte before each path and a field byte after it, neither of them
            // a path byte, as a serialized string sits between other fields.
            for path in paths {
                bytes.push(0x80 | path.len() as u8);
                bytes.extend_from_slice(path.as_bytes());
                bytes.push(0x01);
            }
            bytes
        };
        let known = vmstate(&[
            "/data/vm-disks/vm-source/disks/rootfs.raw",
            "/data/vm-disks/vm-source/disks/disk-dir-0.raw",
            "/data/vm-disks/vm-source/vsock.sock",
            "/srv/external.raw",
        ]);
        let overrides = snapshot_load_drive_overrides(
            capable,
            true,
            &known,
            &sources,
            &vsock,
            &extra,
            clone_disks,
        )
        .expect("every source path is overridden");
        assert_eq!(
            overrides,
            vec![
                crate::firecracker::api::DriveOverride {
                    drive_id: "rootfs".to_string(),
                    path_on_host: "/data/vm-disks/vm-clone/disks/rootfs.raw".to_string(),
                },
                crate::firecracker::api::DriveOverride {
                    drive_id: "disk0".to_string(),
                    path_on_host: "/data/vm-disks/vm-clone/disks/disk-dir-0.raw".to_string(),
                },
            ]
        );

        let upstream = FirecrackerVersion {
            drive_overrides: false,
            numa_window: false,
            ..capable
        };
        assert!(snapshot_load_drive_overrides(
            upstream,
            true,
            &known,
            &sources,
            &vsock,
            &extra,
            clone_disks
        )
        .is_none());
        assert!(snapshot_load_drive_overrides(
            capable,
            false,
            &known,
            &sources,
            &vsock,
            &extra,
            clone_disks
        )
        .is_none());
        let unlisted = vmstate(&[
            "/data/vm-disks/vm-source/disks/rootfs.raw",
            "/data/vm-disks/vm-source/disks/disk-dir-1.raw",
            "/data/vm-disks/vm-source/vsock.sock",
        ]);
        assert!(snapshot_load_drive_overrides(
            capable,
            true,
            &unlisted,
            &sources,
            &vsock,
            &extra,
            clone_disks
        )
        .is_none());
        // A path that only starts with a known one is not that path, whatever byte
        // follows the known part, and whether or not another known path is absent.
        for unlisted in [
            "/data/vm-disks/vm-source/disks/rootfs.raw.unlisted",
            "/data/vm-disks/vm-source/disks/rootfs.raw@unlisted",
            "/data/vm-disks/vm-source/disks/rootfs.raw unlisted",
        ] {
            for state in [
                vmstate(&[
                    "/data/vm-disks/vm-source/disks/rootfs.raw",
                    unlisted,
                    "/data/vm-disks/vm-source/vsock.sock",
                ]),
                vmstate(&["/data/vm-disks/vm-source/disks/rootfs.raw", unlisted]),
            ] {
                assert!(
                    snapshot_load_drive_overrides(
                        capable,
                        true,
                        &state,
                        &sources,
                        &vsock,
                        &extra,
                        clone_disks
                    )
                    .is_none(),
                    "{unlisted}"
                );
            }
        }
        // A sibling directory whose name extends the source's is not under it.
        let sibling = vmstate(&[
            "/data/vm-disks/vm-source/disks/rootfs.raw",
            "/data/vm-disks/vm-source2/disks/rootfs.raw",
        ]);
        assert!(snapshot_load_drive_overrides(
            capable,
            true,
            &sibling,
            &sources,
            &vsock,
            &[],
            clone_disks
        )
        .is_some());
    }

    /// The load's connection gets the prefilled backing with the greeting Firecracker expects,
    /// as a descriptor of the same file, and the socket is gone afterwards.
    #[tokio::test]
    async fn the_prefilled_backing_is_sent_to_the_loads_connection() {
        use std::os::unix::fs::MetadataExt;
        use vmm_sys_util::sock_ctrl_msg::ScmSocket;
        let dir = tempfile::tempdir().unwrap();
        let backing = tempfile::tempfile_in(dir.path()).unwrap();
        let ino = backing.metadata().unwrap().ino();
        let socket = dir.path().join("mem.sock");
        let sender = serve_prefilled_backing(&socket, std::sync::Arc::new(backing)).unwrap();
        let stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        let mut hello = [0u8; 64];
        let (len, fd) = stream.recv_with_fd(&mut hello).unwrap();
        sender.await.unwrap().unwrap();
        assert_eq!(&hello[..len], PREFILLED_BACKING_HELLO);
        assert_eq!(fd.expect("no descriptor").metadata().unwrap().ino(), ino);
        assert!(!socket.exists(), "the backing socket outlived the handover");
    }

    /// A clone whose free memory goes to the kernel asks for transparent huge pages, a prefilled
    /// load for 2 MiB pages, another load of a snapshot whose VM ran on transparent huge pages
    /// for 4 KiB pages, and any other load sends no value. A Firecracker without the field never
    /// sees it.
    #[test]
    fn a_load_asks_for_the_pages_its_memory_needs() {
        let fork =
            parse_firecracker_version("Firecracker v1.17.0-dev+fcvm.drive-overrides").unwrap();
        let upstream = parse_firecracker_version("Firecracker v1.17.0").unwrap();
        let uffd = MemoryBackend::Uffd {
            socket_path: "/tmp/uffd.sock".into(),
        };
        let file = MemoryBackend::File {
            memory_path: "/tmp/memory.bin".into(),
            write_set: None,
            free_ranges: None,
        };
        let prefilled = MemoryBackend::Prefilled {
            socket_path: "/tmp/prefilled.sock".into(),
            backing: std::sync::Arc::new(tempfile::tempfile().unwrap()),
        };
        let untracked = GuestPages::default();
        for (row, (backend, pages, asked)) in [
            (&uffd, untracked, Some("Transparent")),
            (
                &uffd,
                GuestPages {
                    tracked: true,
                    ..untracked
                },
                None,
            ),
            (
                &uffd,
                GuestPages {
                    hugetlb: true,
                    ..untracked
                },
                None,
            ),
            (
                &uffd,
                GuestPages {
                    nv2: true,
                    ..untracked
                },
                None,
            ),
            (
                &uffd,
                GuestPages {
                    odd_mib: true,
                    ..untracked
                },
                None,
            ),
            (&file, untracked, None),
            (
                &uffd,
                GuestPages {
                    host_thp: true,
                    ..untracked
                },
                Some("Transparent"),
            ),
            (
                &uffd,
                GuestPages {
                    host_thp: true,
                    tracked: true,
                    ..untracked
                },
                Some("None"),
            ),
            (
                &file,
                GuestPages {
                    host_thp: true,
                    ..untracked
                },
                Some("None"),
            ),
            (
                &prefilled,
                GuestPages {
                    hugetlb: true,
                    ..untracked
                },
                Some("2M"),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                load_huge_pages(backend, pages, fork).as_deref(),
                asked,
                "row {row}"
            );
            // A build that does not know the field gets it only with a prefilled backing or a
            // snapshot on transparent huge pages, which such a build does not make either.
            let without = match asked {
                Some("Transparent") => pages.host_thp.then_some("None"),
                other => other,
            };
            assert_eq!(
                load_huge_pages(backend, pages, upstream).as_deref(),
                without,
                "row {row}, upstream"
            );
        }
    }

    #[test]
    fn snapshot_load_sends_the_vsock_override_only_when_set() {
        use crate::firecracker::api::{MemBackend, SnapshotLoad, VsockOverride};
        let mut load = SnapshotLoad {
            snapshot_path: "/snap/vmstate.bin".to_string(),
            mem_backend: MemBackend {
                backend_path: "/snap/memory.bin".to_string(),
                write_set_path: None,
                free_ranges: None,
                backend_type: "File".to_string(),
            },
            track_dirty_pages: None,
            resume_vm: None,
            network_overrides: None,
            vsock_override: None,
            drive_overrides: None,
            device_passthrough: None,
            huge_pages: None,
            prefault_list_path: None,
            prefault_list_map: None,
        };
        assert!(!serde_json::to_string(&load)
            .unwrap()
            .contains("vsock_override"));
        assert!(!serde_json::to_string(&load)
            .unwrap()
            .contains("drive_overrides"));
        assert!(!serde_json::to_string(&load).unwrap().contains("prefault"));
        load.drive_overrides = Some(vec![crate::firecracker::api::DriveOverride {
            drive_id: "rootfs".to_string(),
            path_on_host: "/clone/disks/rootfs.raw".to_string(),
        }]);
        assert!(serde_json::to_string(&load).unwrap().contains(
            r#""drive_overrides":[{"drive_id":"rootfs","path_on_host":"/clone/disks/rootfs.raw"}]"#
        ));
        load.drive_overrides = None;
        load.vsock_override = Some(VsockOverride {
            uds_path: "/clone/vsock.sock".to_string(),
        });
        assert!(serde_json::to_string(&load)
            .unwrap()
            .contains(r#""vsock_override":{"uds_path":"/clone/vsock.sock"}"#));

        // The passthrough list is omitted with no GPUs, and otherwise matches the
        // fork's LoadSnapshotConfig field: [{"id", "sbdf"}].
        assert!(!serde_json::to_string(&load)
            .unwrap()
            .contains("device_passthrough"));
        load.device_passthrough = crate::firecracker::api::DevicePassthrough::for_gpus(&[
            "0000:01:00.0".to_string(),
            "0000:02:00.0".to_string(),
        ]);
        assert!(serde_json::to_string(&load).unwrap().contains(
            r#""device_passthrough":[{"id":"gpu0","sbdf":"0000:01:00.0"},{"id":"gpu1","sbdf":"0000:02:00.0"}]"#
        ));
    }

    #[test]
    fn test_extra_disks_to_snapshot_filters_external() {
        // Only disks inside the VM's disk directory should be included
        let mut state = make_vm_state("vm-test123", None);
        state.config.extra_disks = vec![
            // Disk inside the disk directory → should be included
            crate::state::types::ExtraDisk {
                path: format!(
                    "{}/disk-dir-0.raw",
                    paths::vm_disk_dir("vm-test123").display()
                ),
                mount_path: "/data".to_string(),
                read_only: false,
            },
            // External disk → should be excluded
            crate::state::types::ExtraDisk {
                path: "/external/disk.raw".to_string(),
                mount_path: "/ext".to_string(),
                read_only: true,
            },
        ];
        let result = extra_disks_to_snapshot(&state);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].filename, "disk-dir-0.raw");
        assert_eq!(result[0].mount_path, "/data");
        assert_eq!(result[0].drive_id, "disk0");
    }

    #[test]
    fn test_extra_disks_to_snapshot_empty() {
        let state = make_vm_state("vm-empty", None);
        let result = extra_disks_to_snapshot(&state);
        assert!(result.is_empty());
    }

    #[test]
    fn test_volume_configs_to_snapshot() {
        let configs = vec![crate::volume::VolumeConfig {
            host_path: std::path::PathBuf::from("/host/data"),
            guest_path: std::path::PathBuf::from("/guest/data"),
            read_only: true,
            port: 5000,
            portable: false,
            mount_points: Vec::new(),
        }];
        let result = volume_configs_to_snapshot(&configs);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].host_path, Path::new("/host/data"));
        assert_eq!(result[0].guest_path, "/guest/data");
        assert!(result[0].read_only);
        assert_eq!(result[0].vsock_port, 5000);
        assert!(!result[0].portable);
    }

    #[test]
    fn test_merge_diff_snapshot_applies_dirty_pages() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        // Create a base memory file (64 KB)
        let mut base = NamedTempFile::new().unwrap();
        let base_data = vec![0xAAu8; 65536];
        base.write_all(&base_data).unwrap();
        base.flush().unwrap();

        // Create a diff file: sparse, with data only at offset 4096 and 8192
        let diff = NamedTempFile::new().unwrap();
        let diff_path = diff.path().to_path_buf();
        {
            use std::os::unix::io::AsRawFd;
            let fd = diff.as_file().as_raw_fd();

            // Set file size to match base (sparse)
            nix::unistd::ftruncate(unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }, 65536)
                .unwrap();

            // Write dirty page at offset 4096 (page 1)
            let dirty_page = vec![0xBBu8; 4096];
            nix::sys::uio::pwrite(diff.as_file(), &dirty_page, 4096).unwrap();

            // Write dirty page at offset 8192 (page 2)
            let dirty_page2 = vec![0xCCu8; 4096];
            nix::sys::uio::pwrite(diff.as_file(), &dirty_page2, 8192).unwrap();
        }

        // Merge diff onto base
        let bytes = merge_diff_snapshot(base.path(), &diff_path)
            .unwrap()
            .diff_bytes;
        assert_eq!(bytes, 8192, "should merge exactly 2 pages (8192 bytes)");

        // Verify: base[0..4096] = 0xAA (unchanged)
        //         base[4096..8192] = 0xBB (from diff)
        //         base[8192..12288] = 0xCC (from diff)
        //         base[12288..] = 0xAA (unchanged)
        let result = std::fs::read(base.path()).unwrap();
        assert_eq!(result.len(), 65536);
        assert!(
            result[..4096].iter().all(|&b| b == 0xAA),
            "page 0 should be unchanged"
        );
        assert!(
            result[4096..8192].iter().all(|&b| b == 0xBB),
            "page 1 should be 0xBB from diff"
        );
        assert!(
            result[8192..12288].iter().all(|&b| b == 0xCC),
            "page 2 should be 0xCC from diff"
        );
        assert!(
            result[12288..].iter().all(|&b| b == 0xAA),
            "remaining pages should be unchanged"
        );
    }

    #[test]
    fn test_merge_diff_snapshot_empty_diff_returns_zero() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        // Create base and empty sparse diff
        let mut base = NamedTempFile::new().unwrap();
        base.write_all(&vec![0xAAu8; 4096]).unwrap();
        base.flush().unwrap();

        let diff = NamedTempFile::new().unwrap();
        let diff_path = diff.path().to_path_buf();
        {
            use std::os::unix::io::AsRawFd;
            let fd = diff.as_file().as_raw_fd();
            nix::unistd::ftruncate(unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }, 4096)
                .unwrap();
        }

        // Empty diff → zero bytes merged
        let bytes = merge_diff_snapshot(base.path(), &diff_path)
            .unwrap()
            .diff_bytes;
        assert_eq!(bytes, 0, "empty diff should merge zero bytes");

        // Base should be unchanged
        let result = std::fs::read(base.path()).unwrap();
        assert!(result.iter().all(|&b| b == 0xAA));
    }

    /// A base of `len` bytes of 0xAA, a sparse diff of the same length that holds `runs` of (offset, length, byte),
    /// and the bytes the merged base should hold, in the system's temporary directory.
    fn merge_fixture(
        len: u64,
        runs: &[(u64, usize, u8)],
    ) -> (tempfile::NamedTempFile, tempfile::NamedTempFile, Vec<u8>) {
        merge_fixture_in(&std::env::temp_dir(), len, runs)
    }

    /// Where the tests that assert a merged file's holes keep their files: the btrfs fcvm keeps snapshots on, which
    /// every environment the tests run in mounts, and whose 4 KiB blocks hold a 4 KiB hole.
    fn snapshot_fs_dir() -> &'static Path {
        Path::new("/mnt/fcvm-btrfs")
    }

    /// `merge_fixture` with its files in `dir`.
    fn merge_fixture_in(
        dir: &Path,
        len: u64,
        runs: &[(u64, usize, u8)],
    ) -> (tempfile::NamedTempFile, tempfile::NamedTempFile, Vec<u8>) {
        use std::io::Write;
        use std::os::unix::fs::FileExt;

        let mut base = tempfile::NamedTempFile::new_in(dir).unwrap();
        base.write_all(&vec![0xAAu8; len as usize]).unwrap();
        base.flush().unwrap();
        let diff = tempfile::NamedTempFile::new_in(dir).unwrap();
        diff.as_file().set_len(len).unwrap();
        let mut expected = vec![0xAAu8; len as usize];
        for &(offset, run_len, byte) in runs {
            diff.as_file()
                .write_all_at(&vec![byte; run_len], offset)
                .unwrap();
            expected[offset as usize..offset as usize + run_len].fill(byte);
        }
        diff.as_file().sync_all().unwrap();
        (base, diff, expected)
    }

    /// A tuning for the tests of how writes are cut: this window, every worker it is allowed, and every run of zero
    /// granules punched.
    fn cut_by(window: u64, workers: u64) -> MergeTuning {
        MergeTuning {
            window,
            workers,
            bytes_per_worker: 1,
            writes_per_worker: 1,
            min_punch: GRANULE,
        }
    }

    /// fcvm's tuning, but with every run of zero granules punched, for the tests of single zero pages.
    const EVERY_ZERO_RUN: MergeTuning = MergeTuning {
        min_punch: GRANULE,
        ..MERGE_TUNING
    };

    /// Which 4 KiB pages of the file at `path` are holes, from its SEEK_DATA and SEEK_HOLE runs.
    ///
    /// The merge punches 4 KiB granules, which a filesystem holds as holes only when its block is 4 KiB, as on the
    /// btrfs fcvm keeps snapshots on. A larger block keeps a punched granule as zeros in an allocated block. The
    /// tests keep the files it reads in `snapshot_fs_dir`.
    fn hole_pages(path: &Path) -> Vec<bool> {
        use std::os::unix::fs::MetadataExt;

        let file = std::fs::File::open(path).unwrap();
        let meta = file.metadata().unwrap();
        assert_eq!(
            meta.blksize(),
            GRANULE,
            "control: {} is on a filesystem of {}-byte blocks, which cannot hold a 4 KiB hole",
            path.display(),
            meta.blksize()
        );
        let mut holes = vec![true; meta.len().div_ceil(GRANULE) as usize];
        crate::uffd::for_each_data_run(&file, meta.len(), |start, end| {
            for page in start / GRANULE..end.div_ceil(GRANULE) {
                holes[page as usize] = false;
            }
        })
        .unwrap();
        holes
    }

    /// Which 4 KiB pages of `bytes` are all zero.
    fn zero_pages(bytes: &[u8]) -> Vec<bool> {
        bytes
            .chunks(GRANULE as usize)
            .map(|page| page.iter().all(|&byte| byte == 0))
            .collect()
    }

    /// A base of 32 pages of 0xAA and a diff whose data holds all-zero pages beside pages of bytes, alone and inside
    /// runs that hold both, with the bytes and the holes the merged base should have.
    fn zero_page_fixture() -> (
        tempfile::NamedTempFile,
        tempfile::NamedTempFile,
        Vec<u8>,
        Vec<bool>,
    ) {
        const P: u64 = 4096;
        const PAGE: usize = 4096;
        let (base, diff, expected) = merge_fixture_in(
            snapshot_fs_dir(),
            32 * P,
            &[
                // A run of two zero pages.
                (P, 2 * PAGE, 0x00),
                // A page of bytes alone.
                (4 * P, PAGE, 0xBB),
                // One run of pages 6 to 9: zeros, bytes, zeros, zeros.
                (6 * P, PAGE, 0x00),
                (7 * P, PAGE, 0xCC),
                (8 * P, 2 * PAGE, 0x00),
                // One run of pages 12 to 15 with a zero page inside.
                (12 * P, 2 * PAGE, 0xDD),
                (14 * P, PAGE, 0x00),
                (15 * P, PAGE, 0xEE),
                // Pages 20 and 21 are zeros but for the last byte of 21, which is therefore data.
                (20 * P, 2 * PAGE, 0x00),
                (22 * P - 1, 1, 0x01),
                // The last page of the file.
                (31 * P, PAGE, 0x00),
            ],
        );
        let mut holes = vec![false; 32];
        for page in [1, 2, 6, 8, 9, 14, 20, 31] {
            holes[page] = true;
        }
        (base, diff, expected, holes)
    }

    #[test]
    fn a_merge_punches_the_diffs_zero_pages_and_writes_the_rest() {
        let (base, diff, expected, holes) = zero_page_fixture();
        assert_eq!(
            hole_pages(base.path()),
            vec![false; 32],
            "control: the base starts with no holes"
        );
        let stats = merge_with(base.path(), diff.path(), &EVERY_ZERO_RUN, MERGE_IO).unwrap();
        assert_eq!(
            hole_pages(base.path()),
            holes,
            "hole layout: the merged base's holes, page by page, are not the diff's all-zero pages"
        );
        assert!(
            std::fs::read(base.path()).unwrap() == expected,
            "the merged base differs from the expected bytes"
        );
        assert_eq!(stats.diff_bytes, 14 * GRANULE);
        assert_eq!(
            (stats.punches, stats.zero_bytes, stats.unpunched_zero_bytes),
            (6, 8 * GRANULE, 0),
            "the eight zero pages, in six runs, should be punched and counted in zero_bytes"
        );
    }

    /// Write the diff's data runs into `dst` at the same offsets, as Firecracker writes the dirty
    /// pages of an in-place diff into the clone.
    fn write_diff_in_place(diff: &Path, dst: &Path) {
        use std::os::unix::fs::FileExt;

        let diff = std::fs::File::open(diff).unwrap();
        let dst = std::fs::OpenOptions::new().write(true).open(dst).unwrap();
        let len = diff.metadata().unwrap().len();
        crate::uffd::for_each_data_run(&diff, len, |start, end| {
            let mut bytes = vec![0u8; (end - start) as usize];
            diff.read_exact_at(&mut bytes, start).unwrap();
            dst.write_all_at(&bytes, start).unwrap();
        })
        .unwrap();
        dst.sync_all().unwrap();
    }

    /// A Full snapshot's memory file is created nodatacow, and keeps the flag through the
    /// way Firecracker opens it (create, no truncate, set_len to 0 and back), so a store
    /// mounted with compress-force stores the memory uncompressed.
    #[test]
    fn a_full_snapshots_memory_file_is_created_nodatacow() {
        use std::os::unix::fs::FileExt;
        let dir = tempfile::tempdir_in(snapshot_fs_dir()).unwrap();
        let path = dir.path().join("memory.bin");
        create_memory_file_nodatacow(&path, "t").unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        file.set_len(0).unwrap();
        file.set_len(1 << 20).unwrap();
        file.write_all_at(&vec![0x5Au8; 1 << 20], 0).unwrap();
        assert!(
            crate::storage::inode_flags::is_nodatacow(&file),
            "the memory file Firecracker wrote is copy-on-write, so btrfs may compress it"
        );
        // A second call leaves an existing file alone.
        create_memory_file_nodatacow(&path, "t").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), vec![0x5Au8; 1 << 20]);
    }

    /// The file a diff is merged into takes its base's nodatacow flag, so the copy of the base
    /// can share its extents (btrfs shares extents only between files whose flags agree).
    #[test]
    fn a_merge_target_takes_its_bases_nodatacow_flag() {
        let dir = tempfile::tempdir_in(snapshot_fs_dir()).unwrap();
        let nocow_base = dir.path().join("nocow-base.bin");
        create_memory_file_nodatacow(&nocow_base, "t").unwrap();
        let cow_base = dir.path().join("cow-base.bin");
        std::fs::write(&cow_base, [1u8; 4096]).unwrap();
        for (base, want) in [(&nocow_base, true), (&cow_base, false)] {
            let dst = dir.path().join(format!("merge-{want}.bin"));
            create_merge_target(base, &dst).unwrap();
            assert_eq!(
                crate::storage::inode_flags::is_nodatacow(&std::fs::File::open(&dst).unwrap()),
                want,
                "the merge target's nodatacow flag differs from its base's ({})",
                base.display()
            );
        }
    }

    /// An in-place diff over a nodatacow parent still clones it: the empty clone takes the
    /// parent's flag after btrfs refuses the first clone, instead of falling back to a sparse
    /// diff and a merge.
    #[tokio::test]
    async fn an_in_place_diff_clones_a_nodatacow_parent() {
        use std::os::unix::fs::FileExt;
        let dir = tempfile::tempdir_in(snapshot_fs_dir()).unwrap();
        let base = dir.path().join("parent.bin");
        let len = 64 * GRANULE;
        create_memory_file_nodatacow(&base, "t").unwrap();
        {
            let file = std::fs::OpenOptions::new().write(true).open(&base).unwrap();
            assert!(
                crate::storage::inode_flags::is_nodatacow(&file),
                "control: {} has the nodatacow flag",
                snapshot_fs_dir().display()
            );
            file.write_all_at(&vec![0xAAu8; len as usize], 0).unwrap();
            file.sync_all().unwrap();
        }
        let dst = dir.path().join("memory.bin");
        assert!(
            clone_base_for_in_place_diff(&base, &dst, len, "t")
                .await
                .unwrap(),
            "a nodatacow parent fell back to a sparse diff and a merge"
        );
        let clone = std::fs::File::open(&dst).unwrap();
        assert!(crate::storage::inode_flags::is_nodatacow(&clone));
        assert_eq!(std::fs::read(&dst).unwrap(), vec![0xAAu8; len as usize]);
    }

    #[tokio::test]
    async fn an_in_place_diff_ends_as_the_merge_of_the_same_diff_does() {
        let (base, diff, expected, holes) = zero_page_fixture();
        let dir = tempfile::tempdir_in(snapshot_fs_dir()).unwrap();
        let dst = dir.path().join("memory.bin");
        let len = base.as_file().metadata().unwrap().len();
        assert!(
            clone_base_for_in_place_diff(base.path(), &dst, len, "t")
                .await
                .unwrap(),
            "control: the btrfs store clones the parent's memory file"
        );
        write_diff_in_place(diff.path(), &dst);
        let stats = punch_in_place_diff(&dst, EVERY_ZERO_RUN.min_punch).unwrap();
        assert_eq!(
            hole_pages(&dst),
            holes,
            "hole layout: the in-place diff's holes, page by page, are not the diff's all-zero pages"
        );
        assert!(
            std::fs::read(&dst).unwrap() == expected,
            "the in-place diff differs from the bytes a merge gives"
        );
        assert!(
            std::fs::read(base.path()).unwrap() == vec![0xAAu8; len as usize],
            "writing the diff in place changed the parent's memory file"
        );
        assert_eq!(
            (stats.written_bytes, stats.punches, stats.zero_bytes, stats.unpunched_zero_bytes),
            (14 * GRANULE, 6, 8 * GRANULE, 0),
            "the fourteen written pages are the unshared extents, and their eight zero pages, in six runs, are punched"
        );
    }

    #[tokio::test]
    async fn an_in_place_diff_counts_exactly_the_pages_written_into_the_clone() {
        use std::os::unix::fs::FileExt;

        let (base, _diff, _expected) = merge_fixture_in(snapshot_fs_dir(), 32 * GRANULE, &[]);
        let dir = tempfile::tempdir_in(snapshot_fs_dir()).unwrap();
        let dst = dir.path().join("memory.bin");
        assert!(
            clone_base_for_in_place_diff(base.path(), &dst, 32 * GRANULE, "t")
                .await
                .unwrap()
        );
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&dst)
            .unwrap();
        assert_eq!(
            crate::storage::extents::unshared_bytes_up_to(&file, u64::MAX).unwrap(),
            0,
            "a clone nothing has written shares every extent with the parent"
        );
        file.write_all_at(&[0xBB; 4096], 4 * GRANULE).unwrap();
        file.write_all_at(&[0xCC; 8192], 7 * GRANULE).unwrap();
        file.sync_all().unwrap();
        assert_eq!(
            crate::storage::extents::unshared_bytes_up_to(&file, u64::MAX).unwrap(),
            3 * GRANULE,
            "the unshared extents are the three pages written"
        );
        assert!(
            crate::storage::extents::unshared_bytes_up_to(&file, GRANULE).unwrap() >= GRANULE,
            "a count that reaches its minimum reports at least the minimum"
        );
    }

    #[tokio::test]
    async fn an_in_place_diff_reads_only_ranges_long_enough_to_hold_a_hole() {
        use std::os::unix::fs::FileExt;

        let (base, _diff, _expected) = merge_fixture_in(snapshot_fs_dir(), 64 * GRANULE, &[]);
        let dir = tempfile::tempdir_in(snapshot_fs_dir()).unwrap();
        let dst = dir.path().join("memory.bin");
        assert!(
            clone_base_for_in_place_diff(base.path(), &dst, 64 * GRANULE, "t")
                .await
                .unwrap(),
            "control: the btrfs store clones the parent's memory file"
        );
        let file = std::fs::OpenOptions::new().write(true).open(&dst).unwrap();
        // Three single zero pages, a zero run of exactly MERGE_MIN_PUNCH, and a page of data.
        for page in [2, 5, 9] {
            file.write_all_at(&[0u8; 4096], page * GRANULE).unwrap();
        }
        file.write_all_at(&vec![0u8; MERGE_MIN_PUNCH as usize], 16 * GRANULE)
            .unwrap();
        file.write_all_at(&[0xBB; 4096], 50 * GRANULE).unwrap();
        file.sync_all().unwrap();
        let stats = punch_in_place_diff(&dst, MERGE_MIN_PUNCH).unwrap();
        let run_pages = MERGE_MIN_PUNCH / GRANULE;
        assert_eq!(
            (stats.written_bytes, stats.read_bytes),
            ((4 + run_pages) * GRANULE, MERGE_MIN_PUNCH),
            "only the range long enough to hold a hole is read"
        );
        assert_eq!((stats.punches, stats.zero_bytes), (1, MERGE_MIN_PUNCH));
        let mut holes = vec![false; 64];
        holes[16..16 + run_pages as usize].fill(true);
        assert_eq!(
            hole_pages(&dst),
            holes,
            "the long zero run is a hole and the single zero pages stay written"
        );
        let mut expected = vec![0xAAu8; 64 * 4096];
        for page in [2usize, 5, 9] {
            expected[page * 4096..(page + 1) * 4096].fill(0);
        }
        expected[16 * 4096..16 * 4096 + MERGE_MIN_PUNCH as usize].fill(0);
        expected[50 * 4096..51 * 4096].fill(0xBB);
        assert!(
            std::fs::read(&dst).unwrap() == expected,
            "the in-place diff's bytes changed"
        );
    }

    #[tokio::test]
    async fn an_in_place_diff_keeps_its_zeros_where_the_filesystem_refuses_to_punch() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let (base, diff, expected, _holes) = zero_page_fixture();
        let dir = tempfile::tempdir_in(snapshot_fs_dir()).unwrap();
        let dst = dir.path().join("memory.bin");
        let len = base.as_file().metadata().unwrap().len();
        assert!(
            clone_base_for_in_place_diff(base.path(), &dst, len, "t")
                .await
                .unwrap(),
            "control: the btrfs store clones the parent's memory file"
        );
        write_diff_in_place(diff.path(), &dst);
        let asked = AtomicU64::new(0);
        let refuse = |_: &std::fs::File, _: u64, _: u64| {
            asked.fetch_add(1, Ordering::SeqCst);
            Err(nix::errno::Errno::EOPNOTSUPP)
        };
        let stats = punch_in_place_diff_with(&dst, EVERY_ZERO_RUN.min_punch, &refuse).unwrap();
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "a refused punch is not asked again"
        );
        // The first range written, pages 1 and 2, is all zeros: its punch is refused, its two
        // pages are counted apart, and no later range is read.
        assert_eq!(
            (
                stats.punches,
                stats.zero_bytes,
                stats.unpunched_zero_bytes,
                stats.read_bytes
            ),
            (0, 0, 2 * GRANULE, 2 * GRANULE),
            "after a refused punch nothing more is read or punched"
        );
        assert!(
            std::fs::read(&dst).unwrap() == expected,
            "the in-place diff differs from the bytes a merge gives"
        );
    }

    #[test]
    fn a_diff_whose_size_cannot_be_measured_counts_as_nothing_written() {
        assert_eq!(diff_bytes_written("t", Ok(5 * GRANULE)), 5 * GRANULE);
        assert_eq!(
            diff_bytes_written("t", Err(std::io::Error::other("FIEMAP refused"))),
            0,
            "a diff of unknown size must fall under the minimum so it is retried as Full: \
             the dump consumed the dirty bitmap, and the VM's next diff would miss its pages"
        );
    }

    #[tokio::test]
    async fn a_parent_of_another_length_is_merged_instead() {
        let (base, _diff, _expected) = merge_fixture_in(snapshot_fs_dir(), 32 * GRANULE, &[]);
        let dir = tempfile::tempdir_in(snapshot_fs_dir()).unwrap();
        let dst = dir.path().join("memory.bin");
        assert!(
            !clone_base_for_in_place_diff(base.path(), &dst, 64 * GRANULE, "t").await.unwrap(),
            "Firecracker truncates a memory file of another length, so it cannot take the diff in place"
        );
        assert!(!dst.exists(), "a refused clone leaves no file");
    }

    #[tokio::test]
    async fn a_store_that_cannot_clone_merges_instead() {
        let (base, _diff, _expected) = merge_fixture_in(Path::new("/dev/shm"), 32 * GRANULE, &[]);
        let dir = tempfile::tempdir_in("/dev/shm").unwrap();
        let dst = dir.path().join("memory.bin");
        assert!(
            !clone_base_for_in_place_diff(base.path(), &dst, 32 * GRANULE, "t")
                .await
                .unwrap(),
            "tmpfs cannot clone, so the diff is written to memory.diff and merged"
        );
        assert!(!dst.exists(), "a refused clone leaves no file");
    }

    #[test]
    fn a_merge_writes_zeros_where_the_filesystem_refuses_to_punch() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let asked = AtomicU64::new(0);
        let refuse = |_: &std::fs::File, _: u64, _: u64| -> nix::Result<()> {
            asked.fetch_add(1, Ordering::SeqCst);
            Err(nix::errno::Errno::EOPNOTSUPP)
        };
        let write = |write: &MergeWrite,
                     base: &std::fs::File,
                     diff: &std::fs::File,
                     shared: &MergeShared,
                     buffer: &mut Vec<u8>|
         -> Result<MergeStats> {
            write.apply_with(base, diff, shared, buffer, &refuse)
        };
        let io = MergeIo {
            write: &write,
            ..MERGE_IO
        };
        let (base, diff, expected, _holes) = zero_page_fixture();
        let stats = merge_with(base.path(), diff.path(), &EVERY_ZERO_RUN, io).unwrap();
        assert!(
            std::fs::read(base.path()).unwrap() == expected,
            "the merged base differs from the expected bytes"
        );
        assert_eq!(
            (stats.punches, stats.zero_bytes, stats.unpunched_zero_bytes),
            (0, 0, 8 * GRANULE),
            "the eight zero pages the filesystem refused to punch should be counted as written"
        );
        assert_eq!(
            hole_pages(base.path()),
            vec![false; 32],
            "a merge whose punches were all refused left holes"
        );
        // One worker meets the six zero runs, and the first refusal holds for the rest of the merge.
        assert_eq!(
            (stats.workers, asked.load(Ordering::SeqCst)),
            (1, 1),
            "after one EOPNOTSUPP the merge asked the filesystem to punch again"
        );

        // Four workers, each with zero runs in its window: each can be inside a punch before any refusal is known,
        // and none asks after one.
        asked.store(0, Ordering::SeqCst);
        let (base, diff, expected, _holes) = zero_page_fixture();
        let stats = merge_with(base.path(), diff.path(), &cut_by(8 * GRANULE, 4), io).unwrap();
        assert!(
            std::fs::read(base.path()).unwrap() == expected,
            "the merged base differs from the expected bytes"
        );
        assert_eq!(stats.unpunched_zero_bytes, 8 * GRANULE);
        assert!(
            stats.workers == 4 && asked.load(Ordering::SeqCst) <= 4,
            "{} workers asked for {} punches: a worker asked again after a refusal",
            stats.workers,
            asked.load(Ordering::SeqCst)
        );

        // Any other refusal fails the merge.
        let fail =
            |_: &std::fs::File, _: u64, _: u64| -> nix::Result<()> { Err(nix::errno::Errno::EIO) };
        let write = |write: &MergeWrite,
                     base: &std::fs::File,
                     diff: &std::fs::File,
                     shared: &MergeShared,
                     buffer: &mut Vec<u8>|
         -> Result<MergeStats> {
            write.apply_with(base, diff, shared, buffer, &fail)
        };
        let io = MergeIo {
            write: &write,
            ..MERGE_IO
        };
        let (base, diff, _expected, _holes) = zero_page_fixture();
        let error = merge_with(base.path(), diff.path(), &EVERY_ZERO_RUN, io)
            .expect_err("a merge whose punch failed with EIO is not a merge");
        let error = format!("{error:#}");
        assert!(
            error.contains("punching a hole") && error.contains("EIO"),
            "{error}"
        );
    }

    #[test]
    fn granule_runs_write_a_granule_a_piece_holds_only_part_of() {
        // A piece from 100 bytes before a granule boundary to 50 bytes past the next, all zeros: the two partial
        // granules are written and the whole one between them is punched.
        let start = 7 * GRANULE - 100;
        let data = vec![0u8; 100 + GRANULE as usize + 50];
        let runs: Vec<_> = granule_runs(start, &data).collect();
        assert_eq!(
            runs,
            vec![(0..100, false), (100..4196, true), (4196..4246, false)]
        );

        // One nonzero byte makes its granule data, and runs of the same kind are joined.
        let mut data = vec![0u8; 4 * GRANULE as usize];
        data[2 * GRANULE as usize + 7] = 1;
        let runs: Vec<_> = granule_runs(3 * GRANULE, &data).collect();
        assert_eq!(
            runs,
            vec![(0..8192, true), (8192..12288, false), (12288..16384, true)]
        );
    }

    #[test]
    fn piece_runs_write_a_zero_run_shorter_than_the_minimum_with_the_data_beside_it() {
        let g = GRANULE as usize;
        // Granules: zero, data, zero, zero, zero, data, zero.
        let mut data = vec![0u8; 7 * g];
        data[g] = 1;
        data[5 * g] = 1;
        let runs: Vec<_> = piece_runs(0, &data, 3 * GRANULE).collect();
        assert_eq!(
            runs,
            vec![
                (0..2 * g, false),
                (2 * g..5 * g, true),
                (5 * g..7 * g, false)
            ]
        );
        // With every zero run punched, the single zero granules are holes too.
        let runs: Vec<_> = piece_runs(0, &data, GRANULE).collect();
        assert_eq!(
            runs,
            vec![
                (0..g, true),
                (g..2 * g, false),
                (2 * g..5 * g, true),
                (5 * g..6 * g, false),
                (6 * g..7 * g, true)
            ]
        );
    }

    #[test]
    fn a_merge_punches_a_zero_run_of_the_minimum_length_and_writes_a_shorter_one() {
        let min = MERGE_MIN_PUNCH;
        // A zero run one granule short of the minimum, a page of bytes, and a zero run of the minimum.
        let (base, diff, expected) = merge_fixture_in(
            snapshot_fs_dir(),
            4 * min,
            &[
                (0, (min - GRANULE) as usize, 0x00),
                (min, GRANULE as usize, 0x5A),
                (2 * min, min as usize, 0x00),
            ],
        );
        let stats = merge_diff_snapshot(base.path(), diff.path()).unwrap();
        assert!(
            std::fs::read(base.path()).unwrap() == expected,
            "the merged base differs from the expected bytes"
        );
        let mut holes = vec![false; (4 * min / GRANULE) as usize];
        holes[(2 * min / GRANULE) as usize..(3 * min / GRANULE) as usize].fill(true);
        assert_eq!(
            hole_pages(base.path()),
            holes,
            "hole layout: only the zero run of MERGE_MIN_PUNCH bytes should be a hole"
        );
        assert_eq!(
            (stats.punches, stats.zero_bytes, stats.unpunched_zero_bytes),
            (1, min, 0)
        );
    }

    #[test]
    fn a_piece_makes_no_write_or_punch_once_the_stop_is_raised() {
        use std::sync::atomic::{AtomicU64, Ordering};

        // One piece of 64 granules that alternate zero and bytes, so 64 runs, the first of them zero.
        let runs: Vec<(u64, usize, u8)> = (0..64u64)
            .map(|granule| {
                let byte = if granule % 2 == 0 { 0 } else { 0xB7 };
                (granule * GRANULE, GRANULE as usize, byte)
            })
            .collect();
        let (base, diff, _expected) = merge_fixture(64 * GRANULE, &runs);
        let shared = MergeShared::new(GRANULE);
        let punches = AtomicU64::new(0);
        // Another worker fails while this one punches the piece's first run.
        let punch = |_: &std::fs::File, _: u64, _: u64| -> nix::Result<()> {
            punches.fetch_add(1, Ordering::SeqCst);
            shared.stop.store(true, Ordering::SeqCst);
            Ok(())
        };
        let piece = MergeWrite {
            start: 0,
            end: 64 * GRANULE,
        };
        let stats = piece
            .apply_with(
                base.as_file(),
                diff.as_file(),
                &shared,
                &mut Vec::new(),
                &punch,
            )
            .unwrap();
        assert_eq!(
            punches.load(Ordering::SeqCst),
            1,
            "the piece asked for another punch after the stop was raised"
        );
        assert!(
            std::fs::read(base.path())
                .unwrap()
                .iter()
                .all(|&byte| byte == 0xAA),
            "the piece wrote to the base after the stop was raised"
        );
        assert_eq!((stats.punches, stats.zero_bytes), (1, GRANULE));
    }

    #[test]
    fn a_merge_refuses_a_window_that_splits_a_granule() {
        // Two workers would each hold part of one granule, and a zero granule split that way could not be punched.
        let (base, diff, _expected) = merge_fixture(64 * 1024, &[(4096, 4096, 0xD3)]);
        let error = merge_with(base.path(), diff.path(), &cut_by(6000, 1), MERGE_IO)
            .expect_err("a window of 6000 bytes is not a whole number of granules");
        assert!(
            format!("{error:#}").contains("not a multiple of"),
            "{error:#}"
        );
    }

    #[test]
    fn a_merge_holds_the_same_bytes_at_any_window_with_any_number_of_workers() {
        use std::sync::atomic::{AtomicU64, Ordering};

        // 3 MiB and 12 KiB: the last window of the larger sizes is cut short by the end of the file.
        let len: u64 = 3 * 1024 * 1024 + 12 * 1024;
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut runs = Vec::new();
        for i in 0..200u64 {
            let offset = next() % (len / 4096) * 4096;
            let pages = [1u64, 1, 1, 2, 5, 40][(next() % 6) as usize];
            let run_len = (pages * 4096).min(len - offset) as usize;
            // Every fifth run is zeros, which the base should get as holes wherever no later run lands on them.
            let byte = if i % 5 == 0 { 0 } else { (i % 200) as u8 + 1 };
            runs.push((offset, run_len, byte));
        }
        let mut found = None;
        for window in [4096u64, 16384, 65536, 1024 * 1024, 8 * 1024 * 1024] {
            let mut with_one_worker = None;
            for workers in [1u64, 3, 16] {
                let (base, diff, expected) = merge_fixture_in(snapshot_fs_dir(), len, &runs);
                let applied = AtomicU64::new(0);
                let write = |write: &MergeWrite,
                             base: &std::fs::File,
                             diff: &std::fs::File,
                             shared: &MergeShared,
                             buffer: &mut Vec<u8>|
                 -> Result<MergeStats> {
                    applied.fetch_add(write.bytes(), Ordering::SeqCst);
                    write.apply(base, diff, shared, buffer)
                };
                let io = MergeIo {
                    write: &write,
                    ..MERGE_IO
                };
                let stats =
                    merge_with(base.path(), diff.path(), &cut_by(window, workers), io).unwrap();
                let case = format!("window {window}, {workers} workers");
                assert!(
                    std::fs::read(base.path()).unwrap() == expected,
                    "{case}: the merged base differs from the expected bytes"
                );
                // The base is 0xAA, so a zero page of the merged base is a zero page of the diff.
                let zero = zero_pages(&expected);
                let holes = hole_pages(base.path());
                assert!(
                    holes == zero,
                    "{case}: page {:?} of the merged base is a hole where the diff's page is not all zero, or the \
                     other way round",
                    holes.iter().zip(&zero).position(|(hole, zero)| hole != zero)
                );
                assert_eq!(
                    stats.zero_bytes,
                    zero.iter().filter(|&&page| page).count() as u64 * GRANULE,
                    "{case}: zero_bytes is not the bytes of the diff's all-zero pages"
                );
                assert_eq!(
                    applied.load(Ordering::SeqCst),
                    stats.diff_bytes,
                    "{case}: the bytes the writes held are not the diff's bytes"
                );
                assert_eq!(
                    *found.get_or_insert((stats.diff_bytes, stats.runs, stats.zero_bytes)),
                    (stats.diff_bytes, stats.runs, stats.zero_bytes),
                    "{case}: the same diff holds the same data in the same runs however it is merged"
                );
                assert_eq!(stats.workers, workers, "{case}");
                // The writes are the same whichever worker makes them.
                let but_for_workers = MergeStats {
                    workers: 0,
                    ..stats
                };
                assert_eq!(
                    *with_one_worker.get_or_insert(but_for_workers),
                    but_for_workers,
                    "{case}: not the writes one worker makes"
                );
            }
        }
    }

    #[test]
    fn a_run_longer_than_a_window_goes_out_in_pieces() {
        const K: u64 = 1024;
        // One run of 300 KiB at 100 KiB, windows of 64 KiB: 100-128, 128-192, 192-256, 256-320, 320-384 and
        // 384-400 KiB.
        let (base, diff, expected) = merge_fixture(1024 * K, &[(100 * K, 300 * 1024, 0xC7)]);
        let stats = merge_with(base.path(), diff.path(), &cut_by(64 * K, 1), MERGE_IO).unwrap();
        assert!(std::fs::read(base.path()).unwrap() == expected);
        assert_eq!(
            stats,
            MergeStats {
                diff_bytes: 300 * K,
                // Counted once, in the window it begins in.
                runs: 1,
                writes: 6,
                punches: 0,
                zero_bytes: 0,
                unpunched_zero_bytes: 0,
                workers: 1,
            }
        );
    }

    #[test]
    fn a_merge_refuses_files_of_different_lengths_and_a_tuning_with_no_worker() {
        let (base, _unused, _expected) = merge_fixture(64 * 1024, &[]);
        let (_other_base, longer_diff, _other_expected) =
            merge_fixture(128 * 1024, &[(4096, 4096, 0xD1)]);
        let error = merge_with(base.path(), longer_diff.path(), &cut_by(65536, 1), MERGE_IO)
            .expect_err("a 64 KiB base and a 128 KiB diff are not the same guest memory");
        assert!(
            format!("{error:#}").contains("not snapshots of the same guest memory"),
            "{error:#}"
        );
        assert!(
            std::fs::read(base.path())
                .unwrap()
                .iter()
                .all(|&byte| byte == 0xAA),
            "the refused merge wrote to the base"
        );

        let (base, diff, _expected) = merge_fixture(64 * 1024, &[(4096, 4096, 0xD2)]);
        let error = merge_with(base.path(), diff.path(), &cut_by(65536, 0), MERGE_IO)
            .expect_err("no worker cannot merge");
        assert!(
            format!("{error:#}").contains("at least one worker"),
            "{error:#}"
        );
    }

    #[test]
    fn a_merge_takes_workers_for_what_it_writes_not_for_the_size_of_the_file() {
        const K: u64 = 1024;
        // 1 MiB is 16 windows, and 16 workers are allowed: one for each 64 KiB or each 4 writes.
        let tuning = MergeTuning {
            window: 64 * K,
            workers: 16,
            bytes_per_worker: 64 * K,
            writes_per_worker: 4,
            min_punch: GRANULE,
        };
        // Three pages across the file are 12 KiB in three writes: one worker.
        let (base, diff, expected) = merge_fixture(
            1024 * K,
            &[
                (8 * K, 4096, 0xC1),
                (500 * K, 4096, 0xC2),
                (1000 * K, 4096, 0xC3),
            ],
        );
        let stats = merge_with(base.path(), diff.path(), &tuning, MERGE_IO).unwrap();
        assert!(std::fs::read(base.path()).unwrap() == expected);
        assert_eq!(
            (stats.workers, stats.writes),
            (1, 3),
            "12 KiB in three writes should take one worker, however long the file is"
        );

        // 64 KiB in each of four windows is 256 KiB in four writes: four workers by the bytes.
        let runs: Vec<(u64, usize, u8)> = (0..4u64)
            .map(|i| (i * 256 * K, 64 * 1024usize, 0xD0 + i as u8))
            .collect();
        let (base, diff, expected) = merge_fixture(1024 * K, &runs);
        let stats = merge_with(base.path(), diff.path(), &tuning, MERGE_IO).unwrap();
        assert!(std::fs::read(base.path()).unwrap() == expected);
        assert_eq!((stats.workers, stats.writes), (4, 4));

        // Twelve single pages far apart are 48 KiB, one worker by the bytes, in twelve writes: three workers.
        let runs: Vec<(u64, usize, u8)> = (0..12u64)
            .map(|i| (i * 80 * K, 4096usize, 0xE0 + i as u8))
            .collect();
        let (base, diff, expected) = merge_fixture(1024 * K, &runs);
        let stats = merge_with(base.path(), diff.path(), &tuning, MERGE_IO).unwrap();
        assert!(std::fs::read(base.path()).unwrap() == expected);
        assert_eq!((stats.workers, stats.writes), (3, 12));
    }

    #[test]
    fn a_failed_write_stops_the_other_workers_before_their_next_write() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{Duration, Instant};

        const K: u64 = 1024;
        // Four windows of 64 KiB for four workers, three single pages in each.
        let mut runs = Vec::new();
        for window in 0..4u64 {
            for page in [1u64, 5, 9] {
                runs.push((
                    window * 64 * K + page * 4096,
                    4096usize,
                    0xF0 + window as u8,
                ));
            }
        }
        let (base, diff, _expected) = merge_fixture(256 * K, &runs);
        let shared = MergeShared::new(GRANULE);
        let entered = AtomicU64::new(0);
        let applied = AtomicU64::new(0);
        let wait_for = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !done() {
                assert!(Instant::now() < deadline, "waited 30 s for {what}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        // The first window's write fails once the other three workers are each inside the first write of a
        // window of their own, and they stay there until the stop has been raised. The count below then does not
        // depend on which thread ran first.
        let write = |write: &MergeWrite,
                     base: &std::fs::File,
                     diff: &std::fs::File,
                     shared: &MergeShared,
                     buffer: &mut Vec<u8>|
         -> Result<MergeStats> {
            if write.start < 64 * K {
                wait_for("the other three workers to begin a write", &|| {
                    entered.load(Ordering::SeqCst) == 3
                });
                anyhow::bail!("the first window could not be written");
            }
            entered.fetch_add(1, Ordering::SeqCst);
            wait_for("the failed worker to raise the stop", &|| {
                shared.stop.load(Ordering::SeqCst)
            });
            applied.fetch_add(1, Ordering::SeqCst);
            write.apply(base, diff, shared, buffer)
        };
        let io = MergeIo {
            write: &write,
            ..MERGE_IO
        };
        let error = merge_pass(
            base.path(),
            diff.path(),
            256 * K,
            64 * K,
            4,
            &shared,
            Some(io),
        )
        .expect_err("a merge with a failed write is not a merge");
        assert!(
            format!("{error:#}").contains("the first window could not be written"),
            "{error:#}"
        );
        assert_eq!(
            applied.load(Ordering::SeqCst),
            3,
            "each of the other three workers finishes the write it was in and makes no other of its window's three"
        );
    }

    #[test]
    fn a_merge_flushes_the_base_after_its_last_write_and_fails_when_the_flush_fails() {
        use std::sync::atomic::{AtomicU64, Ordering};

        const K: u64 = 1024;
        let runs = [
            (4 * K, 4096usize, 0xA1u8),
            (100 * K, 4096, 0xA2),
            (200 * K, 4096, 0xA3),
        ];
        let (base, diff, _expected) = merge_fixture(256 * K, &runs);
        let written = AtomicU64::new(0);
        let flushes = AtomicU64::new(0);
        let written_at_flush = AtomicU64::new(u64::MAX);
        let write = |write: &MergeWrite,
                     base: &std::fs::File,
                     diff: &std::fs::File,
                     shared: &MergeShared,
                     buffer: &mut Vec<u8>|
         -> Result<MergeStats> {
            let stats = write.apply(base, diff, shared, buffer)?;
            written.fetch_add(1, Ordering::SeqCst);
            Ok(stats)
        };
        let flush = |file: &std::fs::File| -> std::io::Result<()> {
            flushes.fetch_add(1, Ordering::SeqCst);
            written_at_flush.store(written.load(Ordering::SeqCst), Ordering::SeqCst);
            file.sync_all()
        };
        let io = MergeIo {
            write: &write,
            flush: &flush,
        };
        let tuning = cut_by(64 * K, 4);
        let stats = merge_with(base.path(), diff.path(), &tuning, io).unwrap();
        assert_eq!(stats.writes, 3);
        assert_eq!(
            (
                flushes.load(Ordering::SeqCst),
                written_at_flush.load(Ordering::SeqCst)
            ),
            (1, 3),
            "the merge should flush the base once, after its three writes"
        );

        // The kernel reports an error it met writing the file back at the flush, after every write succeeded.
        let (base, diff, _expected) = merge_fixture(256 * K, &runs);
        let failing = |_: &std::fs::File| -> std::io::Result<()> {
            Err(std::io::Error::other("the disk went away"))
        };
        let io = MergeIo {
            flush: &failing,
            ..MERGE_IO
        };
        let error = merge_with(base.path(), diff.path(), &tuning, io)
            .expect_err("a merge whose flush failed is not a merge");
        let error = format!("{error:#}");
        assert!(
            error.contains("flushing the merged memory file")
                && error.contains("the disk went away"),
            "{error}"
        );
    }

    /// A merge seeks for the diff's data in loops of its own (`window_writes`, `diff_has_data_at`), not through
    /// `uffd::for_each_data_run`, so it gives the diff the flush a walk needs itself, before either pass
    /// starts. No fake filesystem misreports dirty pages to SEEK_HOLE, so the order is pinned by the source.
    #[test]
    fn a_merge_flushes_its_diff_before_it_seeks_for_its_data() {
        let source = include_str!("common.rs");
        let start = source
            .find("\nfn merge_with(")
            .expect("merge_with is gone from common.rs");
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").expect("merge_with has no end")];
        let flush = body
            .find("crate::uffd::flush_for_hole_walk(&diff)")
            .expect("merge_with no longer flushes the diff before its hole walks");
        let first_pass = body.find("merge_pass(").expect("merge_with has no pass");
        assert!(
            flush < first_pass,
            "the diff must be flushed before the first pass seeks for its data"
        );
        // Control: the seeks are where this test says they are, and nowhere else in the file's own code.
        let code = &source[..source
            .find("\n#[cfg(test)]\nmod tests {")
            .expect("the tests")];
        assert_eq!(
            code.matches("Whence::Seek").count(),
            3,
            "common.rs seeks for data and holes in window_writes and diff_has_data_at, which merge_with \
             covers; a seek anywhere else needs a flush before it"
        );
    }

    #[test]
    fn fcvm_merges_with_a_flush_that_syncs_the_file() {
        // The test above shows a merge calls its flush and reports its error. What fcvm passes as the flush is one
        // line of source, and nothing a test can read back says whether a file's bytes reached the disk.
        let source = include_str!("common.rs");
        let start = source
            .find("\nconst MERGE_IO: MergeIo<'static> = MergeIo {")
            .expect("MERGE_IO is gone from common.rs");
        let body = &source[start..];
        let body = &body[..body.find("\n};\n").expect("MERGE_IO has no end")];
        assert!(
            body.contains("\n    flush: &std::fs::File::sync_all,"),
            "fcvm no longer flushes a merged memory file with sync_all: {body}"
        );
    }

    #[test]
    fn test_parent_snapshot_set_on_full() {
        // Full snapshots should have parent_snapshot = None
        let state = make_vm_state("vm-AAA", None);
        let config = build_snapshot_config(
            &state,
            "my-snap",
            SnapshotType::User,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        assert!(config.parent_snapshot.is_none());
    }

    #[test]
    fn test_parent_snapshot_serialization_roundtrip() {
        // parent_snapshot should survive JSON serialization
        let state = make_vm_state("vm-AAA", None);
        let mut config = build_snapshot_config(
            &state,
            "startup",
            SnapshotType::System,
            Path::new("/tmp/snap"),
            vec![],
            vec![],
            None,
        )
        .unwrap();
        config.parent_snapshot = Some("pre-start-abc123".to_string());

        let json = serde_json::to_string(&config).unwrap();
        let deserialized: crate::storage::SnapshotConfig = serde_json::from_str(&json).unwrap();

        assert_eq!(
            deserialized.parent_snapshot,
            Some("pre-start-abc123".to_string())
        );
    }

    #[test]
    fn test_parent_snapshot_backward_compatible() {
        // Old config.json without parent_snapshot should deserialize with None
        let json = r#"{
            "name": "old-snap",
            "vm_id": "vm-OLD",
            "generation_id": "3f53da72-8c67-4ec7-8f3d-d25367129872",
            "network_boundary_version": 1,
            "container_start_version": 1,
            "source_vsock_socket_path": "/runtime/vm-OLD/vsock.sock",
            "memory_path": "/tmp/memory.bin",
            "vmstate_path": "/tmp/vmstate.bin",
            "disk_path": "/tmp/disk.raw",
            "created_at": "2026-01-01T00:00:00Z",
            "snapshot_type": "User",
            "kind": "Full",
            "metadata": {
                "image": "nginx:alpine",
                "vcpu": 2,
                "memory_mib": 1024,
                "network_config": {
                    "tap_device": "tap0",
                    "guest_mac": "02:00:00:00:00:00",
                    "guest_ip": "10.0.2.100/24",
                    "host_ip": "10.0.2.2"
                },
                "volumes": [],
                "health_check_url": null,
                "health_check_timeout": 5,
                "hugepages": false,
                "extra_disks": [],
                "port_mappings": [],
                "network_mode": "rootless",
                "tty": false,
                "interactive": false
            }
        }"#;

        let config: crate::storage::SnapshotConfig = serde_json::from_str(json).unwrap();
        assert!(
            config.parent_snapshot.is_none(),
            "missing field should default to None"
        );
    }

    #[test]
    fn test_parent_chain_walkable() {
        // Simulate a chain: pre-start (Full) → startup (Diff) → user-snap (Diff)
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let snap_root = tmp.path();

        // Helper to write a snapshot config to disk
        let write_config = |name: &str, parent: Option<&str>, vm_id: &str| {
            let dir = snap_root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let state = make_vm_state(vm_id, None);
            let mut config = build_snapshot_config(
                &state,
                name,
                SnapshotType::System,
                &dir,
                vec![],
                vec![],
                None,
            )
            .unwrap();
            config.parent_snapshot = parent.map(|s| s.to_string());
            let json = serde_json::to_string_pretty(&config).unwrap();
            std::fs::write(dir.join("config.json"), &json).unwrap();
        };

        write_config("pre-start-abc", None, "vm-AAA");
        write_config("startup-def", Some("pre-start-abc"), "vm-AAA");
        write_config("my-snap", Some("startup-def"), "vm-BBB");

        // Walk the chain from user_snap back to root
        let mut chain = vec![];
        let mut current_name = Some("my-snap".to_string());
        while let Some(name) = current_name {
            let dir = snap_root.join(&name);
            let config_json = std::fs::read_to_string(dir.join("config.json")).unwrap();
            let config: crate::storage::SnapshotConfig =
                serde_json::from_str(&config_json).unwrap();
            chain.push(config.name.clone());
            current_name = config.parent_snapshot.clone();
        }

        assert_eq!(chain, vec!["my-snap", "startup-def", "pre-start-abc"]);
    }

    /// #608 diagnostic scanner: recover embedded rootfs vm-disks ids from a binary blob,
    /// de-duplicated, ignoring binary noise, non-canonical paths, and — crucially — a
    /// non-rootfs external disk that merely lives under a vm-disks dir.
    #[test]
    fn test_rootfs_disk_vm_ids_in_vmstate() {
        let mut buf: Vec<u8> = vec![0x00, 0xFF, 0x07];
        buf.extend_from_slice(b"/mnt/fcvm-btrfs/vm-disks/vm-aaa111/disks/rootfs.raw");
        buf.push(0x13);
        // a second, distinct rootfs (different vm)
        buf.extend_from_slice(b"/mnt/fcvm-btrfs/vm-disks/vm-bbb222/disks/rootfs.raw");
        // duplicate of the first -> deduped
        buf.extend_from_slice(b"/mnt/fcvm-btrfs/vm-disks/vm-aaa111/disks/rootfs.raw");
        // an external (non-rootfs) disk under a vm-disks dir -> must be ignored
        buf.extend_from_slice(b"/mnt/fcvm-btrfs/vm-disks/vm-ext999/disks/data.raw");
        buf.extend_from_slice(b"\x00garbage");

        let mut ids = rootfs_disk_vm_ids_in_bytes(&buf);
        ids.sort();
        assert_eq!(ids, vec!["vm-aaa111".to_string(), "vm-bbb222".to_string()]);

        assert!(rootfs_disk_vm_ids_in_bytes(&[]).is_empty());
    }

    /// The scanner reads a rootfs path of the bucketed layout and of the flat one before it.
    #[test]
    fn the_rootfs_scanner_reads_both_layouts() {
        let mut buf: Vec<u8> = Vec::new();
        buf.extend_from_slice(b"/data/vm-disks/3c/vm-aaa111/disks/rootfs.raw\x00");
        buf.extend_from_slice(b"/data/vm-disks/vm-bbb222/disks/rootfs.raw\x00");
        let mut ids = rootfs_disk_vm_ids_in_bytes(&buf);
        ids.sort();
        assert_eq!(ids, ["vm-aaa111", "vm-bbb222"]);
    }

    /// A restore takes its source directories from the paths the snapshot recorded, so a
    /// snapshot made with the flat layout (`vm-disks/<id>`) and one made with the bucketed
    /// layout (`vm-disks/<bucket>/<id>`) pass the coverage check (#608) through the same
    /// function and come back with the directory each recorded; one whose rootfs is another
    /// VM's, or under another data directory, is refused.
    #[test]
    fn a_snapshot_of_either_layout_restores_from_the_directory_it_recorded() {
        let id = "vm-0123456789abcdef0123456789abcdef";
        let vm_disks = paths::vm_disks_dir();
        let flat = vm_disks.join(id);
        let bucketed = paths::vm_disk_dir(id);
        let dir = tempfile::tempdir().unwrap();
        let vmstate = dir.path().join("vmstate.bin");
        let state = |rootfs: &Path, extra: &Path| {
            let mut bytes = b"\x00\x10".to_vec();
            bytes.extend_from_slice(rootfs.as_os_str().as_encoded_bytes());
            bytes.extend_from_slice(b"\x00\x22");
            bytes.extend_from_slice(extra.as_os_str().as_encoded_bytes());
            bytes.push(0);
            bytes
        };
        for recorded in [&flat, &bucketed] {
            std::fs::write(
                &vmstate,
                state(
                    &recorded.join("disks/rootfs.raw"),
                    &recorded.join("vsock.sock"),
                ),
            )
            .unwrap();
            let dirs = assert_vmstate_rootfs_covered(&vmstate, id, None).unwrap();
            assert_eq!(
                dirs,
                std::slice::from_ref(recorded),
                "{}",
                recorded.display()
            );
        }
        let sibling = paths::vm_disk_dir("vm-ffffffffffffffffffffffffffffffff");
        std::fs::write(&vmstate, state(&sibling.join("disks/rootfs.raw"), &sibling)).unwrap();
        assert!(assert_vmstate_rootfs_covered(&vmstate, id, None).is_err());
        let elsewhere = Path::new("/other-data/vm-disks").join(id);
        std::fs::write(
            &vmstate,
            state(&elsewhere.join("disks/rootfs.raw"), &elsewhere),
        )
        .unwrap();
        assert!(assert_vmstate_rootfs_covered(&vmstate, id, None).is_err());
    }

    /// A snapshot made before the runtime directories moved to tmpfs records its vsock
    /// socket in the source's disk directory (`vm-disks/<bucket>/<id>/vsock.sock`), a later
    /// one in the source's runtime directory (`<runtime>/vm/<v>/vsock.sock`). Both restore,
    /// through the functions a restore calls in the order it calls them, whatever the load
    /// overrides:
    ///
    /// - with the vsock path overridden (Firecracker 1.16.0 and later) the override names
    ///   the clone's runtime directory and only the source's disk directory is redirected;
    /// - with nothing overridden the source vsock directory the snapshot recorded goes to
    ///   the clone's runtime directory and the source's disks to the clone's disk directory
    ///   (split at `disks/` when the snapshot kept both in one directory);
    /// - with the drives overridden too nothing is redirected.
    #[test]
    fn a_snapshot_of_either_vsock_layout_restores_with_override_or_redirect() {
        let source = "vm-0123456789abcdef0123456789abcdef";
        let clone = "vm-fedcba9876543210fedcba9876543210";
        let runtime = Path::new("/run/fcvm-1000/0123456789abcdef/boot-0123456789abcdef");
        let source_disk = paths::vm_disk_dir(source);
        let clone_disk = paths::vm_disk_dir(clone);
        let clone_runtime = paths::vm_runtime_dir_under(runtime, clone);
        let clone_vsock = clone_runtime.join("vsock.sock");
        let before = source_disk.join("vsock.sock");
        let after = paths::vm_runtime_dir_under(runtime, source).join("vsock.sock");
        let versions = [
            ("override", "Firecracker v1.16.0"),
            ("redirect", "Firecracker v1.15.2"),
            ("drives", "Firecracker v1.17.0+fcvm.drive-overrides"),
        ];
        let dir = tempfile::tempdir().unwrap();
        let vmstate = dir.path().join("vmstate.bin");
        let own = |path: &Path| (path.to_path_buf(), path.to_path_buf());
        for (layout, recorded) in [("before", &before), ("after", &after)] {
            let mut bytes = b"\x00\x10".to_vec();
            bytes.extend_from_slice(
                source_disk
                    .join("disks/rootfs.raw")
                    .as_os_str()
                    .as_encoded_bytes(),
            );
            bytes.extend_from_slice(b"\x00\x22");
            bytes.extend_from_slice(recorded.as_os_str().as_encoded_bytes());
            bytes.push(0);
            std::fs::write(&vmstate, &bytes).unwrap();
            let source_dirs = assert_vmstate_rootfs_covered(&vmstate, source, None).unwrap();
            assert_eq!(source_dirs, std::slice::from_ref(&source_disk), "{layout}");
            assert_vmstate_vsock_source_matches(&vmstate, recorded).unwrap();
            for (mode, version) in versions {
                let case = format!("snapshot {layout} the move, {mode}");
                let version = parse_firecracker_version(version).unwrap();
                let vsock_override = snapshot_load_vsock_override(version, &clone_vsock);
                let drive_overrides = snapshot_load_drive_overrides(
                    version,
                    vsock_override.is_some(),
                    &bytes,
                    &source_dirs,
                    recorded,
                    &[],
                    &clone_disk.join("disks"),
                );
                let overrides = overrides_of(drive_overrides.is_some(), vsock_override.is_some());
                let made = clone_redirect_pairs(
                    &source_dirs,
                    recorded,
                    None,
                    &clone_runtime,
                    &clone_disk,
                    overrides,
                );
                if (mode, layout) == ("redirect", "after") {
                    let error = format!("{:#}", made.expect_err(&case));
                    assert!(
                        error.contains("older than 1.16.0") && error.contains("vsock socket"),
                        "{case}: a Firecracker without the vsock override refuses a snapshot \
                         whose socket is on tmpfs: {error}"
                    );
                    continue;
                }
                let (pairs, target) = made.unwrap();
                assert_eq!(target, clone_runtime, "{case}");
                assert_eq!(
                    vsock_override.map(|vsock| PathBuf::from(vsock.uds_path)),
                    (mode != "redirect").then(|| clone_vsock.clone()),
                    "{case}: the override names the clone's runtime directory"
                );
                let expected = match (mode, layout) {
                    ("drives", _) => {
                        let drives = drive_overrides.expect("the drives are overridden");
                        assert_eq!(
                            drives[0].path_on_host,
                            clone_disk.join("disks/rootfs.raw").display().to_string(),
                            "{case}"
                        );
                        assert_eq!(overrides, LoadOverrides::Everything, "{case}");
                        assert!(pairs.is_empty(), "{case}: {pairs:?}");
                        continue;
                    }
                    ("override", _) => vec![(source_disk.clone(), clone_disk.clone())],
                    ("redirect", "before") => vec![
                        (source_disk.clone(), clone_runtime.clone()),
                        (source_disk.join("disks"), clone_disk.join("disks")),
                    ],
                    _ => vec![
                        (source_disk.clone(), clone_disk.clone()),
                        (
                            recorded.parent().unwrap().to_path_buf(),
                            clone_runtime.clone(),
                        ),
                    ],
                };
                assert_eq!(pairs, expected, "{case}");
                // The view over vm-disks keeps the clone's disk directory visible; its
                // runtime directory is outside the view.
                let view = clone_mount_view(
                    &paths::vm_disks_dir(),
                    pairs,
                    &clone_disk,
                    &clone_runtime,
                    &[],
                )
                .unwrap();
                assert_eq!(
                    view.pairs,
                    [expected, vec![own(clone_disk.as_path())]].concat(),
                    "{case}"
                );
            }
        }
    }

    /// Only directories named by a source id, inside this host's vm-disks, holding the disk
    /// under `disks/`, are source directories.
    #[test]
    fn recorded_source_dirs_are_named_by_a_source_id_inside_vm_disks() {
        let vm_disks = paths::vm_disks_dir();
        let (a, b) = ("vm-aaa", "vm-bbb");
        let paths = [
            vm_disks.join("3c").join(a).join("disks/rootfs.raw"),
            vm_disks.join(a).join("disks/data.raw"),
            vm_disks.join("vm-zzz").join("disks/rootfs.raw"),
            vm_disks.join(b).join("vsock.sock"),
            PathBuf::from("/elsewhere/vm-disks")
                .join(b)
                .join("disks/rootfs.raw"),
        ];
        assert_eq!(
            recorded_source_dirs(paths.iter().map(PathBuf::as_path), &[a, b]),
            [vm_disks.join("3c").join(a), vm_disks.join(a)]
        );
    }

    #[test]
    fn test_vmstate_rootfs_coverage() {
        // A snapshot whose rootfs lives under vm-aaa111, plus a read-only external --disk
        // that points at ANOTHER vm's rootfs.raw (vm-ext999) — the latter must NOT cause a
        // false "covered" nor (in the assert) a false abort.
        let vmstate = b"\x00pre\x00/data/vm-disks/vm-aaa111/disks/rootfs.raw\x00\
                        /data/vm-disks/vm-ext999/disks/rootfs.raw\x00tail"
            .as_slice();

        // The baseline bind-mount covers vm-aaa111 -> covered.
        assert!(vmstate_rootfs_covered(
            vmstate,
            &[PathBuf::from("/data/vm-disks/vm-aaa111")]
        ));
        // Same id, DIFFERENT data_dir prefix -> NOT covered (a vm-id reconstruction would
        // have wrongly said covered). This is the #638 regression class.
        assert!(!vmstate_rootfs_covered(
            vmstate,
            &[PathBuf::from("/other/vm-disks/vm-aaa111")]
        ));
        // A baseline for a vm whose rootfs is NOT the one stored -> NOT covered.
        assert!(!vmstate_rootfs_covered(
            vmstate,
            &[PathBuf::from("/data/vm-disks/vm-zzz000")]
        ));

        // vmstate_contains_path: exact match required, empty/oversized are false.
        assert!(vmstate_contains_path(
            vmstate,
            Path::new("/data/vm-disks/vm-ext999/disks/rootfs.raw")
        ));
        assert!(!vmstate_contains_path(vmstate, Path::new("")));
        assert!(!vmstate_contains_path(
            b"x".as_slice(),
            Path::new("/long/path")
        ));
    }

    /// #608 guard for the CH restore path: a WRITABLE disk path outside the baseline
    /// bind-mount dirs must be flagged (CH opens it directly and would corrupt a sibling
    /// disk); a read-only external disk anywhere is fine.
    #[test]
    fn test_ch_config_disk_coverage() {
        use serde_json::json;

        let cfg = json!({
            "disks": [
                { "path": "/data/vm-disks/vm-AAA/disks/rootfs.raw", "readonly": false },
                // a read-only external --disk pointing under ANOTHER vm -> must be ignored
                { "path": "/data/vm-disks/vm-ext999/disks/data.raw", "readonly": true },
            ]
        });

        // rootfs under the covered dir -> all writable disks covered.
        assert!(
            ch_config_uncovered_writable_disk(&cfg, &[PathBuf::from("/data/vm-disks/vm-AAA")])
                .is_none()
        );

        // Same id, DIFFERENT data_dir prefix -> the writable rootfs is uncovered (#638 class).
        assert_eq!(
            ch_config_uncovered_writable_disk(&cfg, &[PathBuf::from("/other/vm-disks/vm-AAA")]),
            Some("/data/vm-disks/vm-AAA/disks/rootfs.raw")
        );

        // A baseline for a sibling vm -> the writable rootfs is uncovered (the #608 corruption).
        assert_eq!(
            ch_config_uncovered_writable_disk(&cfg, &[PathBuf::from("/data/vm-disks/vm-BBB")]),
            Some("/data/vm-disks/vm-AAA/disks/rootfs.raw")
        );

        // A WRITABLE second disk outside the covered dirs is flagged.
        let cfg2 = json!({
            "disks": [
                { "path": "/data/vm-disks/vm-AAA/disks/rootfs.raw", "readonly": false },
                { "path": "/data/vm-disks/vm-CCC/disks/data.raw", "readonly": false },
            ]
        });
        assert_eq!(
            ch_config_uncovered_writable_disk(&cfg2, &[PathBuf::from("/data/vm-disks/vm-AAA")]),
            Some("/data/vm-disks/vm-CCC/disks/data.raw")
        );

        // No disks array -> nothing to open, nothing uncovered.
        assert!(ch_config_uncovered_writable_disk(&json!({}), &[PathBuf::from("/data")]).is_none());
    }

    #[test]
    fn test_ch_config_requires_exact_recorded_source_vsock_path() {
        use serde_json::json;

        let source = Path::new("/srv/source-vsock/vsock.sock");
        let matching = json!({
            "vsock": {
                "cid": 3,
                "socket": "/srv/source-vsock/vsock.sock"
            }
        });
        let linux = crate::state::Guest::Linux;
        assert_ch_config_vsock_source_matches(&matching, source, linux).unwrap();

        let stale = json!({
            "vsock": {
                "cid": 3,
                "socket": "/runtime/default/vsock.sock"
            }
        });
        let error = assert_ch_config_vsock_source_matches(&stale, source, linux).unwrap_err();
        assert!(error.to_string().contains("does not match recorded source"));
        assert!(error.to_string().contains("/runtime/default/vsock.sock"));
        assert!(error.to_string().contains("/srv/source-vsock/vsock.sock"));

        for invalid in [json!({}), json!({ "vsock": null }), json!({ "vsock": {} })] {
            let error = assert_ch_config_vsock_source_matches(&invalid, source, linux).unwrap_err();
            assert!(error.to_string().contains("has no vsock.socket"));
        }
    }

    /// A raw guest's snapshot (no fc-agent) has no vsock device: its config restores with
    /// none, and one that names a vsock socket is refused.
    #[test]
    fn a_raw_guest_restores_a_ch_config_without_a_vsock() {
        use serde_json::json;
        let source = Path::new("/srv/vm-raw/vsock.sock");
        let windows = crate::state::Guest::Windows;
        for none in [json!({}), json!({ "vsock": null })] {
            assert_ch_config_vsock_source_matches(&none, source, windows).unwrap();
        }
        let with_vsock = json!({ "vsock": { "cid": 3, "socket": "/srv/vm-raw/vsock.sock" } });
        let error = assert_ch_config_vsock_source_matches(&with_vsock, source, windows)
            .unwrap_err()
            .to_string();
        assert!(error.contains("raw VM has a vsock device"), "{error}");
    }
}

#[cfg(test)]
mod publish_log_tests {
    use super::{publish_log, save_vm_logs};
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn container_output_that_cannot_be_saved_is_an_error() {
        // The destination is a regular file, so nothing can be created under it.
        let dir = tempfile::tempdir().unwrap();
        let not_a_dir = dir.path().join("tmp");
        std::fs::write(&not_a_dir, "").unwrap();
        let data = dir.path().join("vm");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("firecracker.log"), "fc\n").unwrap();
        assert!(
            save_vm_logs(
                Some(&data.join("firecracker.log")),
                &data,
                "vm-x",
                &not_a_dir,
                true
            )
            .await
            .is_ok(),
            "a Firecracker log that cannot be copied is logged, not an error"
        );
        std::fs::write(
            data.join(crate::commands::podman::CONTAINER_LOG),
            "stdout: why\n",
        )
        .unwrap();
        let error = save_vm_logs(
            Some(&data.join("firecracker.log")),
            &data,
            "vm-x",
            &not_a_dir,
            true,
        )
        .await
        .expect_err("the container output is lost once the directory goes");
        assert!(
            format!("{error}").contains("fcvm-container-vm-x.log"),
            "{error}"
        );
    }

    /// Teardown keeps the end of a Firecracker log longer than FIRECRACKER_LOG_KEPT, from a
    /// whole line, and says how much it left out. It copied the whole file, so at Debug level
    /// every VM exit left gigabytes in /tmp (#969). The source is sparse, so it costs no disk.
    #[tokio::test]
    async fn teardown_keeps_the_end_of_a_long_firecracker_log() {
        use super::FIRECRACKER_LOG_KEPT;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("vm");
        std::fs::create_dir(&data).unwrap();
        let log = data.join("firecracker.log");
        let file = std::fs::File::create(&log).unwrap();
        file.set_len(3 * FIRECRACKER_LOG_KEPT).unwrap();
        drop(file);
        let mut tail = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        std::io::Write::write_all(&mut tail, b"\nthe line before the exit\n").unwrap();
        drop(tail);
        let len = std::fs::metadata(&log).unwrap().len();

        let out = dir.path().join("tmp");
        std::fs::create_dir(&out).unwrap();
        save_vm_logs(
            Some(&data.join("firecracker.log")),
            &data,
            "vm-x",
            &out,
            true,
        )
        .await
        .unwrap();
        let kept = std::fs::read(out.join("fcvm-firecracker-vm-x.log")).unwrap();
        assert!(
            kept.len() as u64 <= FIRECRACKER_LOG_KEPT + 100,
            "{} bytes kept of a {len}-byte log",
            kept.len()
        );
        let first = kept.split(|&b| b == b'\n').next().unwrap();
        assert_eq!(
            String::from_utf8_lossy(first),
            format!(
                "fcvm: the first {} of this log's {len} bytes were not kept",
                3 * FIRECRACKER_LOG_KEPT + 1
            )
        );
        assert!(kept.ends_with(b"\nthe line before the exit\n"));

        // A cut that falls on a line's start keeps that line.
        std::fs::write(&log, "older\nkept\n").unwrap();
        let dest = out.join("aligned.log");
        super::publish_log(&log, &dest, Some(5)).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "fcvm: the first 6 of this log's 11 bytes were not kept\nkept\n"
        );

        // A log under the bound is copied whole, with no note.
        std::fs::write(&log, "short\n").unwrap();
        save_vm_logs(
            Some(&data.join("firecracker.log")),
            &data,
            "vm-y",
            &out,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("fcvm-firecracker-vm-y.log")).unwrap(),
            "short\n"
        );
    }

    /// Teardown copies the VMM log from where the VMM was told to write it: below Debug the
    /// runtime directory, not the disk directory the container output is in. `cleanup_vm_inner`
    /// asks the VMM where that was before it removes anything.
    ///
    /// RED BEFORE THE FIX: the copy read `firecracker.log` from the disk directory only, so at
    /// the default level no Firecracker log reached /tmp.
    #[tokio::test]
    async fn teardown_copies_the_vmm_log_from_where_the_vmm_wrote_it() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let disk = dir.path().join("disk");
        let out = dir.path().join("tmp");
        for d in [&runtime, &disk, &out] {
            std::fs::create_dir(d).unwrap();
        }
        let log = runtime.join(crate::firecracker::FIRECRACKER_LOG);
        std::fs::write(&log, "boot\n").unwrap();
        save_vm_logs(Some(&log), &disk, "vm-r", &out, true)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(super::saved_log_path(&out, "firecracker", "vm-r")).unwrap(),
            "boot\n"
        );

        let source = include_str!("common.rs");
        let body = &source[source.find("async fn cleanup_vm_inner(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let asked = body
            .find("let vmm_log = vm_manager.vmm_log_path()")
            .expect("teardown does not ask the VMM where its log is");
        let copied = body
            .find("save_vm_logs(\n            vmm_log.as_deref(),")
            .expect("teardown does not copy the log from where the VMM wrote it");
        let removed = body.find("remove_vm_dirs(").unwrap();
        assert!(
            asked < copied && copied < removed,
            "{asked} {copied} {removed}"
        );
    }

    /// A clean teardown leaves no Firecracker log in /tmp unless the caller asked for it. Every
    /// exit copied one, and a start-rate host built up 150,196 files (1.3 GB) in one flat
    /// directory, 56 thousand an hour.
    #[tokio::test]
    async fn teardown_copies_no_firecracker_log_unless_asked() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("vm");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("firecracker.log"), "boot\n").unwrap();
        let out = dir.path().join("tmp");
        std::fs::create_dir(&out).unwrap();

        save_vm_logs(
            Some(&data.join("firecracker.log")),
            &data,
            "vm-n",
            &out,
            false,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
        save_vm_logs(
            Some(&data.join("firecracker.log")),
            &data,
            "vm-n",
            &out,
            true,
        )
        .await
        .unwrap();
        assert!(out.join("fcvm-firecracker-vm-n.log").exists());
    }

    #[tokio::test]
    async fn a_symlink_at_the_destination_is_replaced_not_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("container.log");
        std::fs::write(&src, "the log\n").unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "precious\n").unwrap();
        let dest = dir.path().join("fcvm-container-vm.log");
        std::os::unix::fs::symlink(&victim, &dest).unwrap();
        publish_log(&src, &dest, None).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "precious\n",
            "the symlink's target was written through"
        );
        let meta = std::fs::symlink_metadata(&dest).unwrap();
        assert!(
            meta.file_type().is_file(),
            "the destination is a regular file now"
        );
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "the log\n");
    }
}
