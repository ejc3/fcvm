use anyhow::{anyhow, bail, Context, Result};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::utils::{spawn_streaming, strip_firecracker_prefix};

/// Seconds a guest's memory stays out of automatic NUMA balancing after Firecracker creates
/// or restores it (`--numa-balancing-after-secs`, ejc3/firecracker).
///
/// A balancing scan unmaps guest memory from stage 2 and the guest faults it back in, and a
/// UFFD clone's freshly copied pages are hinted and migrated. On a two-node c8g.metal-48xl,
/// with balancing on, a UFFD clone took 6,906 hinting faults and 3,317 migrations to start at
/// C=128 to 1000 clones, and 7.5 host CPU-s; out of balancing, 32, 15 and 2.6 CPU-s.
/// A guest that lives on gains from balancing: a 32-vCPU 200 GiB guest running a memory
/// bandwidth loop for 10 min reached 700 GB/s once balancing had placed its memory, against a
/// steady 434 GB/s without it, and 1000 idle clones cost 20% less CPU with it. So the
/// exclusion covers a clone's start (a C=128 ramp to 1000 clones takes 20 to 35 s) and ends.
///
/// Firecracker binds anonymous guest memory and a private mapping of a snapshot's memory
/// file. It leaves guest memory that maps a memfd as it is, which is what a clone of a
/// `--uffd-mode minor` serve has: a shmem mapping keeps its policy in the file, where every
/// clone of the serve reads it, so one clone's window would begin and end every clone's.
/// Such a clone has no window and needs none, because the kernel does not scan a shmem
/// mapping whose file has no policy (`vma_policy_mof`).
pub const NUMA_BALANCING_AFTER_SECS: u64 = 60;

use super::FirecrackerClient;

/// Socket/device wait timeout (total wait time = RETRY_COUNT * RETRY_DELAY)
const SOCKET_WAIT_RETRY_COUNT: u32 = 500;
const SOCKET_WAIT_RETRY_DELAY: Duration = Duration::from_millis(10);
/// Total budget for the API socket to accept connections (matches the old
/// 500 × 10ms retry ladder).
const SOCKET_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Number of recent Firecracker stderr lines kept for error reporting.
const STDERR_TAIL_LINES: usize = 10;
/// Upper bound on waiting for the stderr reader to reach EOF after Firecracker
/// exits, so the failure error can include what it actually printed. The wait
/// ends on EOF (normally microseconds — the exit closed the write end); this
/// only bounds the pathological case of an inherited, still-open pipe.
const STDERR_EOF_TIMEOUT: Duration = Duration::from_secs(2);

/// Environment variable that names the level Firecracker logs at into the per-VM
/// `firecracker.log`.
const FIRECRACKER_LOG_LEVEL_ENV: &str = "FCVM_FIRECRACKER_LOG_LEVEL";
/// The levels Firecracker's `--level` lists as its possible values.
const FIRECRACKER_LOG_LEVELS: [&str; 4] = ["Error", "Warning", "Info", "Debug"];
/// The level used when the environment names none.
const DEFAULT_FIRECRACKER_LOG_LEVEL: &str = "Info";

/// The `--level` Firecracker is started with: `Info` unless `requested` names another level.
///
/// At `Debug` Firecracker's vsock muxer writes one line per packet, so a guest whose volumes
/// are FUSE over vsock fills the per-VM `firecracker.log`. A 128 GiB guest wrote 5.10 GiB in
/// its first 65 minutes and 9.99 GiB by minute 84, onto the filesystem its snapshot was about
/// to need, and teardown copies the file to `/tmp`. `Info` keeps Firecracker's API requests,
/// warnings and errors.
fn firecracker_log_level(requested: Option<&str>) -> Result<&'static str> {
    let Some(requested) = requested.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(DEFAULT_FIRECRACKER_LOG_LEVEL);
    };
    FIRECRACKER_LOG_LEVELS
        .iter()
        .copied()
        .find(|level| level.eq_ignore_ascii_case(requested))
        .ok_or_else(|| {
            anyhow!(
                "{FIRECRACKER_LOG_LEVEL_ENV}={requested:?} is not a Firecracker log level; use one of {}",
                FIRECRACKER_LOG_LEVELS.join(", ")
            )
        })
}

/// The name of a VM's VMM log, in whichever of its directories [`firecracker_log`] puts it.
pub const FIRECRACKER_LOG: &str = "firecracker.log";

/// The most of a Firecracker log fcvm keeps in a VM's runtime directory: 1 MiB. The runtime
/// directory is tmpfs, so the log costs memory, and a host running thousands of VMs holds
/// thousands of logs. At Info a whole log is far below it (the largest of 382 kept on one test
/// host was 129 KiB); the follower drops the oldest part of a longer one
/// ([`FirecrackerLogCap`]).
pub const FIRECRACKER_LOG_RUNTIME_CAP: u64 = 1 << 20;

/// Where a Firecracker VMM writes its log (`--log-path`), and the most of it fcvm keeps there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirecrackerLog {
    pub path: PathBuf,
    /// None: the whole log is kept.
    pub cap: Option<u64>,
}

/// Where the Firecracker VMM of the VM with these directories writes its log, at the level
/// `FCVM_FIRECRACKER_LOG_LEVEL` names.
///
/// Below Debug the log goes to the runtime directory (tmpfs), held to
/// [`FIRECRACKER_LOG_RUNTIME_CAP`]. On the store, every VM start created and wrote the log on
/// btrfs, where the create joined the running transaction and waited for the commit a clone's
/// subvolume snapshot starts. At Debug the log stays on the store and is kept whole: Firecracker
/// writes one line per vsock packet there, gigabytes an hour, which tmpfs cannot hold.
pub fn firecracker_log(vm_runtime_dir: &Path, vm_disk_dir: &Path) -> Result<FirecrackerLog> {
    let level = firecracker_log_level(std::env::var(FIRECRACKER_LOG_LEVEL_ENV).ok().as_deref())?;
    Ok(firecracker_log_at(level, vm_runtime_dir, vm_disk_dir))
}

fn firecracker_log_at(level: &str, vm_runtime_dir: &Path, vm_disk_dir: &Path) -> FirecrackerLog {
    if level == "Debug" {
        FirecrackerLog {
            path: vm_disk_dir.join(FIRECRACKER_LOG),
            cap: None,
        }
    } else {
        FirecrackerLog {
            path: vm_runtime_dir.join(FIRECRACKER_LOG),
            cap: Some(FIRECRACKER_LOG_RUNTIME_CAP),
        }
    }
}

/// How long the threads of a confined VMM have to install their seccomp filters after
/// Firecracker reports the VM built ([`VmManager::verify_confined`]). Measured: the check
/// waited 0 to 6 ms over the 180 confined starts of each architecture's gate run
/// (`waited_ms` on the line the check logs). The deadline is also how long the guest of an
/// unfiltered VMM can run on a cold boot before the VMM is killed.
const SECCOMP_VERIFY_DEADLINE: std::time::Duration = if cfg!(test) {
    // The tests check a stand-in that never installs one.
    std::time::Duration::from_millis(300)
} else {
    std::time::Duration::from_secs(5)
};

/// Fails when `FCVM_FIRECRACKER_LOG_LEVEL` names no Firecracker log level. `main` calls this
/// before a command prepares anything, and [`VmManager::start`] checks again for callers of the
/// library.
pub fn check_log_level_env() -> Result<()> {
    firecracker_log_level(std::env::var(FIRECRACKER_LOG_LEVEL_ENV).ok().as_deref()).map(|_| ())
}

/// Connection probe boundary for the API-socket readiness state machine.
///
/// Production uses Tokio's Unix stream. Tests provide exact NotFound,
/// ConnectionRefused, and ready sequences so every check-to-park interleave is
/// exercised without scheduler timing or a retry loop.
trait ApiSocketProbe {
    async fn connect(&mut self, socket_path: &Path) -> std::io::Result<()>;
}

struct TokioApiSocketProbe;

impl ApiSocketProbe for TokioApiSocketProbe {
    async fn connect(&mut self, socket_path: &Path) -> std::io::Result<()> {
        let stream = tokio::net::UnixStream::connect(socket_path).await?;
        drop(stream);
        Ok(())
    }
}

/// Firecracker's own ERROR lines repeated in fcvm's log per VMM process; later ones are only counted.
const REPEATED_FIRECRACKER_ERRORS: usize = 20;
/// How often [`FirecrackerLogFollower`] reads what Firecracker appended to its log.
const FIRECRACKER_LOG_POLL: Duration = Duration::from_secs(1);
/// The most [`FirecrackerLogErrors::read_new`] reads in one call.
const FIRECRACKER_LOG_READ_MAX: u64 = 16 << 20;
/// The longest unterminated line [`FirecrackerLogErrors`] keeps waiting for its newline.
const FIRECRACKER_LOG_LINE_MAX: usize = 64 << 10;

/// Whether `line` is one Firecracker wrote at level ERROR. With `--show-level --show-log-origin`
/// a line is `<time> [<instance>:<thread>:<LEVEL>:<file>:<line>] <message>`.
fn is_firecracker_error_line(line: &str) -> bool {
    line.split_once(" [")
        .and_then(|(_, rest)| rest.split_once(']'))
        .is_some_and(|(origin, _)| origin.split(':').nth(2) == Some("ERROR"))
}

/// Picks Firecracker's ERROR lines out of what it appends to its own log (`--log-path`).
///
/// Firecracker reports a failure it answers the guest for, such as a block write the host
/// refused, only in that file, which fcvm otherwise reads only at teardown. A guest whose disk
/// write failed with ENOSPC on the host remounted its filesystem read-only, and the one record
/// of why was `Failed to execute Out virtio block request ... No space left on device` there.
#[derive(Debug, Default)]
struct FirecrackerLogErrors {
    /// Bytes of the file already read.
    offset: u64,
    /// The end of the last read, after its last newline.
    partial: Vec<u8>,
    /// ERROR lines returned so far.
    repeated: usize,
    /// ERROR lines found after [`REPEATED_FIRECRACKER_ERRORS`] were returned.
    counted: u64,
    /// Bytes the last [`Self::read_new`] read.
    last_read: u64,
}

impl FirecrackerLogErrors {
    /// Reads what was appended since the last call and adds the ERROR lines to repeat to
    /// `lines`. A line is added once it is complete, and only the first
    /// [`REPEATED_FIRECRACKER_ERRORS`] are; later ones are counted in `counted`. A file shorter
    /// than what was read is read again from its start. A read that fails part way still adds
    /// the lines it read before the failure.
    fn read_new<F: std::io::Read + std::io::Seek>(
        &mut self,
        file: &mut F,
        lines: &mut Vec<String>,
    ) -> std::io::Result<()> {
        use std::io::{Read, SeekFrom};
        let len = file.seek(SeekFrom::End(0))?;
        if len < self.offset {
            self.offset = 0;
            self.partial.clear();
        }
        file.seek(SeekFrom::Start(self.offset))?;
        // On a failure, read_to_end keeps in `partial` what it read before it.
        let held = self.partial.len();
        let read = file
            .take(FIRECRACKER_LOG_READ_MAX)
            .read_to_end(&mut self.partial);
        self.last_read = (self.partial.len() - held) as u64;
        self.offset += self.last_read;
        let mut start = 0;
        while let Some(end) = self.partial[start..].iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&self.partial[start..start + end]);
            start += end + 1;
            if !is_firecracker_error_line(&line) {
                continue;
            }
            if self.repeated < REPEATED_FIRECRACKER_ERRORS {
                self.repeated += 1;
                lines.push(line.into_owned());
            } else {
                self.counted += 1;
            }
        }
        self.partial.drain(..start);
        if self.partial.len() > FIRECRACKER_LOG_LINE_MAX {
            self.partial.clear();
        }
        read.map(|_| ())
    }

    /// [`Self::read_new`] until the end of the file, in reads of at most
    /// [`FIRECRACKER_LOG_READ_MAX`], for the last read when the VMM has stopped. A failed read
    /// ends it, and the lines read before the failure stay in `lines`.
    fn read_rest<F: std::io::Read + std::io::Seek>(
        &mut self,
        file: &mut F,
        lines: &mut Vec<String>,
    ) -> std::io::Result<()> {
        loop {
            self.read_new(file, lines)?;
            if self.last_read < FIRECRACKER_LOG_READ_MAX {
                return Ok(());
            }
        }
    }
}

/// Empties the log `path` names before a launch. Firecracker opens `--log-path` without
/// truncating it and writes from its start, so a relaunch over the log an earlier process wrote
/// would leave that process's lines after its own, and the follower would repeat that
/// process's errors as the new one's. A missing log, or one that is not a regular file, is left
/// as it is. A log fcvm cannot open for writing fails the launch: Firecracker, run as the same
/// user, opens it for writing too.
fn clear_log_before_launch(path: &Path) -> Result<()> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("reading {} before launching Firecracker", path.display())
            })
        }
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.set_len(0))
        .with_context(|| format!("emptying {} before launching Firecracker", path.display()))
}

/// Opens the log `path` names for reading, or `None` while it does not exist. It is opened
/// non-blocking and its type is read from the open descriptor, so a FIFO with no writer cannot
/// block the caller (on the last poll, the thread stopping the VM), whatever replaced the file.
/// Anything but a regular file is an error of kind [`std::io::ErrorKind::InvalidInput`].
fn open_regular_file(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(Some(file))
}

/// The granule [`FirecrackerLogCap`] drops in: a page, so a dropped range frees whole pages.
const FIRECRACKER_LOG_DROP_GRANULE: u64 = 4096;

/// Holds the data in a Firecracker log to a cap by dropping its oldest part.
///
/// Firecracker opens its log for writing without `O_APPEND`, keeps the descriptor, and writes
/// at its own offset, so fcvm cannot truncate the file under it: the next write would land at
/// the old offset anyway. Instead the start of the file is punched out
/// (`FALLOC_FL_PUNCH_HOLE`), which frees its pages and keeps the length and Firecracker's
/// offset. The dropped part reads as zeros, and teardown's copy starts after it
/// ([`crate::commands::common::publish_log`]). The follower calls this every poll, so the data
/// held is at most the cap, rounded up to a page, plus what Firecracker writes in one poll
/// and what the follower has not read yet: nothing is dropped before it is read.
#[derive(Debug)]
struct FirecrackerLogCap {
    cap: u64,
    /// Bytes from the start of the file dropped so far: the end of the punched range.
    dropped: u64,
    writer: Option<std::fs::File>,
    /// Whether dropping failed, after which nothing more is dropped.
    failed: bool,
}

impl FirecrackerLogCap {
    fn new(cap: u64) -> Self {
        Self {
            cap,
            dropped: 0,
            writer: None,
            failed: false,
        }
    }

    /// Drops the start of the log at `path` past the last `cap` bytes, in whole pages, and
    /// never at or past `read`, the bytes of it the reader has consumed: a line is read before
    /// it can be dropped, however far a backlog runs ahead of one read. Returns the bytes
    /// this call dropped. A missing log drops nothing.
    fn enforce(&mut self, path: &Path, read: u64) -> std::io::Result<u64> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        if self.failed {
            return Ok(0);
        }
        if self.writer.is_none() {
            let file = match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                .open(path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
                Err(error) => {
                    self.failed = true;
                    return Err(error);
                }
            };
            if !file.metadata()?.is_file() {
                self.failed = true;
                return Ok(0);
            }
            self.writer = Some(file);
        }
        let writer = self.writer.as_ref().expect("opened above");
        let len = writer.metadata()?.len();
        let end = len.saturating_sub(self.cap).min(read) / FIRECRACKER_LOG_DROP_GRANULE
            * FIRECRACKER_LOG_DROP_GRANULE;
        if end <= self.dropped {
            return Ok(0);
        }
        // SAFETY: fallocate on a descriptor this struct owns, with no pointers.
        let punched = unsafe {
            libc::fallocate(
                writer.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                self.dropped as libc::off_t,
                (end - self.dropped) as libc::off_t,
            )
        };
        if punched != 0 {
            self.failed = true;
            return Err(std::io::Error::last_os_error());
        }
        let now = end - self.dropped;
        self.dropped = end;
        Ok(now)
    }
}

/// The messages for one read of Firecracker's log: each ERROR line it found, then, if the read
/// failed, that the log cannot be read.
fn read_messages(lines: Vec<String>, read: std::io::Result<()>) -> Vec<String> {
    let mut messages: Vec<String> = lines
        .into_iter()
        .map(|line| format!("Firecracker logged an error: {line}"))
        .collect();
    if let Err(error) = read {
        messages.push(format!(
            "cannot read Firecracker's log ({error}), so its errors are no longer repeated here"
        ));
    }
    messages
}

/// Repeats Firecracker's ERROR lines in fcvm's log while the VMM runs, under fcvm's own target,
/// so they survive a filter on fcvm's targets (`RUST_LOG=fcvm=info`).
struct FirecrackerLogFollower {
    path: PathBuf,
    vm_id: String,
    file: Option<std::fs::File>,
    errors: FirecrackerLogErrors,
    /// Whether a read failed or the log is not a regular file, after which nothing more is read.
    failed: bool,
    /// Whether an open that may succeed later (any refusal but "not a regular file") was
    /// reported. The follower keeps trying it and reports it once.
    open_refusal_reported: bool,
    /// Whether the last poll ran. A read the follower's task queued before it was stopped can
    /// run after it, when the log may already hold the next process's lines.
    stopped: bool,
    /// The cap the log is held to, when it has one ([`FirecrackerLog::cap`]).
    cap: Option<FirecrackerLogCap>,
}

impl FirecrackerLogFollower {
    fn new(path: PathBuf, vm_id: String, cap: Option<u64>) -> Self {
        Self {
            path,
            vm_id,
            file: None,
            errors: FirecrackerLogErrors::default(),
            failed: false,
            open_refusal_reported: false,
            stopped: false,
            cap: cap.map(FirecrackerLogCap::new),
        }
    }

    /// Holds the log to its cap, dropping only what was read. Says so the first time
    /// anything is dropped, and if dropping fails.
    fn hold_to_cap(&mut self, messages: &mut Vec<String>) {
        let Some(cap) = self.cap.as_mut() else {
            return;
        };
        let before = cap.dropped;
        match cap.enforce(&self.path, self.errors.offset) {
            Ok(0) => {}
            Ok(_) => {
                if before == 0 {
                    messages.push(format!(
                        "Firecracker's log passed the {} KiB fcvm keeps of it in the VM's runtime \
                         directory, so its oldest lines are dropped from here on \
                         (FCVM_FIRECRACKER_LOG_LEVEL=Debug keeps the whole log on the store)",
                        cap.cap >> 10
                    ));
                }
            }
            Err(error) => messages.push(format!(
                "cannot drop the oldest part of Firecracker's log ({error}), so it is no longer \
                 held to {} KiB",
                cap.cap >> 10
            )),
        }
    }

    /// Reads what Firecracker appended and logs its ERROR lines; with `last`, to the end of the
    /// file, and then how many were only counted since the last report. A failed read stops the
    /// reading, not that report. After the last poll it reads nothing. Returns the messages it
    /// logged.
    fn poll(&mut self, last: bool) -> Vec<String> {
        let mut messages = Vec::new();
        if self.stopped {
            return messages;
        }
        self.stopped = last;
        if !self.failed && self.file.is_none() {
            match open_regular_file(&self.path) {
                Ok(file) => self.file = file,
                Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                    self.failed = true;
                    messages.extend(read_messages(Vec::new(), Err(error)));
                }
                Err(error) => {
                    if !self.open_refusal_reported {
                        self.open_refusal_reported = true;
                        messages.push(format!(
                            "cannot open Firecracker's log ({error}); fcvm keeps trying"
                        ));
                    }
                }
            }
            if last && !self.failed && self.file.is_none() && !self.open_refusal_reported {
                messages.push(
                    "Firecracker's log was never created, so none of its errors were repeated here"
                        .to_string(),
                );
            }
        }
        // Read first, then drop: the drop stops at what was read (`FirecrackerLogCap::enforce`),
        // so reading first lets this poll's drop take what it just read.
        if let (false, Some(file)) = (self.failed, self.file.as_mut()) {
            let mut lines = Vec::new();
            let read = if last {
                self.errors.read_rest(file, &mut lines)
            } else {
                self.errors.read_new(file, &mut lines)
            };
            self.failed = read.is_err();
            messages.extend(read_messages(lines, read));
        }
        self.hold_to_cap(&mut messages);
        if let Some(cap) = self.cap.as_ref().filter(|cap| last && cap.dropped > 0) {
            messages.push(format!(
                "dropped the oldest {} bytes of Firecracker's log to hold it to {} KiB",
                cap.dropped,
                cap.cap >> 10
            ));
        }
        if last && self.errors.counted > 0 {
            messages.push(format!(
                "Firecracker logged {} more errors than are repeated here; they are in its log until a relaunch empties it",
                self.errors.counted
            ));
        }
        for message in &messages {
            warn!(vm_id = %self.vm_id, log = %self.path.display(), "{message}");
        }
        messages
    }
}

/// Manages a Firecracker VM process
///
/// IMPORTANT: PID Tracking Architecture
/// -------------------------------------
/// fcvm tracks its OWN process ID (via std::process::id()), not the Firecracker child process ID.
///
/// When `fcvm podman run` or `fcvm snapshot run` is executed, the fcvm process itself
/// stays running to manage the VM lifecycle. The PID stored in VmState is the fcvm
/// process PID, which allows:
/// - External tools to send signals to the correct process
/// - Health monitors to verify the manager process is still running
/// - Tests to track spawned fcvm processes without parsing stdout
///
/// The Firecracker process is a child of fcvm and is managed via the Child handle
/// stored in self.process. When fcvm exits (via signal or normally), it ensures
/// the Firecracker child process is also terminated.
pub struct VmManager {
    vm_id: String,
    vm_name: Option<String>,
    socket_path: PathBuf,
    log_path: Option<PathBuf>,
    /// The cap the follower holds the log to ([`FirecrackerLog::cap`]).
    log_cap: Option<u64>,
    /// What `FCVM_FIRECRACKER_LOG_LEVEL` held when this manager was made, checked in `start`.
    firecracker_log_level: Option<String>,
    namespace_id: Option<String>,
    holder_pid: Option<u32>, // namespace holder PID for rootless mode (use nsenter to run FC)
    user_namespace_path: Option<PathBuf>, // User namespace path for rootless clones (enter via setns in pre_exec)
    net_namespace_path: Option<PathBuf>, // Net namespace path for rootless clones (enter via setns in pre_exec)
    mount_redirects: Option<crate::utils::MountRedirects>, // mount namespace for a restored clone
    keep_fds: Vec<std::os::fd::RawFd>,   // descriptors left open across the VMM's exec
    decision: crate::confine::Decision,  // confined or not, from confine::resolve
    tap_owner: Option<String>,           // confined: the TAP its pre_exec makes the VMM's own
    process: Option<Child>,
    pidfd: crate::utils::ChildPidfdSlot,
    stderr_tail: Arc<Mutex<VecDeque<String>>>, // last few Firecracker stderr lines, for launch failure errors
    // Reader task for the child's stderr pipe. Awaited (bounded) before rendering
    // `stderr_tail` on a launch failure, so the tail is complete rather than
    // whatever happened to have been logged by then.
    stderr_reader: Option<tokio::task::JoinHandle<()>>,
    /// Guest serial console lines observed on the Firecracker child's stdout
    /// since spawn. Watched by the restore path to detect a dead serial
    /// console (snapshot captured the UART mid-transmit).
    console_lines: Arc<std::sync::atomic::AtomicU64>,
    client: Option<FirecrackerClient>,
    /// The snapshot memory file the running VMM maps itself (a File-backed restore), marked
    /// in use (`uffd::release`) so that a memory server starting for another snapshot leaves
    /// its page cache alone. It belongs to the VMM process, not to fcvm: it is dropped when
    /// that process exits or is reaped, and when [`Self::start`] launches another one.
    memory_in_use: Option<std::fs::File>,
    /// The read-ahead of the memory file this VMM maps (`firecracker::file_warmup`), ended with
    /// the mark by [`Self::release_memory`].
    memory_read_ahead: Option<crate::firecracker::file_warmup::Reader>,
    /// The recorder of what the VM uses of its disks. A VMM that this manager starts again after
    /// a guest reboot waits for the pieces of the same tables, so it lives as long as this.
    disk_reads: Option<crate::storage::disk_reads::DiskReads>,
    /// Repeats the running VMM's ERROR lines from its log ([`FirecrackerLogFollower`]); stopped
    /// with the process, after one last read.
    log_follower: Option<(
        Arc<Mutex<FirecrackerLogFollower>>,
        tokio::task::JoinHandle<()>,
    )>,
}

impl VmManager {
    /// `decision` comes from the caller's [`crate::confine::resolve`]; every launch of this
    /// manager, a guest-reboot relaunch included, spawns the VMM under it.
    pub fn new(
        vm_id: String,
        socket_path: PathBuf,
        log_path: Option<PathBuf>,
        decision: crate::confine::Decision,
    ) -> Self {
        Self {
            vm_id,
            vm_name: None,
            socket_path,
            log_path,
            log_cap: None,
            firecracker_log_level: std::env::var(FIRECRACKER_LOG_LEVEL_ENV).ok(),
            namespace_id: None,
            holder_pid: None,
            user_namespace_path: None,
            net_namespace_path: None,
            mount_redirects: None,
            keep_fds: Vec::new(),
            decision,
            tap_owner: None,
            process: None,
            pidfd: crate::utils::ChildPidfdSlot::default(),
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            stderr_reader: None,
            console_lines: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            client: None,
            memory_in_use: None,
            memory_read_ahead: None,
            disk_reads: None,
            log_follower: None,
        }
    }

    /// [`Self::new`] with the VMM's log where [`firecracker_log`] put it, held to its cap.
    pub fn with_log(
        vm_id: String,
        socket_path: PathBuf,
        log: FirecrackerLog,
        decision: crate::confine::Decision,
    ) -> Self {
        let mut vm = Self::new(vm_id, socket_path, Some(log.path), decision);
        vm.log_cap = log.cap;
        vm
    }

    /// The file Firecracker writes its log to (`--log-path`), if it has one.
    pub fn log_path(&self) -> Option<&Path> {
        self.log_path.as_deref()
    }

    /// Mark the snapshot memory file this VMM maps in use for as long as this VMM process
    /// runs (`uffd::release`).
    ///
    /// A File-backed restore maps `memory.bin` in the VMM and starts no memory server, so
    /// nothing else holds the mark a release pass looks for. The mark is a shared `flock` on
    /// a descriptor this manager owns; it ends when the process exits, is killed and reaped,
    /// or is replaced by [`Self::start`], so neither a relaunch after a guest reboot nor a
    /// cold boot after a rejected load keeps it, or keeps the file open.
    pub async fn mark_memory_in_use(&mut self, memory_path: &Path) -> Result<()> {
        anyhow::ensure!(
            self.process.is_some(),
            "no VMM process to mark {} in use for",
            memory_path.display()
        );
        let file = std::fs::File::open(memory_path)
            .with_context(|| format!("opening {} to mark it in use", memory_path.display()))?;
        crate::uffd::mark_in_use(&file)
            .await
            .with_context(|| format!("marking {} in use", memory_path.display()))?;
        self.memory_in_use = Some(file);
        Ok(())
    }

    /// Read the memory file this VMM maps into the page cache, once per memory file across
    /// restores (`firecracker::file_warmup`), holding the read-ahead lock in `lock_dir` for as long
    /// as this VMM process runs. Ends with the process, as the in-use mark does, so a cold
    /// boot after a rejected load does not keep reading the deleted file.
    pub fn read_memory_ahead(&mut self, memory_path: &Path, lock_dir: &Path) {
        self.memory_read_ahead = crate::firecracker::file_warmup::start(memory_path, lock_dir);
    }

    /// Record what the VM uses of its disks for as long as this manager lives.
    pub fn record_disk_reads(&mut self, reads: crate::storage::disk_reads::DiskReads) {
        self.disk_reads = Some(reads);
    }

    /// End the in-use mark and the read-ahead of the memory file: the VMM process that maps
    /// it exited, was reaped, or is being replaced.
    fn release_memory(&mut self) {
        self.memory_in_use = None;
        self.memory_read_ahead = None;
    }

    /// Counter of guest serial console lines seen since the Firecracker child
    /// spawned (see [`crate::hypervisor::Hypervisor::console_line_counter`]).
    pub fn console_line_counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        Arc::clone(&self.console_lines)
    }

    /// Set the VM name for logging purposes
    pub fn set_vm_name(&mut self, vm_name: String) {
        self.vm_name = Some(vm_name);
    }

    /// Set the network namespace for this VM
    ///
    /// When set, Firecracker will be launched inside the specified network namespace
    /// using setns() before exec. This isolates the VM's network stack.
    pub fn set_namespace(&mut self, namespace_id: String) {
        self.namespace_id = Some(namespace_id);
    }

    /// Set namespace holder PID for rootless networking
    ///
    /// When set, Firecracker will be launched inside an existing user+net namespace
    /// via nsenter. The holder process (`fcvm __netns-agent`)
    /// keeps the namespace alive while Firecracker runs.
    ///
    /// UID/GID mappings are written externally by `setup_namespace_mappings()`, which
    /// maps the current user (UID 1000) to UID 0 inside the namespace. Combined with
    /// `--preserve-credentials` when using nsenter, no chmod is needed on sockets or
    /// files - the user has access both inside and outside.
    pub fn set_holder_pid(&mut self, pid: u32) {
        self.holder_pid = Some(pid);
    }

    /// Descriptors the VMM keeps open across its exec
    /// ([`crate::utils::NamespaceParams::keep_fds`]).
    pub fn set_keep_fds(&mut self, fds: Vec<std::os::fd::RawFd>) {
        self.keep_fds = fds;
    }

    /// The unpooled TAP a confined VMM's pre_exec makes its own
    /// ([`crate::utils::NamespaceParams::tap_owner`]). Kept across relaunches.
    pub fn set_tap_owner(&mut self, tap: Option<String>) {
        self.tap_owner = tap;
    }

    /// Set user namespace path for rootless clones
    ///
    /// When set along with mount_redirects, pre_exec will enter this user namespace
    /// first (via setns) before doing mount operations. This gives CAP_SYS_ADMIN
    /// inside the user namespace, allowing unshare(CLONE_NEWNS) to succeed.
    ///
    /// Use this instead of set_holder_pid when mount namespace isolation is needed,
    /// since nsenter wrapper runs AFTER pre_exec.
    pub fn set_user_namespace_path(&mut self, path: PathBuf) {
        self.user_namespace_path = Some(path);
    }

    /// Set network namespace path for rootless clones
    ///
    /// When set, pre_exec will enter this network namespace (via setns) after
    /// completing mount operations. Use with set_user_namespace_path for
    /// rootless clones that need mount namespace isolation.
    pub fn set_net_namespace_path(&mut self, path: PathBuf) {
        self.net_namespace_path = Some(path);
    }

    /// Set mount redirects for mount namespace isolation
    ///
    /// When set, Firecracker will be launched in a new mount namespace with
    /// clone_dir bind-mounted over each baseline_dir. This allows multiple clones
    /// from the same snapshot to each have their own vsock socket and disk file bindings,
    /// even though vmstate.bin stores the baseline's paths.
    ///
    /// Each `(mountpoint, source)` pair bind-mounts `source` over `mountpoint`,
    /// in order (a later mountpoint may resolve inside an earlier pair's mount).
    /// Multiple pairs are needed because:
    /// - Vsock paths in vmstate.bin reference the original cache VM's directory
    /// - Disk paths in vmstate.bin reference the snapshotted VM's directory (after patch_drive)
    /// - A custom `--vsock-dir` retargets only the vsock directory, with the
    ///   clone's `disks/` bound back on top
    ///
    /// The bind mounts make Firecracker see the clone's (or the caller's vsock)
    /// directory contents when accessing any baseline path, so each clone binds
    /// its own socket files.
    pub fn set_mount_redirects(&mut self, redirects: crate::utils::MountRedirects) {
        self.mount_redirects = Some(redirects);
    }

    /// Start the Firecracker process
    ///
    /// `firecracker_args` provides extra CLI arguments (e.g., "--enable-nv2") passed
    /// explicitly from RuntimeConfig instead of reading the FCVM_FIRECRACKER_ARGS env var.
    pub async fn start(
        &mut self,
        firecracker_bin: &Path,
        config_override: Option<&Path>,
        firecracker_args: Option<&str>,
    ) -> Result<()> {
        // A confined VMM never launches with arguments that turn its seccomp off or replace
        // its filter, whatever the caller's resolve saw: checked on the arguments this
        // launch uses, before anything is cleared or removed.
        if self.decision.confinement().is_some() {
            let refused = firecracker_args
                .map(crate::confine::overriding_args)
                .unwrap_or_default();
            anyhow::ensure!(
                refused.is_empty(),
                "the VMM of {} is confined: {}",
                self.vm_id,
                refused.join("; ")
            );
        }
        // A confined VMM is handed the filter fcvm setup compiled for this binary, as bytes
        // read once and checked against the digest setup recorded, in a sealed memfd: also
        // before anything is cleared or removed. A confined decision that names no seccomp
        // mode has no filter to hand over and is refused.
        let filter_fd = match self.decision.confinement() {
            None => None,
            Some(confinement) => {
                let mode = confinement.seccomp.with_context(|| {
                    format!(
                        "the VMM of {} is confined, and its decision names no seccomp mode",
                        self.vm_id
                    )
                })?;
                // Two small files and the directories above them, read on the blocking pool.
                let binary = firecracker_bin.to_owned();
                let bytes = tokio::task::spawn_blocking(move || {
                    crate::confine::verified_filter_bytes(&binary, mode)
                })
                .await
                .context("the read of the confined seccomp filter did not finish")?
                .with_context(|| format!("the VMM of {} is confined", self.vm_id))?;
                Some(crate::confine::sealed_memfd(&bytes)?)
            }
        };
        // A relaunch is another VMM process, and it maps no snapshot the previous one did.
        self.release_memory();
        self.stop_log_follower();
        if let Some(log_path) = &self.log_path {
            clear_log_before_launch(log_path)?;
        }
        let log_level = firecracker_log_level(self.firecracker_log_level.as_deref())?;
        if let Some(ref name) = self.vm_name {
            info!(target: "vm", vm_name = %name, vm_id = %self.vm_id, "starting Firecracker process");
        } else {
            info!(target: "vm", vm_id = %self.vm_id, "starting Firecracker process");
        }

        // Remove existing socket (ignore errors if not exists - avoids TOCTOU race)
        let _ = std::fs::remove_file(&self.socket_path);

        // Build command based on mode:
        // 1. user_namespace_path set: direct Firecracker (namespaces entered via pre_exec setns)
        // 2. holder_pid set (no user_namespace_path): use nsenter to enter existing namespace (rootless baseline)
        // 3. neither: direct Firecracker (privileged/bridged mode)
        //
        // For rootless clones with mount_redirects, we MUST use pre_exec setns instead of nsenter,
        // because pre_exec runs BEFORE nsenter would enter the namespace, and we need CAP_SYS_ADMIN
        // from the user namespace to do mount operations.
        let mut cmd = if self.user_namespace_path.is_some() {
            // Use direct Firecracker - namespaces will be entered via setns in pre_exec.
            // Used for ALL rootless VMs (baselines + clones) because nsenter's internal
            // setns(CLONE_NEWUSER) clears PR_SET_PDEATHSIG, leaving Firecracker orphaned
            // if fcvm is SIGKILL'd. The pre_exec path sets pdeathsig AFTER setns.
            info!(target: "vm", vm_id = %self.vm_id, "using pre_exec setns for rootless VM");
            let mut c = Command::new(firecracker_bin);
            c.arg("--api-sock").arg(&self.socket_path);
            c
        } else if let Some(holder_pid) = self.holder_pid {
            // Fallback: nsenter to enter user+network namespace.
            // NOTE: This path is not normally reached — rootless VMs now use pre_exec
            // setns (above) which correctly preserves PR_SET_PDEATHSIG. nsenter's
            // internal setns(CLONE_NEWUSER) clears pdeathsig. Kept as safety net.
            info!(target: "vm", vm_id = %self.vm_id, holder_pid = holder_pid, "using nsenter for rootless networking");
            let mut c = Command::new("nsenter");
            c.args([
                "-t",
                &holder_pid.to_string(),
                "-U",
                "-n",
                "--preserve-credentials",
                "--",
            ]);
            c.arg(firecracker_bin)
                .arg("--api-sock")
                .arg(&self.socket_path);
            c
        } else {
            // Direct Firecracker invocation (privileged mode)
            let mut c = Command::new(firecracker_bin);
            c.arg("--api-sock").arg(&self.socket_path);
            c
        };

        if let Some(config) = config_override {
            cmd.arg("--config-file").arg(config);
        }

        // Setup logging
        if let Some(log_path) = &self.log_path {
            cmd.arg("--log-path").arg(log_path);
            cmd.arg("--level").arg(log_level);
            cmd.arg("--show-level");
            cmd.arg("--show-log-origin");
        }

        // Firecracker installs its default seccomp policy unless told otherwise. fcvm's
        // build is for the gnu target, whose default policy allows every syscall of the
        // native architecture (rootfs-config.toml, [firecracker]).
        // Set FCVM_NO_SECCOMP=1 to install none, for debugging.
        if self.decision.confinement().is_some()
            && (std::env::var_os("FCVM_NO_SECCOMP").is_some()
                || std::env::var_os("FCVM_STRACE_FC").is_some())
        {
            anyhow::bail!(
                "the VMM of {} is confined, and FCVM_NO_SECCOMP or FCVM_STRACE_FC would \
                 undo that; unset them",
                self.vm_id
            );
        }
        // A confined VMM gets fcvm's syscall allowlist for this build in place of the
        // default policy, which for a gnu build allows every syscall.
        let mut keep_fds = self.keep_fds.clone();
        if let Some(filter_fd) = &filter_fd {
            use std::os::fd::AsRawFd as _;
            // The VMM opens the memfd by the number it inherits; the launch's pre_exec
            // leaves that descriptor open across the exec (NamespaceParams::keep_fds).
            cmd.arg("--seccomp-filter")
                .arg(format!("/proc/self/fd/{}", filter_fd.as_raw_fd()));
            keep_fds.push(filter_fd.as_raw_fd());
            // One malloc arena and a zone that names no file, so glibc makes the calls the
            // musl build the policy is derived from makes (confine::CONFINED_VMM_ENV).
            cmd.envs(crate::confine::CONFINED_VMM_ENV.iter().copied());
        }
        if std::env::var("FCVM_NO_SECCOMP").is_ok() {
            warn!("Seccomp disabled via FCVM_NO_SECCOMP - reduced security");
            cmd.arg("--no-seccomp");
        }

        // The guest's memory stays out of NUMA balancing for its first minute.
        if crate::commands::common::firecracker_takes_numa_window(firecracker_bin) {
            cmd.arg("--numa-balancing-after-secs")
                .arg(NUMA_BALANCING_AFTER_SECS.to_string());
        }

        // Additional firecracker args from RuntimeConfig (passed explicitly by caller)
        if let Some(extra) = firecracker_args {
            for arg in extra.split_whitespace() {
                cmd.arg(arg);
            }
        }

        // FCVM_STRACE_FC: wrap Firecracker with strace for debugging.
        // Output goes to /tmp/fcvm-strace-fc-{vm_id}.log on the host.
        // Traces ioctl, mmap, and signal syscalls by default.
        // Set FCVM_STRACE_FC=all for full trace.
        if let Ok(trace_filter) = std::env::var("FCVM_STRACE_FC") {
            let strace_log = format!("/tmp/fcvm-strace-fc-{}.log", self.vm_id);
            let filter = if trace_filter == "all" {
                String::new()
            } else if trace_filter.contains('=') || trace_filter.contains(',') {
                // Custom filter like "ioctl,mmap" or "trace=ioctl"
                format!("-e {}", trace_filter)
            } else {
                "-e trace=ioctl,mmap,madvise,mprotect".to_string()
            };
            warn!(
                strace_log = %strace_log,
                filter = %filter,
                "FCVM_STRACE_FC: wrapping Firecracker with strace"
            );
            // Prepend strace to the command
            let program = cmd.as_std().get_program().to_owned();
            let args: Vec<_> = cmd.as_std().get_args().map(|a| a.to_owned()).collect();
            cmd = Command::new("strace");
            cmd.arg("-f").arg("-tt").arg("-o").arg(&strace_log);
            if !filter.is_empty() {
                for part in filter.split_whitespace() {
                    cmd.arg(part);
                }
            }
            cmd.arg(program);
            for arg in args {
                cmd.arg(arg);
            }
        }

        // Apply namespace/mount isolation + pdeathsig (shared with the Cloud Hypervisor
        // backend so both VMMs get identical isolation + parent-death behavior).
        crate::utils::install_namespace_pre_exec(
            &mut cmd,
            &crate::utils::NamespaceParams {
                vm_id: self.vm_id.clone(),
                namespace_id: self.namespace_id.clone(),
                user_namespace_path: self.user_namespace_path.clone(),
                net_namespace_path: self.net_namespace_path.clone(),
                mount_redirects: self.mount_redirects.clone(),
                keep_fds,
                decision: self.decision.clone(),
                tap_owner: self.tap_owner.clone(),
            },
        )?;

        // Spawn process with streaming output
        let stderr_tail = Arc::clone(&self.stderr_tail);
        let console_lines = Arc::clone(&self.console_lines);
        let spawned = spawn_streaming(cmd, move |line, is_stderr| {
            let clean = strip_firecracker_prefix(line);
            if !is_stderr {
                // Firecracker writes the guest serial console to its stdout
                // (its own logs go to --log-path), so every stdout line is
                // guest console output.
                console_lines.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if is_stderr {
                // Keep the last few stderr lines so launch failures can report
                // what Firecracker actually printed (its errors only appear at
                // DEBUG level in the normal log stream).
                if let Ok(mut tail) = stderr_tail.lock() {
                    if tail.len() >= STDERR_TAIL_LINES {
                        tail.pop_front();
                    }
                    tail.push_back(clean.to_string());
                }
            }
            log_firecracker_line(clean, is_stderr);
        })
        .context("spawning Firecracker process")?;

        let child = spawned.child;
        self.pidfd.clear();
        let _ = self.pidfd.get_or_open(&child);
        self.process = Some(child);
        self.stderr_reader = Some(spawned.stderr_reader);
        self.start_log_follower();

        // Wait for socket to be ready
        self.wait_for_socket().await?;

        // Create API client
        self.client = Some(FirecrackerClient::new(self.socket_path.clone())?);

        Ok(())
    }

    /// Wait for the Firecracker API server to accept connections
    ///
    /// The socket file becoming visible is not enough: there is a window between
    /// Firecracker's bind() (file exists) and listen() where connect() fails with
    /// ECONNREFUSED. Probe by actually connecting so the first real API request
    /// never races that window.
    ///
    /// Event-driven: an inotify watch on the socket's parent directory (registered
    /// BEFORE the first probe, so a file appearing mid-check always produces an
    /// event) wakes the probe the instant Firecracker binds — the old fixed 10ms
    /// poll cost most of that interval on every launch/clone. The bind→listen
    /// window has no filesystem event, so ECONNREFUSED retries at 1ms. A coarse
    /// safety tick re-checks even without events, and the deadline bounds all
    /// paths, so a lost event can only add latency, never hang.
    ///
    /// Also watches the Firecracker child process on every iteration (including
    /// the 1ms ECONNREFUSED path): if it exits before the API server accepts
    /// connections, fail with its exit status and recent stderr output instead
    /// of timing out with a generic socket error.
    async fn wait_for_socket(&mut self) -> Result<()> {
        let mut watch =
            self.socket_path
                .parent()
                .and_then(|dir| match crate::utils::DirWatch::new(dir) {
                    Ok(w) => Some(w),
                    Err(e) => {
                        warn!(
                            error = %e,
                            "inotify unavailable for API-socket wait; degrading to 10ms polling"
                        );
                        None
                    }
                });
        let mut probe = TokioApiSocketProbe;

        self.wait_for_socket_with(&mut probe, &mut watch).await
    }

    async fn wait_for_socket_with<P, E>(&mut self, probe: &mut P, watch: &mut E) -> Result<()>
    where
        P: ApiSocketProbe,
        E: crate::utils::DirEventSource,
    {
        use tokio::time::sleep;

        let deadline = tokio::time::Instant::now() + SOCKET_WAIT_TIMEOUT;
        loop {
            // ECONNREFUSED retries on a tight 1ms cadence (set below) instead of
            // waiting for a directory event — but still falls through to the
            // child-liveness check first: if Firecracker binds the socket and
            // then dies, the socket FILE persists and refuses connections
            // forever, and skipping try_wait would spin out the whole deadline
            // and report a generic timeout instead of the exit status + stderr.
            let mut refused = false;
            match probe.connect(&self.socket_path).await {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Socket file not created yet — wait for a directory event below.
                }
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    // bind() done, listen() imminent (sub-millisecond window
                    // with no fs event).
                    refused = true;
                }
                Err(e) => bail!(
                    "unexpected error connecting to Firecracker API socket {}: {}",
                    self.socket_path.display(),
                    e
                ),
            }

            if let Some(status) = self.try_wait()? {
                // Wait for the stderr reader to hit EOF so the error includes
                // everything Firecracker printed. The exit closed the write end,
                // so this returns as soon as the reader drains the pipe.
                crate::utils::wait_for_stderr_eof(&mut self.stderr_reader, STDERR_EOF_TIMEOUT)
                    .await;
                bail!(
                    "Firecracker exited with {} before its API socket became ready{}",
                    status,
                    self.stderr_tail_message()
                );
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }

            let pidfd = self
                .process
                .as_ref()
                .and_then(|child| self.pidfd.get_or_open(child));
            let wait_exit = async {
                match pidfd {
                    Some(p) => p.exited().await,
                    None => std::future::pending::<()>().await,
                }
            };

            if refused {
                // Liveness verified above; retry the connect at 1ms, waking early if the
                // child exits.
                tokio::select! {
                    _ = sleep(Duration::from_millis(1)) => {}
                    _ = wait_exit => {}
                }
                continue;
            }

            if watch.is_available() {
                tokio::select! {
                    event = watch.next_event() => {
                        // Directory activity — loop re-probes the socket.
                        // A (persistent) watch error degrades to the old
                        // fixed cadence via this sleep, bounded by deadline.
                        if event.is_err() {
                            sleep(SOCKET_WAIT_RETRY_DELAY).await;
                        }
                    }
                    _ = wait_exit => {
                        // Child exited; the next loop iteration re-probes once and then
                        // try_wait() reaps and reports the exit status + stderr.
                    }
                    _ = tokio::time::sleep_until(deadline) => {}
                    _ = sleep(Duration::from_millis(100)) => {
                        // Safety tick: re-check child liveness + socket
                        // even if no event arrives.
                    }
                }
            } else {
                tokio::select! {
                    _ = sleep(SOCKET_WAIT_RETRY_DELAY) => {}
                    _ = wait_exit => {}
                }
            }
        }

        bail!(
            "Firecracker socket not ready after {} seconds",
            SOCKET_WAIT_TIMEOUT.as_secs()
        )
    }

    /// Render the captured Firecracker stderr tail for error messages.
    fn stderr_tail_message(&self) -> String {
        let lines: Vec<String> = self
            .stderr_tail
            .lock()
            .map(|tail| tail.iter().cloned().collect())
            .unwrap_or_default();
        if lines.is_empty() {
            "; no stderr output captured (run with RUST_LOG=debug for full Firecracker output)"
                .to_string()
        } else {
            format!("; last stderr output:\n  {}", lines.join("\n  "))
        }
    }

    /// Get the API client
    pub fn client(&self) -> Result<&FirecrackerClient> {
        self.client.as_ref().context("VM not started")
    }

    /// Get the VM process PID
    pub fn pid(&self) -> Result<u32> {
        if let Some(process) = &self.process {
            let pid_opt = process.id();
            info!("Firecracker Child.id() returned: {:?}", pid_opt);
            pid_opt.ok_or_else(|| anyhow!("process ID not available from tokio::process::Child"))
        } else {
            bail!("VM process not running")
        }
    }

    /// After a confined VMM was reaped, however it ended (it exits on its own after its
    /// SIGSYS handler logs the syscall, or fcvm kills it when a restore it was serving
    /// fails): if its policy stopped it, say so at ERROR, naming the thread and the syscall
    /// from Firecracker's log, so a syscall the policy misses fails loudly and names itself.
    async fn report_confinement_stop(&self) {
        let Some(path) = self.confined_log() else {
            return;
        };
        // One bounded read of the log's end (confine::last_trapped_syscall), on the blocking
        // pool: the reap returns after it, so the report is never lost, and no runtime
        // worker waits on the file. A pool that is shutting down leaves the read here.
        let read = {
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || crate::confine::last_trapped_syscall(&path))
        };
        let trapped = match read.await {
            Ok(trapped) => trapped,
            Err(_) => crate::confine::last_trapped_syscall(path),
        };
        self.log_confinement_stop(trapped);
    }

    /// [`Self::report_confinement_stop`] for the reap that cannot wait
    /// ([`Self::try_wait`]): the same bounded read, made in place.
    fn report_confinement_stop_now(&self) {
        if let Some(path) = self.confined_log() {
            self.log_confinement_stop(crate::confine::last_trapped_syscall(path));
        }
    }

    /// The Firecracker log of a confined VMM.
    fn confined_log(&self) -> Option<&Path> {
        self.decision.confinement()?;
        self.log_path.as_deref()
    }

    fn log_confinement_stop(&self, trapped: Option<crate::confine::TrappedSyscall>) {
        if let Some(trapped) = trapped {
            error!(
                target: "vm",
                vm_id = %self.vm_id,
                thread = %trapped.thread,
                syscall = trapped.number,
                "{}",
                crate::confine::trapped_syscall_report(&trapped)
            );
        }
    }

    /// For a confined VMM, once Firecracker has built the VM (a boot or a snapshot load):
    /// every thread of the process runs under a seccomp filter of its own (more filters
    /// than fcvm's own threads have, which a child inherits), or an error names the threads
    /// that do not. Firecracker installs each thread's filter as the thread starts
    /// and reports nothing about it: an empty program in the filter file, a launch that
    /// passed no filter, or a thread that started before its class's filter would otherwise
    /// run unfiltered under a VM recorded as confined. The threads get
    /// [`SECCOMP_VERIFY_DEADLINE`] to install them, since the API call that builds the VM
    /// can return before a new thread has run its first instruction. The caller must not
    /// let the guest run on after an error: a boot, whose guest is already running, goes
    /// through [`Self::verify_confined`], which kills the VMM; a restore checks before it
    /// resumes the guest, and its failure path kills the VMM.
    pub async fn check_confined(&self) -> Result<()> {
        if self.decision.confinement().is_none() {
            return Ok(());
        }
        let pid = self.pid()?;
        // What fcvm itself runs under is inherited by the VMM and is no filter of its own.
        let inherited = tokio::task::spawn_blocking(crate::confine::own_seccomp_filters)
            .await
            .context("the read of fcvm's own seccomp filters did not finish")??;
        let started = std::time::Instant::now();
        loop {
            // /proc reads, on the blocking pool; made here if the pool is shutting down.
            let threads = tokio::task::spawn_blocking(move || {
                crate::confine::unfiltered_threads(pid, inherited)
            })
            .await
            .unwrap_or_else(|_| crate::confine::unfiltered_threads(pid, inherited));
            match threads {
                Ok(unfiltered) if unfiltered.is_empty() => {
                    info!(
                        target: "vm",
                        vm_id = %self.vm_id,
                        waited_ms = started.elapsed().as_millis(),
                        "every thread of the confined VMM runs under its seccomp filter"
                    );
                    return Ok(());
                }
                Ok(unfiltered) if started.elapsed() >= SECCOMP_VERIFY_DEADLINE => bail!(
                    "the VMM of {} is confined, and these threads run without a seccomp \
                     filter of their own {:?} after Firecracker built the VM (fcvm itself \
                     runs under {inherited}, which each inherits): {}",
                    self.vm_id,
                    SECCOMP_VERIFY_DEADLINE,
                    unfiltered.join(", ")
                ),
                Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
                Err(error) => bail!(
                    "the VMM of {} is confined, and its threads cannot be read: {error:#}",
                    self.vm_id
                ),
            }
        }
    }

    /// [`Self::check_confined`], killing the VMM when it fails.
    pub async fn verify_confined(&mut self) -> Result<()> {
        let Err(error) = self.check_confined().await else {
            return Ok(());
        };
        if let Err(kill) = self.kill().await {
            warn!(target: "vm", vm_id = %self.vm_id, error = %kill, "killing the unfiltered VMM");
        }
        Err(error.context("the confined VMM was killed"))
    }

    /// Non-blocking check if the VM process has exited.
    /// Returns Some(ExitStatus) if the process has exited, None if still running.
    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        if let Some(ref mut process) = self.process {
            // Gate wait4(WNOHANG) on pidfd readiness so polling liveness does not acquire
            // tasklist_lock while Firecracker is still running.
            if let Some(pidfd) = self.pidfd.get_or_open(process) {
                if !pidfd.has_exited() {
                    return Ok(None);
                }
            }
            match process
                .try_wait()
                .context("checking Firecracker process status")?
            {
                Some(status) => {
                    self.process = None;
                    self.pidfd.clear();
                    self.release_memory();
                    self.stop_log_follower();
                    self.report_confinement_stop_now();
                    Ok(Some(status))
                }
                None => Ok(None),
            }
        } else {
            bail!("VM process not running")
        }
    }

    /// Wait for the VM process to exit
    ///
    /// NOTE: This does NOT take ownership of the process handle.
    /// Use `kill()` to terminate and cleanup the process.
    pub async fn wait(&mut self) -> Result<std::process::ExitStatus> {
        if let Some(ref mut process) = self.process {
            if let Some(pidfd) = self.pidfd.get_or_open(process) {
                pidfd.exited().await;
            }
            let status = process
                .wait()
                .await
                .context("waiting for Firecracker process")?;
            // Process exited naturally, clear the handle
            self.process = None;
            self.pidfd.clear();
            self.release_memory();
            self.stop_log_follower();
            self.report_confinement_stop().await;
            Ok(status)
        } else {
            bail!("VM process not running")
        }
    }

    /// Starts repeating the VMM's ERROR lines from its log, if it has one. `start` has
    /// stopped the previous process's follower.
    fn start_log_follower(&mut self) {
        let Some(path) = self.log_path.clone() else {
            return;
        };
        let follower = Arc::new(Mutex::new(FirecrackerLogFollower::new(
            path,
            self.vm_id.clone(),
            self.log_cap,
        )));
        let polled = Arc::clone(&follower);
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(FIRECRACKER_LOG_POLL).await;
                let polled = Arc::clone(&polled);
                let read = tokio::task::spawn_blocking(move || {
                    if let Ok(mut follower) = polled.lock() {
                        follower.poll(false);
                    }
                });
                if read.await.is_err() {
                    return;
                }
            }
        });
        self.log_follower = Some((follower, task));
    }

    /// Stops the follower and reads the log once more, so an error logged just before the VMM
    /// exited is repeated too.
    fn stop_log_follower(&mut self) {
        if let Some((follower, task)) = self.log_follower.take() {
            task.abort();
            if let Ok(mut follower) = follower.lock() {
                follower.poll(true);
            }
        }
    }

    /// SIGKILL the Firecracker process without waiting for it to exit.
    ///
    /// Pairs with [`Self::reap`]. Keeping the handle here (rather than taking it) is what
    /// lets the caller signal other processes before coming back to wait on this one.
    pub fn start_kill(&mut self) -> Result<()> {
        if let Some(ref mut process) = self.process {
            info!(vm_id = %self.vm_id, "SIGKILL to Firecracker process");
            process
                .start_kill()
                .context("sending SIGKILL to Firecracker process")?;
        }
        Ok(())
    }

    /// Wait for the Firecracker process to exit and reap it.
    ///
    /// The bulk of the wait is the kernel reclaiming the guest's address space, so this
    /// returning means the guest memory is genuinely released — not just signalled.
    pub async fn reap(&mut self) {
        let reaped = if let Some(mut process) = self.process.take() {
            let pidfd = self
                .pidfd
                .take_for(&process)
                .or_else(|| crate::utils::ChildPidfd::for_child(&process));
            if let Some(pidfd) = pidfd {
                pidfd.exited().await;
            }
            let _ = process.wait().await;
            true
        } else {
            self.pidfd.clear();
            false
        };
        self.release_memory();
        self.stop_log_follower();
        if reaped {
            self.report_confinement_stop().await;
        }
    }

    /// SIGKILL the Firecracker process and reap it. For callers that have nothing else to
    /// tear down concurrently; teardown proper uses the two phases separately.
    pub async fn kill(&mut self) -> Result<()> {
        self.start_kill()?;
        self.reap().await;
        Ok(())
    }

    /// Stream serial console output
    pub async fn stream_console(&self, console_path: &Path) -> Result<mpsc::Receiver<String>> {
        let (tx, rx) = mpsc::channel(100);
        let console_path = console_path.to_owned();

        tokio::spawn(async move {
            // Wait for console device to appear
            for _ in 0..SOCKET_WAIT_RETRY_COUNT {
                if console_path.exists() {
                    break;
                }
                tokio::time::sleep(SOCKET_WAIT_RETRY_DELAY).await;
            }

            if !console_path.exists() {
                error!("console device not found at {:?}", console_path);
                return;
            }

            // Open and stream the console
            match tokio::fs::File::open(&console_path).await {
                Ok(file) => {
                    let reader = BufReader::new(file);
                    let mut lines = reader.lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if tx.send(line).await.is_err() {
                            break; // Receiver dropped
                        }
                    }
                }
                Err(e) => error!("failed to open console: {}", e),
            }
        });

        Ok(rx)
    }

    /// Get VM ID
    pub fn vm_id(&self) -> &str {
        &self.vm_id
    }
}

impl Drop for VmManager {
    fn drop(&mut self) {
        self.stop_log_follower();
        // Clean up socket on drop
        if self.socket_path.exists() {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

/// Log one line Firecracker printed: from its stderr, or from its stdout, which is the guest's
/// serial console. A console line fcvm keeps above DEBUG goes under fcvm's own targets
/// (`log_console_line_under_fcvm`); a stderr line naming fc-agent to WARN; everything else to
/// DEBUG under `firecracker`.
fn log_firecracker_line(clean: &str, is_stderr: bool) {
    if is_stderr {
        if crate::utils::console_line_is_important(clean) {
            warn!(target: "firecracker", "{}", clean);
        } else {
            debug!(target: "firecracker", "{}", clean);
        }
    } else if !crate::utils::log_console_line_under_fcvm(clean) {
        debug!(target: "firecracker", "{}", clean);
    }
}

#[cfg(test)]
mod tests {

    /// Every function that reaps the Firecracker process reports a syscall the confined
    /// policy stopped, whatever the exit status: on an x64 runner fcvm killed a VMM its
    /// policy had stopped (the restore it served failed first), and the exit-status check
    /// that stood here said nothing.
    #[test]
    fn every_reap_of_the_vmm_reports_a_trapped_syscall() {
        let source = include_str!("vm.rs");
        let body = |signature: &str| {
            let start = source
                .find(signature)
                .unwrap_or_else(|| panic!("{signature}"));
            let rest = &source[start..];
            &rest[..rest.find("\n    }\n").unwrap()]
        };
        let code = &source[..source.find(concat!("#[cfg", "(test)]")).unwrap()];
        let reaps = code.matches(concat!(".wait", "()")).count()
            + code.matches(concat!(".try", "_wait()")).count()
            - code.matches(concat!("self.try", "_wait()")).count();
        let reapers = [
            "pub fn try_wait(&mut self)",
            "pub async fn wait(&mut self)",
            "pub async fn reap(&mut self)",
        ];
        assert_eq!(
            reaps,
            reapers.len(),
            "a new place reaps the VMM: add it here"
        );
        for signature in reapers {
            assert!(
                body(signature).contains(concat!("self.report_confinement", "_stop")),
                "{signature} does not report a trapped syscall"
            );
        }
    }

    /// The launch that hands a VMM the confined filter also gives it the confined
    /// environment: one malloc arena. Without it glibc reserves a thread's own arena with an
    /// mmap of MAP_NORESERVE, which three of the policy's thread classes do not list
    /// (`confine::CONFINED_VMM_ENV`).
    #[test]
    fn a_confined_launch_sets_the_confined_environment() {
        let source = include_str!("vm.rs");
        let code = &source[..source.find(concat!("#[cfg", "(test)]")).unwrap()];
        let filter = code
            .find(concat!("cmd.arg(\"--seccomp", "-filter\")"))
            .expect("the launch passes the confined filter");
        let block = &code[filter..];
        let block = &block[..block.find("\n        }\n").unwrap()];
        assert!(
            block.contains(concat!("cmd.envs(crate::confine::CONFINED", "_VMM_ENV")),
            "the confined launch does not set the confined environment: {block}"
        );
        assert!(crate::confine::CONFINED_VMM_ENV.contains(&("MALLOC_ARENA_MAX", "1")));
        // A zone that names no file: glibc then reads no zone file at the first log line,
        // which the api and vcpu classes could not do (lseek, read).
        assert!(crate::confine::CONFINED_VMM_ENV.contains(&("TZ", "<UTC>0")));
    }

    /// A confined manager refuses launch arguments that turn seccomp off or set a filter,
    /// before it touches its log or socket, whatever the caller resolved.
    #[tokio::test]
    async fn a_confined_launch_refuses_arguments_that_override_seccomp() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("firecracker.log");
        std::fs::write(&log, "kept").unwrap();
        let mut vm = VmManager::new(
            "confined-args".to_string(),
            dir.path().join("api.sock"),
            Some(log.clone()),
            crate::confine::Decision::for_test(Some(crate::confine::Confinement {
                landlock_abi: crate::confine::LANDLOCK_ABI_FLOOR,
                layers: vec![crate::confine::Layer::Process],
                core_limit: 1,
                seccomp: None,
            })),
        );
        for args in ["--no-seccomp", "--enable-nv2 --seccomp-filter /x.bpf"] {
            let error = vm
                .start(
                    std::path::Path::new("/nonexistent/firecracker"),
                    None,
                    Some(args),
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("which confinement owns"), "{args}: {error}");
        }
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "kept");
    }

    use super::*;
    use crate::utils::DirEventSource;
    use std::future::{poll_fn, Future};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::pin::Pin;
    use std::task::Poll;

    const BLOCK_ENOSPC: &str = "2026-11-23T00:09:21.211902195 [anonymous-instance:main:ERROR:src/vmm/src/devices/virtio/block/virtio/request.rs:121] Failed to execute Out virtio block request: FileEngine(Sync(Transfer(IOError(Os { code: 28, kind: StorageFull, message: \"No space left on device\" }))))";
    const INFO_LINE: &str = "2026-11-23T00:04:33.374854932 [anonymous-instance:main:INFO:src/vmm/src/devices/virtio/device.rs:228] [Block:rootfs] notifying queues";

    /// The lines one [`FirecrackerLogErrors::read_new`] adds, for a read that must succeed.
    fn read_new_lines<F: std::io::Read + std::io::Seek>(
        errors: &mut FirecrackerLogErrors,
        file: &mut F,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        errors.read_new(file, &mut lines).unwrap();
        lines
    }

    #[test]
    fn firecracker_error_lines_are_picked_by_their_level() {
        assert!(is_firecracker_error_line(BLOCK_ENOSPC));
        assert!(!is_firecracker_error_line(INFO_LINE));
        // The level is the third field of the origin, not any "ERROR" in the message.
        assert!(!is_firecracker_error_line(
            "2026-11-23T00:04:33.37 [anonymous-instance:main:WARN:src/x.rs:1] saw ERROR: in a message"
        ));
        assert!(!is_firecracker_error_line("ERROR without an origin"));
    }

    #[test]
    fn firecracker_log_errors_returns_each_complete_error_line_once() {
        let mut file = std::io::Cursor::new(Vec::new());
        let mut errors = FirecrackerLogErrors::default();
        file.get_mut()
            .extend_from_slice(format!("{INFO_LINE}\n{}", &BLOCK_ENOSPC[..40]).as_bytes());
        assert!(read_new_lines(&mut errors, &mut file).is_empty());
        file.get_mut()
            .extend_from_slice(format!("{}\n{INFO_LINE}\n", &BLOCK_ENOSPC[40..]).as_bytes());
        assert_eq!(
            read_new_lines(&mut errors, &mut file),
            vec![BLOCK_ENOSPC.to_string()]
        );
        assert!(read_new_lines(&mut errors, &mut file).is_empty());
    }

    #[test]
    fn firecracker_log_errors_counts_the_errors_past_the_cap() {
        let lines: String = (0..REPEATED_FIRECRACKER_ERRORS + 5)
            .map(|_| format!("{BLOCK_ENOSPC}\n"))
            .collect();
        let mut file = std::io::Cursor::new(lines.into_bytes());
        let mut errors = FirecrackerLogErrors::default();
        assert_eq!(
            read_new_lines(&mut errors, &mut file).len(),
            REPEATED_FIRECRACKER_ERRORS
        );
        assert_eq!(errors.counted, 5);
    }

    /// Serves `inner` until a read starts at or past `fail_at`, then fails every read.
    struct FailingLog {
        inner: std::io::Cursor<Vec<u8>>,
        fail_at: u64,
    }

    impl std::io::Read for FailingLog {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.inner.position() >= self.fail_at {
                return Err(std::io::Error::other("injected read failure"));
            }
            self.inner.read(buf)
        }
    }

    impl std::io::Seek for FailingLog {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn read_rest_keeps_the_errors_it_read_before_a_failed_read() {
        let backlog = format!("{INFO_LINE}\n")
            .repeat((FIRECRACKER_LOG_READ_MAX as usize / (INFO_LINE.len() + 1)) + 10);
        let mut file = FailingLog {
            inner: std::io::Cursor::new(format!("{BLOCK_ENOSPC}\n{backlog}").into_bytes()),
            fail_at: FIRECRACKER_LOG_READ_MAX,
        };
        let mut errors = FirecrackerLogErrors::default();
        let mut lines = Vec::new();
        let read = errors.read_rest(&mut file, &mut lines);
        assert_eq!(lines, vec![BLOCK_ENOSPC.to_string()]);
        assert!(read.is_err());
    }

    #[test]
    fn read_rest_keeps_the_errors_read_inside_the_piece_that_fails() {
        let head = format!("{BLOCK_ENOSPC}\n");
        let mut file = FailingLog {
            inner: std::io::Cursor::new(format!("{head}{INFO_LINE}\n").into_bytes()),
            fail_at: head.len() as u64,
        };
        let mut errors = FirecrackerLogErrors::default();
        let mut lines = Vec::new();
        let read = errors.read_rest(&mut file, &mut lines);
        assert_eq!(lines, vec![BLOCK_ENOSPC.to_string()]);
        assert!(read.is_err());
    }

    #[test]
    fn the_follower_keeps_trying_a_log_it_could_not_open() {
        if nix::unistd::geteuid().is_root() {
            // Root opens a mode-000 file, so the refusal this test needs cannot happen.
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("firecracker.log");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut follower = FirecrackerLogFollower::new(path.clone(), "vm-test".to_string(), None);
        let refused = follower.poll(false);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(
            follower.poll(false).is_empty(),
            "the refusal is reported once"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&path, format!("{BLOCK_ENOSPC}\n")).unwrap();
        assert_eq!(
            follower.poll(true),
            vec![format!("Firecracker logged an error: {BLOCK_ENOSPC}")]
        );
    }

    #[test]
    fn the_last_poll_says_when_the_log_never_appeared() {
        let dir = tempfile::tempdir().unwrap();
        let mut follower = FirecrackerLogFollower::new(
            dir.path().join("firecracker.log"),
            "vm-test".to_string(),
            None,
        );
        assert!(follower.poll(false).is_empty());
        let last = follower.poll(true);
        assert_eq!(last.len(), 1, "{last:?}");
        assert!(last[0].contains("never created"), "{last:?}");
    }

    /// Below Debug, Firecracker's log goes to the VM's runtime directory (tmpfs), held to
    /// [`FIRECRACKER_LOG_RUNTIME_CAP`]. At Debug it stays on the store, whole: Firecracker
    /// writes one line per vsock packet, gigabytes an hour, which tmpfs cannot hold.
    #[test]
    fn each_log_level_puts_firecrackers_log_where_it_belongs() {
        let runtime = Path::new("/run/fcvm/vm/3c/0123456789ab");
        let disk = Path::new("/store/vm-disks/3c/vm-0123456789abcdef");
        let in_runtime = FirecrackerLog {
            path: runtime.join(FIRECRACKER_LOG),
            cap: Some(FIRECRACKER_LOG_RUNTIME_CAP),
        };
        let on_store = FirecrackerLog {
            path: disk.join(FIRECRACKER_LOG),
            cap: None,
        };
        // What the environment names, through the parse `firecracker_log` reads it with.
        for (requested, expected) in [
            (None, &in_runtime),
            (Some(""), &in_runtime),
            (Some("Error"), &in_runtime),
            (Some("warning"), &in_runtime),
            (Some("Info"), &in_runtime),
            (Some("debug"), &on_store),
            (Some("Debug"), &on_store),
        ] {
            let level = firecracker_log_level(requested).unwrap();
            assert_eq!(
                &firecracker_log_at(level, runtime, disk),
                expected,
                "FCVM_FIRECRACKER_LOG_LEVEL={requested:?}"
            );
        }
    }

    /// A directory on tmpfs when the host has one (the runtime directory is tmpfs), else the
    /// default temporary directory.
    fn tmpfs_dir() -> tempfile::TempDir {
        tempfile::tempdir_in("/dev/shm").unwrap_or_else(|_| tempfile::tempdir().unwrap())
    }

    /// A log with a cap is held to it while Firecracker keeps writing at its own offset: the
    /// follower drops the oldest part, says so the first time and at the end, still repeats an
    /// ERROR line written after the drop, and the teardown copy starts after the dropped part
    /// with a line that says how much was dropped.
    ///
    /// RED BEFORE THE FIX: nothing dropped anything, so the file held all it was written.
    #[tokio::test]
    async fn the_follower_holds_a_log_to_its_cap_and_says_so() {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;
        const CAP: u64 = 64 << 10;
        let dir = tmpfs_dir();
        let path = dir.path().join(FIRECRACKER_LOG);
        // Firecracker's descriptor: opened for writing without O_APPEND, written at its own
        // offset, never reopened.
        let mut vmm = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let line = |n: usize| {
            format!(
                "2026-12-13T00:00:00.000000000 [anonymous-instance:main:INFO:src/vmm/src/lib.rs:1] \
                 request {n:08} took 12 us\n"
            )
        };
        let mut written = 0u64;
        let mut write = |vmm: &mut std::fs::File, text: &str| {
            vmm.write_all(text.as_bytes()).unwrap();
            written += text.len() as u64;
        };
        for n in 0..8192 {
            write(&mut vmm, &line(n));
        }
        let mut follower =
            FirecrackerLogFollower::new(path.clone(), "vm-test".to_string(), Some(CAP));
        let first = follower.poll(false);
        assert!(
            first.iter().any(|m| m.contains("passed the 64 KiB")),
            "{first:?}"
        );
        let held = |path: &Path| std::fs::metadata(path).unwrap().blocks() * 512;
        assert!(
            held(&path) <= CAP + 2 * FIRECRACKER_LOG_DROP_GRANULE,
            "{} bytes held of a log capped at {CAP}, {written} written",
            held(&path)
        );

        // Firecracker writes on at its offset; an error it logs now is still repeated.
        write(&mut vmm, &format!("{BLOCK_ENOSPC}\n"));
        for n in 8192..16384 {
            write(&mut vmm, &line(n));
        }
        let second = follower.poll(false);
        assert_eq!(
            second,
            vec![format!("Firecracker logged an error: {BLOCK_ENOSPC}")],
            "the first drop is announced once"
        );
        assert!(held(&path) <= CAP + 2 * FIRECRACKER_LOG_DROP_GRANULE);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), written);
        let last = follower.poll(true);
        assert!(
            last.iter()
                .any(|m| m.starts_with("dropped the oldest ") && m.contains("to hold it to 64 KiB")),
            "{last:?}"
        );

        // Teardown's copy starts after the dropped part and says how much it was.
        let dest = dir.path().join("kept.log");
        crate::commands::common::publish_log(&path, &dest, Some(16 << 20))
            .await
            .unwrap();
        let kept = std::fs::read(&dest).unwrap();
        assert!(
            !kept.contains(&0),
            "the copy holds the dropped part's zeros"
        );
        let text = String::from_utf8(kept).unwrap();
        let mut lines = text.lines();
        let not_kept = lines.next().unwrap();
        assert!(
            not_kept.starts_with("fcvm: the first ")
                && not_kept.ends_with(&format!(" of this log's {written} bytes were not kept")),
            "{not_kept}"
        );
        let dropped = lines.next().unwrap();
        assert!(
            dropped.starts_with("fcvm: ")
                && dropped.ends_with(
                    " of them were dropped while the VM ran, to hold the log in the VM's \
                     runtime directory to its cap"
                ),
            "{dropped}"
        );
        // Whole lines from there on, to the last one written.
        let rest: Vec<&str> = lines.collect();
        assert!(rest.len() > 100, "{} lines kept", rest.len());
        assert!(
            rest.iter()
                .all(|l| l.len() + 1 == line(0).len() && l.ends_with(" took 12 us")),
            "a kept line is not a whole one"
        );
        assert!(text.ends_with(&line(16383)));
        assert!((text.len() as u64) < CAP + 2 * FIRECRACKER_LOG_DROP_GRANULE + 256);
    }

    /// The cap drops only what the follower has read. A backlog larger than one read
    /// ([`FIRECRACKER_LOG_READ_MAX`]) with an ERROR line past the first read: the first poll
    /// reads 16 MiB, and the drop it makes must stop there, so the next poll still finds the
    /// error.
    ///
    /// RED BEFORE THE FIX: the drop reached the file's last `cap` bytes, past the unread error,
    /// and moved the reading past it, so the error was never repeated.
    #[test]
    fn the_cap_drops_nothing_the_follower_has_not_read() {
        use std::io::Write;
        const CAP: u64 = 64 << 10;
        let dir = tmpfs_dir();
        let path = dir.path().join(FIRECRACKER_LOG);
        let mut vmm = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .unwrap();
        let info =
            "2026-12-13T00:00:00.000000000 [anonymous-instance:main:INFO:src/vmm/src/lib.rs:1] \
                    request took 12 us\n";
        let mut text = String::new();
        while (text.len() as u64) < FIRECRACKER_LOG_READ_MAX + (1 << 20) {
            text.push_str(info);
        }
        text.push_str(BLOCK_ENOSPC);
        text.push('\n');
        for _ in 0..4096 {
            text.push_str(info);
        }
        vmm.write_all(text.as_bytes()).unwrap();
        let mut follower =
            FirecrackerLogFollower::new(path.clone(), "vm-test".to_string(), Some(CAP));
        let first = follower.poll(false);
        assert!(
            !first.iter().any(|m| m.contains("Failed to execute")),
            "the first poll reads only {FIRECRACKER_LOG_READ_MAX} bytes: {first:?}"
        );
        let dropped = follower.cap.as_ref().unwrap().dropped;
        assert!(
            dropped <= follower.errors.offset,
            "dropped {dropped} bytes, past the {} the follower read",
            follower.errors.offset
        );
        let second = follower.poll(false);
        assert!(
            second
                .iter()
                .any(|m| m == &format!("Firecracker logged an error: {BLOCK_ENOSPC}")),
            "{second:?}"
        );
    }

    #[test]
    fn the_follower_says_once_when_its_log_is_not_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("firecracker.log");
        std::fs::create_dir(&path).unwrap();
        let mut follower = FirecrackerLogFollower::new(path, "vm-test".to_string(), None);
        let first = follower.poll(false);
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(first[0].contains("not a regular file"), "{first:?}");
        assert!(follower.poll(true).is_empty());
    }

    #[test]
    fn the_follower_reports_a_fifo_without_blocking_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("firecracker.log");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let mut follower = FirecrackerLogFollower::new(path.clone(), "vm-test".to_string(), None);
        let (done, polled) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(follower.poll(true));
        });
        let result = polled.recv_timeout(Duration::from_secs(5));
        if result.is_err() {
            // A regression that blocks in open: release it so the thread can finish.
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path);
        }
        let messages = result.expect("polling a FIFO with no writer blocked");
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(messages[0].contains("not a regular file"), "{messages:?}");
    }

    #[test]
    fn a_failed_read_reports_its_errors_before_the_failure() {
        let messages = read_messages(
            vec![BLOCK_ENOSPC.to_string()],
            Err(std::io::Error::other("injected read failure")),
        );
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_eq!(
            messages[0],
            format!("Firecracker logged an error: {BLOCK_ENOSPC}")
        );
        assert!(messages[1].starts_with("cannot read Firecracker's log (injected read failure)"));
    }

    #[test]
    fn the_last_poll_reaches_an_error_behind_a_large_backlog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("firecracker.log");
        let backlog = format!("{INFO_LINE}\n")
            .repeat((FIRECRACKER_LOG_READ_MAX as usize / (INFO_LINE.len() + 1)) + 10);
        std::fs::write(&path, format!("{backlog}{BLOCK_ENOSPC}\n")).unwrap();
        let mut follower = FirecrackerLogFollower::new(path, "vm-test".to_string(), None);
        assert_eq!(
            follower.poll(true),
            vec![format!("Firecracker logged an error: {BLOCK_ENOSPC}")]
        );
    }

    #[test]
    fn firecracker_log_errors_read_rest_reads_a_log_that_shrank_from_its_start() {
        let mut file = std::io::Cursor::new(format!("{INFO_LINE}\n{INFO_LINE}\n").into_bytes());
        let mut errors = FirecrackerLogErrors::default();
        assert!(read_new_lines(&mut errors, &mut file).is_empty());
        let short = "t [i:main:ERROR:f.rs:1] x";
        *file.get_mut() = format!("{short}\n").into_bytes();
        let mut lines = Vec::new();
        errors.read_rest(&mut file, &mut lines).unwrap();
        assert_eq!(lines, vec![short.to_string()]);
    }

    #[test]
    fn a_poll_after_the_last_one_reads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("firecracker.log");
        std::fs::write(&path, format!("{INFO_LINE}\n")).unwrap();
        let mut follower = FirecrackerLogFollower::new(path.clone(), "vm-test".to_string(), None);
        assert!(follower.poll(true).is_empty());
        // A read the stopped follower's task had already queued runs after the relaunch emptied
        // the log and the next process wrote an error: that error is the new follower's.
        let short = "t [i:main:ERROR:f.rs:1] new";
        assert!(short.len() < INFO_LINE.len());
        std::fs::write(&path, format!("{short}\n")).unwrap();
        assert!(follower.poll(false).is_empty());
    }

    #[test]
    fn start_stops_the_old_follower_then_empties_the_log_then_starts_the_new_one() {
        let src = include_str!("vm.rs");
        let start = &src[src.find("    pub async fn start(").unwrap()..];
        let start = &start[..start.find("\n    }\n").unwrap()];
        let at = |needle: &str| {
            start
                .find(needle)
                .unwrap_or_else(|| panic!("start() no longer contains {needle}"))
        };
        assert!(
            at("self.stop_log_follower();") < at("clear_log_before_launch(")
                && at("clear_log_before_launch(")
                    < at(".context(\"spawning Firecracker process\")")
                && at(".context(\"spawning Firecracker process\")")
                    < at("self.start_log_follower();"),
            "start() must stop the old follower, empty the log, spawn, then start the new follower"
        );
    }

    #[test]
    fn a_relaunch_repeats_only_the_new_processs_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("firecracker.log");
        std::fs::write(&path, format!("{BLOCK_ENOSPC}\n{INFO_LINE}\n")).unwrap();
        clear_log_before_launch(&path).unwrap();
        // Firecracker writes from the start of the file without truncating it.
        let short = "t [i:main:ERROR:f.rs:1] new";
        let mut log = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        std::io::Write::write_all(&mut log, format!("{short}\n").as_bytes()).unwrap();
        let mut errors = FirecrackerLogErrors::default();
        let mut file = std::fs::File::open(&path).unwrap();
        assert_eq!(
            read_new_lines(&mut errors, &mut file),
            vec![short.to_string()]
        );
        clear_log_before_launch(&dir.path().join("missing.log")).unwrap();
        assert!(!dir.path().join("missing.log").exists());
    }

    #[test]
    fn the_last_poll_reports_the_counted_errors_after_a_failed_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("firecracker.log");
        std::fs::write(
            &path,
            format!("{BLOCK_ENOSPC}\n").repeat(REPEATED_FIRECRACKER_ERRORS + 5),
        )
        .unwrap();
        let mut follower = FirecrackerLogFollower::new(path, "vm-test".to_string(), None);
        assert_eq!(follower.poll(false).len(), REPEATED_FIRECRACKER_ERRORS);
        // Reading a directory fails with EISDIR.
        follower.file = Some(std::fs::File::open(dir.path()).unwrap());
        assert!(follower.poll(false)[0].starts_with("cannot read Firecracker's log"));
        let last = follower.poll(true);
        assert_eq!(
            last,
            vec!["Firecracker logged 5 more errors than are repeated here; they are in its log until a relaunch empties it"]
        );
    }

    #[test]
    fn firecracker_log_errors_reads_a_truncated_log_from_its_start() {
        let mut file = std::io::Cursor::new(format!("{INFO_LINE}\n{INFO_LINE}\n").into_bytes());
        let mut errors = FirecrackerLogErrors::default();
        assert!(read_new_lines(&mut errors, &mut file).is_empty());
        let short = "t [i:main:ERROR:f.rs:1] x";
        assert!(short.len() + 1 < 2 * (INFO_LINE.len() + 1));
        *file.get_mut() = format!("{short}\n").into_bytes();
        file.set_position(0);
        assert_eq!(
            read_new_lines(&mut errors, &mut file),
            vec![short.to_string()]
        );
    }

    #[derive(Clone, Copy)]
    enum ProbeStep {
        Ready,
        NotFound,
        Refused,
    }

    struct ScriptedProbe {
        steps: VecDeque<ProbeStep>,
        repeat: Option<ProbeStep>,
        calls: usize,
    }

    impl ScriptedProbe {
        fn once(steps: impl IntoIterator<Item = ProbeStep>) -> Self {
            Self {
                steps: steps.into_iter().collect(),
                repeat: None,
                calls: 0,
            }
        }

        fn repeating(step: ProbeStep) -> Self {
            Self {
                steps: VecDeque::new(),
                repeat: Some(step),
                calls: 0,
            }
        }
    }

    impl ApiSocketProbe for ScriptedProbe {
        async fn connect(&mut self, _socket_path: &Path) -> std::io::Result<()> {
            self.calls += 1;
            let step = self
                .steps
                .pop_front()
                .or(self.repeat)
                .expect("scripted API-socket probe exhausted");
            match step {
                ProbeStep::Ready => Ok(()),
                ProbeStep::NotFound => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
                ProbeStep::Refused => {
                    Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
                }
            }
        }
    }

    enum EventStep {
        Wake,
        ReadError,
    }

    struct ScriptedEvents {
        steps: VecDeque<EventStep>,
        calls: usize,
    }

    impl ScriptedEvents {
        fn new(steps: impl IntoIterator<Item = EventStep>) -> Self {
            Self {
                steps: steps.into_iter().collect(),
                calls: 0,
            }
        }
    }

    impl DirEventSource for ScriptedEvents {
        fn is_available(&self) -> bool {
            true
        }

        async fn next_event(&mut self) -> anyhow::Result<()> {
            self.calls += 1;
            let step = self.steps.pop_front().expect("event script exhausted");
            match step {
                EventStep::Wake => Ok(()),
                EventStep::ReadError => Err(anyhow!("injected inotify read failure")),
            }
        }
    }

    fn manager_with_live_child(socket_path: PathBuf) -> VmManager {
        let mut command = Command::new("cat");
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let child = command.spawn().expect("spawn live child");

        let mut vm = VmManager::new(
            "wait-test".to_string(),
            socket_path,
            None,
            crate::confine::Decision::for_test(None),
        );
        vm.process = Some(child);
        vm
    }

    async fn assert_pending_once<F>(mut future: Pin<&mut F>)
    where
        F: Future,
    {
        poll_fn(|cx| match future.as_mut().poll(cx) {
            Poll::Pending => Poll::Ready(()),
            Poll::Ready(_) => panic!("future completed before its required signal"),
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn api_socket_event_queued_after_check_wakes_without_clock_fallback() {
        let dir = tempfile::tempdir().expect("create socket directory");
        let mut vm = manager_with_live_child(dir.path().join("api.sock"));
        let mut probe = ScriptedProbe::once([ProbeStep::NotFound, ProbeStep::Ready]);
        let mut events = ScriptedEvents::new([EventStep::Wake]);
        let before = tokio::time::Instant::now();

        vm.wait_for_socket_with(&mut probe, &mut events)
            .await
            .expect("queued directory event should trigger a second probe");

        assert_eq!(probe.calls, 2);
        assert_eq!(events.calls, 1);
        assert_eq!(tokio::time::Instant::now(), before, "safety tick fired");
        vm.kill().await.expect("stop live child");
    }

    #[tokio::test(start_paused = true)]
    async fn api_socket_unavailable_watch_uses_ten_millisecond_fallback() {
        let dir = tempfile::tempdir().expect("create socket directory");
        let mut vm = manager_with_live_child(dir.path().join("api.sock"));
        let mut probe = ScriptedProbe::once([ProbeStep::NotFound, ProbeStep::Ready]);
        let mut no_watch = None::<crate::utils::DirWatch>;
        let before = tokio::time::Instant::now();

        vm.wait_for_socket_with(&mut probe, &mut no_watch)
            .await
            .expect("poll fallback should re-probe without inotify");

        assert_eq!(probe.calls, 2);
        assert_eq!(
            tokio::time::Instant::now() - before,
            SOCKET_WAIT_RETRY_DELAY
        );
        vm.kill().await.expect("stop live child");
    }

    #[tokio::test(start_paused = true)]
    async fn api_socket_inotify_read_error_uses_ten_millisecond_fallback() {
        let dir = tempfile::tempdir().expect("create socket directory");
        let mut vm = manager_with_live_child(dir.path().join("api.sock"));
        let mut probe = ScriptedProbe::once([ProbeStep::NotFound, ProbeStep::Ready]);
        let mut events = ScriptedEvents::new([EventStep::ReadError]);
        let before = tokio::time::Instant::now();

        vm.wait_for_socket_with(&mut probe, &mut events)
            .await
            .expect("watch read failure should degrade to polling");

        assert_eq!(probe.calls, 2);
        assert_eq!(events.calls, 1);
        assert_eq!(
            tokio::time::Instant::now() - before,
            SOCKET_WAIT_RETRY_DELAY
        );
        vm.kill().await.expect("stop live child");
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_refusal_reports_child_exit_after_complete_stderr() {
        let dir = tempfile::tempdir().expect("create socket directory");
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("exit 23")
            .spawn()
            .expect("spawn exited child");
        let status = child.wait().await.expect("reap exited child");
        assert_eq!(status.code(), Some(23));

        let mut vm = VmManager::new(
            "refused-test".to_string(),
            dir.path().join("api.sock"),
            None,
            crate::confine::Decision::for_test(None),
        );
        vm.process = Some(child);

        let (reader_started_tx, reader_started_rx) = tokio::sync::oneshot::channel();
        let (release_reader_tx, release_reader_rx) = tokio::sync::oneshot::channel();
        let stderr_tail = Arc::clone(&vm.stderr_tail);
        vm.stderr_reader = Some(tokio::spawn(async move {
            let _ = reader_started_tx.send(());
            let _ = release_reader_rx.await;
            stderr_tail
                .lock()
                .expect("stderr tail lock")
                .push_back("final stderr line".to_string());
        }));
        reader_started_rx.await.expect("stderr reader parked");

        let mut probe = ScriptedProbe::repeating(ProbeStep::Refused);
        let mut no_watch = None::<crate::utils::DirWatch>;
        let mut wait = Box::pin(vm.wait_for_socket_with(&mut probe, &mut no_watch));

        // The exited-child diagnosis must park on the reader. If the
        // ECONNREFUSED branch skips liveness, or error formatting races EOF,
        // this future either retries or completes here instead.
        assert_pending_once(wait.as_mut()).await;
        release_reader_tx.send(()).expect("release stderr reader");
        let err = wait
            .await
            .expect_err("an exited child cannot become API-ready");
        let message = format!("{err:#}");

        assert_eq!(probe.calls, 1, "ECONNREFUSED skipped child liveness");
        assert!(
            message.contains("Firecracker exited with exit status: 23"),
            "{message}"
        );
        assert!(message.contains("final stderr line"), "{message}");
        assert!(!message.contains("socket not ready"), "{message}");
    }

    /// A Firecracker process that exits before creating its API socket must fail
    /// `start()` with its exit status and stderr output, not the generic
    /// "socket not ready after 5 seconds" timeout.
    #[tokio::test]
    async fn start_reports_immediate_firecracker_exit() {
        let dir = tempfile::tempdir().expect("create temp dir");

        let fake_fc = dir.path().join("fake-firecracker.sh");
        std::fs::write(
            &fake_fc,
            "#!/bin/sh\necho 'boom: bad firecracker argument' >&2\nexit 2\n",
        )
        .expect("write fake firecracker");
        std::fs::set_permissions(&fake_fc, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake firecracker");

        let socket_path = dir.path().join("api.sock");
        let mut vm = VmManager::new(
            "test-vm".to_string(),
            socket_path,
            None,
            crate::confine::Decision::for_test(None),
        );

        let err = vm
            .start(&fake_fc, None, None)
            .await
            .expect_err("start should fail when Firecracker exits immediately");
        let msg = format!("{:#}", err);

        assert!(
            msg.contains("Firecracker exited with"),
            "error should report the child exit status, got: {msg}"
        );
        assert!(
            msg.contains("boom: bad firecracker argument"),
            "error should include Firecracker's stderr output, got: {msg}"
        );
        assert!(
            !msg.contains("socket not ready"),
            "launch failure must not be reported as a socket timeout, got: {msg}"
        );
    }

    #[repr(C)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    fn forbid_wait_syscalls_with_eperm() {
        const BPF_LD: u16 = 0x00;
        const BPF_W: u16 = 0x00;
        const BPF_ABS: u16 = 0x20;
        const BPF_JMP: u16 = 0x05;
        const BPF_JEQ: u16 = 0x10;
        const BPF_K: u16 = 0x00;
        const BPF_RET: u16 = 0x06;
        const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
        const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
        const SECCOMP_MODE_FILTER: libc::c_ulong = 2;

        let filter = [
            // Load seccomp_data.nr (offset 0).
            SockFilter {
                code: BPF_LD | BPF_W | BPF_ABS,
                jt: 0,
                jf: 0,
                k: 0,
            },
            // If nr == SYS_wait4 -> DENY.
            SockFilter {
                code: BPF_JMP | BPF_JEQ | BPF_K,
                jt: 1,
                jf: 0,
                k: libc::SYS_wait4 as u32,
            },
            // If nr == SYS_waitid -> DENY, else ALLOW.
            SockFilter {
                code: BPF_JMP | BPF_JEQ | BPF_K,
                jt: 0,
                jf: 1,
                k: libc::SYS_waitid as u32,
            },
            SockFilter {
                code: BPF_RET | BPF_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ERRNO | (libc::EPERM as u32),
            },
            SockFilter {
                code: BPF_RET | BPF_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ALLOW,
            },
        ];
        let prog = SockFprog {
            len: filter.len() as u16,
            filter: filter.as_ptr(),
        };
        // SAFETY: setting NO_NEW_PRIVS and installing a static valid BPF program on this thread.
        unsafe {
            assert_eq!(
                libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0),
                0,
                "PR_SET_NO_NEW_PRIVS: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(
                libc::prctl(
                    libc::PR_SET_SECCOMP,
                    SECCOMP_MODE_FILTER,
                    &prog as *const SockFprog,
                    0,
                    0
                ),
                0,
                "PR_SET_SECCOMP: {}",
                std::io::Error::last_os_error()
            );
        }
    }

    /// Polling `VmManager::try_wait` and waiting in `wait_for_socket_with` while the VMM is
    /// alive must not invoke `wait4` or `waitid` (which acquire `tasklist_lock`).
    #[test]
    fn try_wait_and_wait_for_socket_do_not_call_wait4_while_child_is_alive() {
        const CHILD_ENV: &str = "FCVM_TEST_FORBID_WAIT4_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build current_thread runtime");
            rt.block_on(async {
                let dir = tempfile::tempdir().expect("tempdir");
                let mut vm = manager_with_live_child(dir.path().join("api.sock"));
                forbid_wait_syscalls_with_eperm();

                for _ in 0..20 {
                    let status = vm
                        .try_wait()
                        .expect("try_wait must not call wait4/waitid while child is alive");
                    assert!(status.is_none(), "live child reported as exited");
                }

                let mut probe = ScriptedProbe::once([
                    ProbeStep::NotFound,
                    ProbeStep::Refused,
                    ProbeStep::Refused,
                    ProbeStep::Ready,
                ]);
                let mut events = ScriptedEvents::new([EventStep::Wake]);
                vm.wait_for_socket_with(&mut probe, &mut events)
                    .await
                    .expect("wait_for_socket_with must not call wait4/waitid while child is alive");
                assert_eq!(probe.calls, 4);

                let _ = vm.start_kill();
                // Exit before teardown so runtime Drop does not need wait4.
                unsafe { libc::_exit(0) };
            });
            unreachable!();
        }

        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                "firecracker::vm::tests::try_wait_and_wait_for_socket_do_not_call_wait4_while_child_is_alive",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .expect("spawn seccomp child test");
        assert!(
            output.status.success(),
            "child test failed ({}):\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// When a VMM exits before creating its API socket while `wait_for_socket_with` is parked
    /// on inotify, the pidfd wakes the wait immediately instead of waiting for the 100ms
    /// safety tick.
    #[tokio::test]
    async fn wait_for_socket_wakes_on_child_exit_before_safety_tick() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut command = crate::utils::helper_command("sh");
        command
            .arg("-c")
            .arg("read line; exit 17")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = command.spawn().expect("spawn pipe-gated child");
        let stdin = child.stdin.take().expect("child stdin pipe");

        let mut vm = VmManager::new(
            "exit-wake-test".to_string(),
            dir.path().join("api.sock"),
            None,
            crate::confine::Decision::for_test(None),
        );
        vm.process = Some(child);

        let mut watch = Some(crate::utils::DirWatch::new(dir.path()).expect("DirWatch"));
        let mut probe = ScriptedProbe::repeating(ProbeStep::NotFound);

        let trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let closed_at = std::time::Instant::now();
            drop(stdin);
            closed_at
        });

        let err = vm
            .wait_for_socket_with(&mut probe, &mut watch)
            .await
            .expect_err("exited child must fail wait_for_socket_with");
        let closed_at = trigger.await.expect("trigger task");
        let elapsed = closed_at.elapsed();
        let msg = format!("{err:#}");

        assert!(
            msg.contains("Firecracker exited with exit status: 17"),
            "unexpected error: {msg}"
        );
        assert!(
            elapsed < Duration::from_millis(60),
            "wait_for_socket_with waited {:?} after child exit (expected pidfd wake well before 100ms safety tick)",
            elapsed
        );
    }

    #[test]
    fn firecracker_logs_at_info_unless_asked_otherwise() {
        assert_eq!(firecracker_log_level(None).unwrap(), "Info");
        assert_eq!(firecracker_log_level(Some("  ")).unwrap(), "Info");
        assert_eq!(firecracker_log_level(Some("debug")).unwrap(), "Debug");
        assert_eq!(firecracker_log_level(Some(" Warning ")).unwrap(), "Warning");
        let refused = firecracker_log_level(Some("verbose"))
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("FCVM_FIRECRACKER_LOG_LEVEL")
                && refused.contains("Error, Warning, Info, Debug"),
            "{refused}"
        );
    }

    /// What a fake Firecracker was started with, one argument per line, or None when it never ran.
    async fn arguments_of_a_start(requested: Option<&str>) -> (Result<()>, Option<Vec<String>>) {
        let dir = tempfile::tempdir().expect("create temp dir");
        let argv = dir.path().join("argv");
        let fake_fc = dir.path().join("fake-firecracker.sh");
        std::fs::write(
            &fake_fc,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 2\n",
                argv.display()
            ),
        )
        .expect("write fake firecracker");
        std::fs::set_permissions(&fake_fc, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake firecracker");
        let mut vm = VmManager::new(
            "test-vm".to_string(),
            dir.path().join("api.sock"),
            Some(dir.path().join("firecracker.log")),
            crate::confine::Decision::for_test(None),
        );
        vm.firecracker_log_level = requested.map(str::to_string);
        let started = vm.start(&fake_fc, None, None).await;
        let seen = std::fs::read_to_string(&argv)
            .ok()
            .map(|text| text.lines().map(str::to_string).collect());
        (started, seen)
    }

    fn level_in(arguments: &[String]) -> Option<&str> {
        let at = arguments
            .iter()
            .position(|argument| argument == "--level")?;
        arguments.get(at + 1).map(String::as_str)
    }

    #[tokio::test]
    async fn start_passes_the_log_level_to_firecracker() {
        let (_, seen) = arguments_of_a_start(None).await;
        let seen = seen.expect("the fake Firecracker ran");
        assert_eq!(level_in(&seen), Some("Info"), "{seen:?}");

        let (_, seen) = arguments_of_a_start(Some("debug")).await;
        let seen = seen.expect("the fake Firecracker ran");
        assert_eq!(level_in(&seen), Some("Debug"), "{seen:?}");

        let (started, seen) = arguments_of_a_start(Some("verbose")).await;
        let refused = format!(
            "{:#}",
            started.expect_err("an unknown level must not start a VM")
        );
        assert!(refused.contains("FCVM_FIRECRACKER_LOG_LEVEL"), "{refused}");
        assert!(seen.is_none(), "Firecracker must not be spawned: {seen:?}");
    }

    /// fc-agent's console lines reach a log filtered to fcvm's own targets (RUST_LOG=fcvm=info),
    /// and its errors fcvm's default log ("warn"). They were logged under `firecracker`, outside
    /// `fcvm`, so both filters dropped them (#1104). Kernel messages and vitals samples stay
    /// out of RUST_LOG=fcvm=debug, which job logs use.
    #[test]
    fn agent_console_lines_are_logged_under_fcvm() {
        use crate::utils::log_capture::logged;
        let agent = "[fc-agent] run_agent starting";
        let error = "[fc-agent] Error: mounting FUSE volumes: Read-only file system (os error 30)";
        let kernel = "[    1.234567] virtio_net virtio1 eth0: link up";
        let vitals = "[fcvm-vitals] MemFree: 646880 kB";
        let all = || {
            for line in [agent, error, kernel, vitals] {
                super::log_firecracker_line(line, false);
            }
        };
        let info = logged("fcvm=info", all);
        assert_eq!(info.matches("run_agent starting").count(), 1, "{info:?}");
        assert_eq!(info.matches("mounting FUSE volumes").count(), 1, "{info:?}");
        let default = logged("warn", all);
        assert!(default.contains("mounting FUSE volumes"), "{default:?}");
        assert!(!default.contains("run_agent starting"), "{default:?}");
        let debug = logged("fcvm=debug", all);
        assert!(
            !debug.contains("virtio_net") && !debug.contains("MemFree"),
            "a kernel message or a vitals sample under fcvm: {debug:?}"
        );
        let console = logged("firecracker=debug", all);
        assert!(
            console.contains("virtio_net") && console.contains("MemFree"),
            "{console:?}"
        );
    }

    /// A guest kernel's panic line reaches fcvm's default log (RUST_LOG unset is "warn") and a
    /// log filtered to fcvm's own targets (RUST_LOG=fcvm=info), exactly once: never also under the
    /// console's own `firecracker` target. A guest that panics resets, and Firecracker's own log
    /// says only that it did, so this line is the one record of why. The stack frames under it
    /// stay out.
    #[test]
    fn a_guest_kernel_panic_line_is_logged_once_at_warn_under_fcvm() {
        use crate::utils::log_capture::logged;
        let panic_line = "[    9.814619] Kernel panic - not syncing: sysrq triggered crash";
        let frame = "[    9.816260]  sysrq_handle_crash+0x15/0x20";
        for filter in ["warn", "fcvm=info"] {
            let log = logged(filter, || {
                super::log_firecracker_line(panic_line, false);
                super::log_firecracker_line(frame, false);
            });
            assert_eq!(
                log.matches("Kernel panic - not syncing").count(),
                1,
                "the panic line in a log filtered to {filter}: {log:?}"
            );
            assert!(
                !log.contains("sysrq_handle_crash"),
                "a stack frame at {filter}: {log:?}"
            );
        }
        let console_target = logged("firecracker=trace", || {
            super::log_firecracker_line(panic_line, false)
        });
        assert!(
            !console_target.contains("Kernel panic"),
            "the panic line was also logged under the console's target: {console_target:?}"
        );
    }

    /// A snapshot memory file for the mark tests.
    fn memory_file(dir: &Path) -> PathBuf {
        let path = dir.join("memory.bin");
        std::fs::write(&path, vec![0xA5u8; 64 * 1024]).expect("write memory file");
        path
    }

    /// Whether something holds `path` in use: a release pass's exclusive lock is refused.
    fn marked(path: &Path) -> bool {
        let pass = std::fs::File::open(path).expect("open as a release pass does");
        match pass.try_lock().map_err(std::io::Error::from) {
            Ok(()) => {
                pass.unlock().expect("unlock");
                false
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => true,
            Err(error) => panic!("locking {}: {error}", path.display()),
        }
    }

    /// Whether this process has `path` open: a deleted snapshot's memory file stays on
    /// disk for as long as a descriptor of it does.
    fn open_here(path: &Path) -> bool {
        let path = path.canonicalize().expect("canonical memory file path");
        std::fs::read_dir("/proc/self/fd")
            .expect("list this process's descriptors")
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target == path))
    }

    /// Close a live `cat` child's stdin, so it exits on its own.
    fn let_child_exit(vm: &mut VmManager) {
        drop(
            vm.process
                .as_mut()
                .expect("a live child")
                .stdin
                .take()
                .expect("piped stdin"),
        );
    }

    /// A guest reboot ends the VMM process and the relaunch is a cold boot in the same fcvm
    /// process (#1068): the run loop's `wait` sees the exit. The mark ends with the process.
    #[tokio::test]
    async fn the_memory_mark_ends_when_the_vmm_exits() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let memory = memory_file(dir.path());
        let mut vm = manager_with_live_child(dir.path().join("api.sock"));
        assert!(!marked(&memory), "control: nothing holds the file yet");

        vm.mark_memory_in_use(&memory).await.expect("mark");
        assert!(marked(&memory), "a running VMM's memory file is not marked");

        let_child_exit(&mut vm);
        vm.wait().await.expect("wait for the exit");
        assert!(!marked(&memory), "the mark outlived the VMM process");
        assert!(!open_here(&memory), "the memory file is still open");
    }

    /// The same through `try_wait`, which the restore and the clone run loop poll.
    #[tokio::test]
    async fn the_memory_mark_ends_when_try_wait_sees_the_exit() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let memory = memory_file(dir.path());
        let mut vm = manager_with_live_child(dir.path().join("api.sock"));
        vm.mark_memory_in_use(&memory).await.expect("mark");

        let_child_exit(&mut vm);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while vm.try_wait().expect("try_wait").is_none() {
            assert!(std::time::Instant::now() < deadline, "cat did not exit");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!marked(&memory), "the mark outlived the VMM process");
        assert!(!open_here(&memory), "the memory file is still open");
    }

    /// A snapshot load that Firecracker rejects ends with the restore killing the VMM, and
    /// the cache path then deletes the snapshot and cold-boots in the same process (#1068).
    /// The kill ends the mark and closes the file, so the deleted file does not stay open.
    #[tokio::test]
    async fn the_memory_mark_ends_when_the_vmm_is_killed() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let memory = memory_file(dir.path());
        let mut vm = manager_with_live_child(dir.path().join("api.sock"));
        vm.mark_memory_in_use(&memory).await.expect("mark");

        vm.kill().await.expect("kill");
        assert!(!marked(&memory), "the mark outlived the killed VMM");
        assert!(!open_here(&memory), "the memory file is still open");
    }

    /// Whether this process has a descriptor open on anything in `dir`.
    fn open_in(dir: &Path) -> bool {
        let dir = dir.canonicalize().expect("canonical directory");
        std::fs::read_dir("/proc/self/fd")
            .expect("list this process's descriptors")
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target.starts_with(&dir)))
    }

    /// The memory file's read-ahead ends with the VMM, as the mark does: a load Firecracker
    /// rejects ends in this kill, and the cache path then deletes the snapshot and cold-boots
    /// in the same process. RED BEFORE THE FIX (Codex on #2532, src/uffd/file_warmup.rs:182):
    /// the reader was detached and kept its lock, open, for the life of the process.
    #[tokio::test]
    async fn the_read_ahead_ends_when_the_vmm_is_killed() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let memory = memory_file(dir.path());
        let locks = dir.path().join("locks");
        std::fs::create_dir(&locks).expect("lock directory");
        let mut vm = manager_with_live_child(dir.path().join("api.sock"));
        vm.mark_memory_in_use(&memory).await.expect("mark");
        vm.read_memory_ahead(&memory, &locks);
        let guard = std::time::Instant::now() + Duration::from_secs(120);
        while !open_in(&locks) {
            assert!(
                std::time::Instant::now() < guard,
                "the read-ahead never took its lock"
            );
            tokio::task::yield_now().await;
        }

        vm.kill().await.expect("kill");
        assert!(
            !open_in(&locks),
            "the read-ahead's lock outlived the killed VMM"
        );
        assert!(!open_here(&memory), "the memory file is still open");
    }

    /// A relaunch starts another VMM process, which maps no snapshot: it does not inherit
    /// the mark of the one before it, whether or not the start succeeds.
    #[tokio::test]
    async fn a_relaunch_does_not_inherit_the_memory_mark() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let memory = memory_file(dir.path());
        let fake_fc = dir.path().join("fake-firecracker.sh");
        std::fs::write(&fake_fc, "#!/bin/sh\nexit 2\n").expect("write fake firecracker");
        std::fs::set_permissions(&fake_fc, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake firecracker");
        let mut vm = manager_with_live_child(dir.path().join("api.sock"));
        vm.mark_memory_in_use(&memory).await.expect("mark");
        let mut previous = vm.process.take().expect("the live child");

        let _ = vm.start(&fake_fc, None, None).await;
        assert!(!marked(&memory), "the relaunched VMM inherited the mark");
        assert!(!open_here(&memory), "the memory file is still open");
        previous.kill().await.expect("stop the previous child");
    }

    /// A manager with no VMM process has nothing to give the mark a lifetime.
    #[tokio::test]
    async fn a_memory_mark_needs_a_running_vmm() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let memory = memory_file(dir.path());
        let mut vm = VmManager::new(
            "mark-test".to_string(),
            dir.path().join("api.sock"),
            None,
            crate::confine::Decision::for_test(None),
        );
        vm.mark_memory_in_use(&memory)
            .await
            .expect_err("a mark without a VMM process");
        assert!(!marked(&memory));
        assert!(!open_here(&memory));
    }

    /// fc-agent's FATAL and WARNING lines say why a guest is about to shut itself down or what
    /// it skipped. A caller that runs fcvm with RUST_LOG=fcvm=info kept none of them while they
    /// were logged under the console's `firecracker` target, so a failed restore showed only the
    /// host's side (#1080). They are logged once, at WARN under fcvm::guest; fc-agent's other
    /// lines stay at INFO under the console's target.
    #[test]
    fn fc_agent_fatal_and_warning_lines_reach_a_log_filtered_to_fcvm() {
        use crate::utils::log_capture::logged;
        let fatal =
            "[fc-agent] FATAL: restore-completion ACK failed closed (epoch=e phase=notify-host)";
        let warning = "[fc-agent] WARNING: failed to set clock: EPERM";
        let ordinary = "[fc-agent] remounting 1 NFS share(s) after restore";
        for filter in ["warn", "fcvm=info"] {
            let log = logged(filter, || {
                super::log_firecracker_line(fatal, false);
                super::log_firecracker_line(warning, false);
                super::log_firecracker_line(ordinary, false);
            });
            assert_eq!(
                log.matches("FATAL: restore-completion").count(),
                1,
                "{filter}: {log:?}"
            );
            assert_eq!(
                log.matches("WARNING: failed to set clock").count(),
                1,
                "{filter}: {log:?}"
            );
            // fc-agent's other lines are INFO under fcvm::console, below the default filter.
            if filter == "warn" {
                assert!(!log.contains("remounting"), "{filter}: {log:?}");
            }
        }
        let console_target = logged("firecracker=trace", || {
            super::log_firecracker_line(fatal, false);
            super::log_firecracker_line(ordinary, false);
        });
        assert!(!console_target.contains("FATAL"), "{console_target:?}");
    }

    /// (An alias: `a_decision_is_made_only_here` reads every source file for the type's
    /// name followed by a brace.)
    type Confined = crate::confine::Decision;

    fn confined_enforce() -> Confined {
        crate::confine::Decision::for_test(Some(crate::confine::Confinement {
            landlock_abi: crate::confine::LANDLOCK_ABI_FLOOR,
            layers: vec![
                crate::confine::Layer::Process,
                crate::confine::Layer::Seccomp,
            ],
            core_limit: crate::confine::core_limit_for(crate::confine::core_hard_limit()),
            seccomp: Some(crate::confine::SeccompMode::Enforce),
        }))
    }

    /// A temporary directory only its owner can write. `tempfile` makes one with the
    /// umask's mode, which is group-writable under a umask of 002, and a filter in such a
    /// directory is refused.
    fn store_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    /// An executable stand-in for Firecracker at `dir/firecracker` running `script`. The
    /// launch first asks the binary for its version (`firecracker_takes_numa_window`); the
    /// stand-in answers that with nothing, and runs `script` only when launched as the VMM.
    fn stand_in(dir: &Path, script: &str) -> PathBuf {
        let path = dir.join("firecracker");
        std::fs::write(
            &path,
            format!("#!/bin/sh\n[ \"$1\" = --version ] && exit 0\n{script}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// `filter` under the enforce filter's name beside `firecracker`, with a record of
    /// `recorded`'s digest when given.
    fn install_filter(firecracker: &Path, filter: &[u8], recorded: Option<&[u8]>) {
        let path = crate::confine::filter_path(firecracker, crate::confine::SeccompMode::Enforce);
        crate::confine::write_store_file(&path, filter).unwrap();
        if let Some(recorded) = recorded {
            crate::confine::write_store_file(
                &crate::confine::filter_digest_path(&path),
                crate::confine::filter_bytes_digest(recorded).as_bytes(),
            )
            .unwrap();
        }
    }

    /// A confined launch whose filter is not the one `fcvm setup` recorded is refused
    /// before the previous log is cleared, the old socket is removed or anything is
    /// spawned: a missing filter, a file that only has the filter's name, and a file whose
    /// record is of other bytes. So is a confined decision that names no seccomp mode.
    #[tokio::test]
    async fn a_confined_launch_refuses_a_filter_setup_did_not_record() {
        let dir = store_dir();
        let ran = dir.path().join("ran");
        let firecracker = stand_in(dir.path(), &format!("touch '{}'\nexit 2", ran.display()));
        let log = dir.path().join("firecracker.log");
        let socket = dir.path().join("api.sock");
        let refusal = |decision: crate::confine::Decision| {
            let (log, socket, firecracker) = (log.clone(), socket.clone(), firecracker.clone());
            async move {
                std::fs::write(&log, "kept").unwrap();
                std::fs::write(&socket, "previous").unwrap();
                let mut vm = VmManager::new(
                    "confined".to_string(),
                    socket.clone(),
                    Some(log.clone()),
                    decision,
                );
                let error = format!(
                    "{:#}",
                    vm.start(&firecracker, None, None).await.unwrap_err()
                );
                assert_eq!(std::fs::read_to_string(&log).unwrap(), "kept", "{error}");
                assert_eq!(
                    std::fs::read_to_string(&socket).unwrap(),
                    "previous",
                    "{error}"
                );
                error
            }
        };

        let missing = refusal(confined_enforce()).await;
        assert!(
            missing.contains("the confined seccomp filter is unusable"),
            "{missing}"
        );
        install_filter(&firecracker, b"three empty programs", None);
        let unrecorded = refusal(confined_enforce()).await;
        assert!(
            unrecorded.contains("the digest fcvm setup records"),
            "{unrecorded}"
        );
        install_filter(
            &firecracker,
            b"three empty programs",
            Some(b"the compiled filter"),
        );
        let replaced = refusal(confined_enforce()).await;
        assert!(
            replaced.contains("is not the one setup compiled"),
            "{replaced}"
        );

        // With a filter that would pass: a decision that names no seccomp mode.
        install_filter(
            &firecracker,
            b"the compiled filter",
            Some(b"the compiled filter"),
        );
        let modeless = refusal(crate::confine::Decision::for_test(Some(
            crate::confine::Confinement {
                landlock_abi: crate::confine::LANDLOCK_ABI_FLOOR,
                layers: vec![crate::confine::Layer::Process],
                core_limit: 1,
                seccomp: None,
            },
        )))
        .await;
        assert!(modeless.contains("names no seccomp mode"), "{modeless}");
        assert!(!ran.exists(), "a refused launch ran the VMM");
    }

    /// A rootless namespace holder for a confined stand-in to enter.
    async fn holder() -> (tokio::process::Child, u32) {
        crate::commands::common::spawn_namespace_holder()
            .await
            .expect("spawning the namespace holder")
    }

    async fn drop_holder(mut holder: tokio::process::Child, pid: u32) {
        let _ = holder.start_kill();
        let _ = holder.wait().await;
        crate::companion::forget(pid);
        crate::network::netns_agent::forget(pid);
    }

    /// What the VMM is handed is the verified bytes in a descriptor it inherits, not the
    /// store path: the stand-in reads its `--seccomp-filter` argument after the file in the
    /// store was replaced, and gets what the launch verified. It also gets the confined
    /// environment.
    #[tokio::test(flavor = "current_thread")]
    async fn a_confined_launch_hands_the_vmm_the_bytes_it_verified() {
        let dir = store_dir();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let go = dir.path().join("go");
        // Waits for the test to replace the stored filter, then reads its argument.
        let firecracker = stand_in(
            dir.path(),
            &format!(
                "printf '%s\\n' \"$@\" > '{out}/argv'\n\
                 printf '%s %s\\n' \"$MALLOC_ARENA_MAX\" \"$TZ\" > '{out}/env'\n\
                 : > '{out}/started'\n\
                 n=0; while [ ! -e '{go}' ] && [ $n -lt 500 ]; do sleep 0.01; n=$((n+1)); done\n\
                 while [ $# -gt 0 ]; do\n\
                 if [ \"$1\" = --seccomp-filter ]; then cat \"$2\" > '{out}/filter'; fi\n\
                 shift\n\
                 done\n\
                 exit 2",
                out = out.display(),
                go = go.display()
            ),
        );
        install_filter(
            &firecracker,
            b"the compiled filter",
            Some(b"the compiled filter"),
        );
        let (holder_child, holder_pid) = holder().await;
        let mut vm = VmManager::new(
            "confined".to_string(),
            dir.path().join("api.sock"),
            Some(dir.path().join("firecracker.log")),
            confined_enforce(),
        );
        vm.set_user_namespace_path(format!("/proc/{holder_pid}/ns/user").into());
        let replace = {
            let (out, go, firecracker) = (out.clone(), go.clone(), firecracker.clone());
            tokio::task::spawn_blocking(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !out.join("started").exists() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                install_filter(
                    &firecracker,
                    b"three empty programs",
                    Some(b"three empty programs"),
                );
                std::fs::write(&go, "").unwrap();
            })
        };
        let started = vm.start(&firecracker, None, None).await;
        replace.await.unwrap();
        drop_holder(holder_child, holder_pid).await;
        assert!(started.is_err(), "the stand-in exits, so the start fails");

        let argv = std::fs::read_to_string(out.join("argv")).unwrap_or_else(|e| {
            panic!("the stand-in did not run ({e}): {:#}", started.unwrap_err())
        });
        let argv: Vec<&str> = argv.lines().collect();
        let at = argv.iter().position(|a| *a == "--seccomp-filter").unwrap();
        assert!(argv[at + 1].starts_with("/proc/self/fd/"), "{argv:?}");
        assert_eq!(
            std::fs::read(out.join("filter")).unwrap(),
            b"the compiled filter",
            "the VMM read other bytes than the launch verified"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("env")).unwrap(),
            "1 <UTC>0\n"
        );
    }

    const FAKE_VMM_ENV: &str = "FCVM_FAKE_VMM_CHILD";

    /// Put every thread of this process under one more seccomp filter that allows every
    /// syscall (and so under `no_new_privs`).
    fn allow_everything_on_every_thread() {
        let allow = [libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ALLOW,
        }];
        let program = libc::sock_fprog {
            len: 1,
            filter: allow.as_ptr().cast_mut(),
        };
        // SAFETY: prctl with integers, and seccomp with a program that outlives the call.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
            let rc = libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                libc::SECCOMP_FILTER_FLAG_TSYNC,
                &program as *const libc::sock_fprog,
            );
            assert_eq!(rc, 0, "seccomp: {}", std::io::Error::last_os_error());
        }
    }

    /// A process that answers on an API socket as a VMM would and runs no guest: under an
    /// allow-all seccomp filter on every thread (`filtered`) or under none (`unfiltered`).
    /// It is a test so that a stand-in script can exec this binary as the VMM; run any
    /// other way it returns.
    #[test]
    fn fake_vmm_child() {
        let Ok(spec) = std::env::var(FAKE_VMM_ENV) else {
            return;
        };
        let (mode, socket) = spec.split_once(' ').unwrap();
        if mode == "filtered" {
            allow_everything_on_every_thread();
        }
        let _listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(120));
    }

    /// A confined manager whose VMM is [`fake_vmm_child`] in `mode`, started.
    async fn confined_fake_vmm(dir: &Path, mode: &str, holder_pid: u32) -> VmManager {
        let dir = dir.join(mode);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.join("api.sock");
        let firecracker = stand_in(
            &dir,
            &format!(
                "{env}='{mode} {socket}' exec '{exe}' --exact firecracker::vm::tests::fake_vmm_child \
                 --nocapture --test-threads=1",
                env = FAKE_VMM_ENV,
                socket = socket.display(),
                exe = std::env::current_exe().unwrap().display()
            ),
        );
        install_filter(
            &firecracker,
            b"the compiled filter",
            Some(b"the compiled filter"),
        );
        let mut vm = VmManager::new(
            format!("fake-{mode}"),
            socket,
            Some(dir.join("firecracker.log")),
            confined_enforce(),
        );
        vm.set_user_namespace_path(format!("/proc/{holder_pid}/ns/user").into());
        vm.start(&firecracker, None, None)
            .await
            .unwrap_or_else(|e| panic!("starting the {mode} stand-in: {e:#}"));
        vm
    }

    /// Once the VM is built, a confined VMM with a thread under no seccomp filter is killed
    /// and the start fails naming the thread; one whose threads all run under a filter
    /// passes. Firecracker installs nothing for an empty program and says nothing, so this
    /// is the only place such a start is caught.
    #[tokio::test(flavor = "current_thread")]
    async fn a_confined_vmm_with_an_unfiltered_thread_is_killed() {
        let dir = store_dir();
        let (holder_child, holder_pid) = holder().await;
        let checked = check_the_fake_vmms(dir.path(), holder_pid).await;
        drop_holder(holder_child, holder_pid).await;
        checked.assert_under(crate::confine::own_seccomp_filters().unwrap());

        // An unconfined VMM is not checked.
        let mut open = VmManager::new(
            "open".to_string(),
            dir.path().join("open.sock"),
            None,
            crate::confine::Decision::for_test(None),
        );
        open.verify_confined().await.unwrap();
    }

    /// What [`VmManager::verify_confined`] made of two stand-in VMMs: one that puts its
    /// threads under a filter of its own, and one that installs nothing.
    struct FakeVmmsChecked {
        filtered: Result<()>,
        filtered_still_runs: bool,
        unfiltered: Result<()>,
        unfiltered_pid: u32,
        unfiltered_killed: bool,
    }

    impl FakeVmmsChecked {
        /// The first passed and runs on; the second was refused, named with the `own`
        /// filters it inherited from this process and no more, and killed.
        fn assert_under(self, own: u32) {
            self.filtered.unwrap();
            assert!(
                self.filtered_still_runs,
                "a VMM that passed the check was killed"
            );
            let refused = format!("{:#}", self.unfiltered.unwrap_err());
            let state = if own == 0 { 0 } else { 2 };
            assert!(
                refused.contains("run without a seccomp filter of their own")
                    && refused.contains(&format!("Seccomp: {state}, Seccomp_filters: {own})"))
                    && refused.contains(&format!("fcvm itself runs under {own},"))
                    && refused.contains("the confined VMM was killed"),
                "{refused}"
            );
            assert!(
                self.unfiltered_killed,
                "the unfiltered VMM {} is still running",
                self.unfiltered_pid
            );
        }
    }

    async fn check_the_fake_vmms(dir: &Path, holder_pid: u32) -> FakeVmmsChecked {
        let mut filtered = confined_fake_vmm(dir, "filtered", holder_pid).await;
        let passed = filtered.verify_confined().await;
        let filtered_still_runs = filtered.pid().is_ok();
        let _ = filtered.kill().await;

        let mut unfiltered = confined_fake_vmm(dir, "unfiltered", holder_pid).await;
        let unfiltered_pid = unfiltered.pid().unwrap();
        let refused = unfiltered.verify_confined().await;
        let unfiltered_killed = unfiltered.pid().is_err()
            && !Path::new(&format!("/proc/{unfiltered_pid}/task")).exists();
        let _ = unfiltered.kill().await;
        FakeVmmsChecked {
            filtered: passed,
            filtered_still_runs,
            unfiltered: refused,
            unfiltered_pid,
            unfiltered_killed,
        }
    }

    const FILTERED_FCVM_ENV: &str = "FCVM_FILTERED_FCVM_CHILD";

    /// The child of [`a_vmm_with_only_the_filters_fcvm_runs_under_is_killed`]: this process
    /// puts itself under a filter that allows everything, as fcvm runs under a systemd
    /// unit's `SystemCallFilter=` or a container's default profile, and then checks the
    /// two stand-ins. Run any other way it has no parent to answer and returns.
    #[tokio::test(flavor = "current_thread")]
    async fn a_filtered_fcvm_child() {
        if std::env::var_os(FILTERED_FCVM_ENV).is_none() {
            return;
        }
        let dir = store_dir();
        // The holder first: its ID mapping uses setuid helpers, which no_new_privs stops.
        let (holder_child, holder_pid) = holder().await;
        allow_everything_on_every_thread();
        let own = crate::confine::own_seccomp_filters().unwrap();
        assert!(own >= 1, "this process runs under {own} filters");
        let checked = check_the_fake_vmms(dir.path(), holder_pid).await;
        drop_holder(holder_child, holder_pid).await;
        checked.assert_under(own);
        println!("CHECKED-UNDER-A-FILTER {own}");
    }

    /// Where fcvm itself runs under a seccomp filter, every child shows `Seccomp: 2` and
    /// fcvm's filter count without installing anything. Such a VMM is not confined: the
    /// check requires more filters than fcvm's own threads have, and kills it. (It passed
    /// when the check asked for filter mode and one filter.)
    #[test]
    fn a_vmm_with_only_the_filters_fcvm_runs_under_is_killed() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "firecracker::vm::tests::a_filtered_fcvm_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(FILTERED_FCVM_ENV, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("CHECKED-UNDER-A-FILTER "),
            "the child under a filter: {}\nstdout: {stdout}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Both ways a VM is built check the confined VMM's threads before the guest runs: a
    /// boot after InstanceStart, a restore between the snapshot load and the resume.
    #[test]
    fn a_confined_vmm_is_checked_after_the_vm_is_built_on_both_paths() {
        let check = concat!("verify", "_confined().await");
        let restore_check = concat!("check", "_confined().await");
        let boot = include_str!("../hypervisor/firecracker.rs");
        let body = &boot[boot.find("async fn boot(&mut self)").unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        let start = body.find("InstanceAction::InstanceStart").unwrap();
        assert!(
            body[start..].contains(check),
            "boot() does not check the confined VMM after InstanceStart: {body}"
        );

        let restore = include_str!("../commands/common.rs");
        let load = restore.find(".load_snapshot(SnapshotLoad {").unwrap();
        let checked = load
            + restore[load..]
                .find(restore_check)
                .expect("the restore checks the VMM");
        let resume = load
            + restore[load..]
                .find(".patch_vm_state(ApiVmState {")
                .expect("the restore resumes the VM");
        let drive = load
            + restore[load..]
                .find(".patch_drive(")
                .expect("the restore patches the root drive");
        assert!(
            checked < drive && drive < resume,
            "the restore patches the drive or resumes the guest before it checks the \
             confined VMM"
        );

        // In `snapshot run`: the filter preflight, then the restore (the launch, the load
        // and the check above), then the wait for the guest's acknowledgement. A start the
        // check kills fails inside the restore, so it has no acknowledgement to take back,
        // and whatever the command does once the guest has acknowledged comes after it.
        let run = include_str!("../commands/snapshot.rs");
        let run = &run[run.find("async fn cmd_snapshot_run_inner(").unwrap()..];
        let at = |what: &str| run.find(what).unwrap_or_else(|| panic!("no {what}"));
        let steps = [
            at("require_confined_filter(&decision, &runtime_config)"),
            at("super::common::restore_from_snapshot("),
            at("wait_for_restore_completion("),
        ];
        assert!(
            steps.windows(2).all(|pair| pair[0] < pair[1]),
            "the preflight, the restore and the wait for the acknowledgement are out of \
             order: {steps:?}"
        );
    }

    /// The report of a trapped syscall reads the end of the log off the runtime's workers:
    /// the awaiting reaps go through the blocking pool, and nothing reads the whole file.
    #[test]
    fn the_stop_report_reads_the_end_of_the_log_off_the_runtime() {
        let source = include_str!("vm.rs");
        let code = &source[..source.find(concat!("#[cfg", "(test)]\nmod tests")).unwrap()];
        let report = &code[code
            .find("async fn report_confinement_stop(&self)")
            .unwrap()..];
        let report = &report[..report.find("\n    }\n").unwrap()];
        assert!(
            report.contains("spawn_blocking") && report.contains("last_trapped_syscall"),
            "{report}"
        );
        assert!(
            !code.contains(concat!("read_to", "_string(path)")),
            "something reads a whole log into memory"
        );
    }

    /// The first connection to the API socket makes the API thread call `accept4`, which the
    /// policy of this test does not list ([`trap_stops_the_vmm_and_is_reported`]).
    #[cfg(feature = "integration-fast")]
    #[tokio::test(flavor = "current_thread")]
    async fn a_trapped_syscall_stops_the_vmm_and_is_reported() {
        trap_stops_the_vmm_and_is_reported("accept4", libc::SYS_accept4, None).await;
    }

    /// The same for a syscall that is trapped in the middle of a log line. Firecracker logs
    /// errors only, so its first line is the API thread's, for a request whose body has the
    /// wrong type. glibc looks for a time zone file at the first line, with `openat`, and holds
    /// its time zone lock meanwhile. A handler that logged through the logger waited for that
    /// lock on the thread that held it: the VMM stayed and nothing was reported.
    #[cfg(feature = "integration-fast")]
    #[tokio::test(flavor = "current_thread")]
    async fn a_syscall_trapped_in_a_log_line_stops_the_vmm_and_is_reported() {
        let body = r#"{"vcpu_count": "x"}"#;
        let request = format!(
            "PUT /machine-config HTTP/1.1\r\nHost: localhost\r\nContent-Type: \
             application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        trap_stops_the_vmm_and_is_reported("openat", libc::SYS_openat, Some(&request)).await;
    }

    /// Trap, exit and report, end to end with the real Firecracker: a copy of the default
    /// build runs under the confined policy less `syscall` for its API thread, compiled by
    /// the store's `seccompiler-bin` and installed with its digest, so the launch verifies
    /// it and hands it over as it does the real one. When the API thread makes the syscall,
    /// at the first connection or, with `request`, when it logs the error of that request,
    /// the kernel traps it, Firecracker's handler logs the syscall and exits, and the reap
    /// reports the thread and the syscall at ERROR.
    /// Needs `fcvm setup` (the Firecracker of the policy's commit and its compiler).
    #[cfg(feature = "integration-fast")]
    async fn trap_stops_the_vmm_and_is_reported(
        syscall: &str,
        number: libc::c_long,
        request: Option<&str>,
    ) {
        use crate::confine::{SeccompMode, TrappedSyscall};
        let profile = crate::setup::get_kernel_profile("default")
            .unwrap()
            .expect("the default kernel profile");
        let store = crate::setup::get_configured_firecracker_for_profile(&profile, "default")
            .await
            .unwrap()
            .expect("the default profile's Firecracker");
        let dir = store_dir();
        let firecracker = dir.path().join("firecracker-copy");
        std::fs::copy(&store, &firecracker).unwrap();

        let mut policy: serde_json::Value =
            serde_json::from_str(&crate::confine::seccomp_policy(SeccompMode::Enforce)).unwrap();
        let api = policy["api"]["filter"].as_array_mut().unwrap();
        let before = api.len();
        api.retain(|rule| rule["syscall"] != syscall);
        assert!(api.len() < before, "the api class does not list {syscall}");
        let policy_path = dir.path().join("policy.json");
        std::fs::write(&policy_path, policy.to_string()).unwrap();
        let compiled = dir.path().join("compiled.bpf");
        let status = std::process::Command::new(crate::confine::seccompiler_path(&store))
            .arg("--input-file")
            .arg(&policy_path)
            .args(["--target-arch", crate::confine::SECCOMP_ARCH])
            .arg("--output-file")
            .arg(&compiled)
            .status()
            .expect("running the store's seccompiler-bin");
        assert!(status.success(), "seccompiler-bin: {status}");
        let filter = std::fs::read(&compiled).unwrap();
        install_filter(&firecracker, &filter, Some(&filter));

        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let subscriber = {
            let captured = captured.clone();
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || Capture(captured.clone()))
                .finish()
        };
        let _logging = tracing::subscriber::set_default(subscriber);

        let (holder_child, holder_pid) = holder().await;
        let log = dir.path().join("firecracker.log");
        let mut vm = VmManager::new(
            "trapped".to_string(),
            dir.path().join("api.sock"),
            Some(log.clone()),
            confined_enforce(),
        );
        vm.set_user_namespace_path(format!("/proc/{holder_pid}/ns/user").into());
        if request.is_some() {
            vm.firecracker_log_level = Some("Error".to_string());
        }
        // Without a request, the launch's own probe of the API socket is the connection that
        // traps, so the start may see the socket answer first or the process exit first.
        let started = vm.start(&firecracker, None, None).await;
        // Open until the VMM is gone: Firecracker drops a request whose client has closed.
        let mut client = None;
        if let Some(request) = request {
            use tokio::io::AsyncWriteExt as _;
            started.as_ref().expect("nothing traps before the request");
            let mut stream = tokio::net::UnixStream::connect(dir.path().join("api.sock"))
                .await
                .expect("connecting to the API socket");
            stream.write_all(request.as_bytes()).await.unwrap();
            client = Some(stream);
        }
        let status = match &started {
            Ok(()) => Some(
                tokio::time::timeout(std::time::Duration::from_secs(30), vm.wait())
                    .await
                    .expect("the trapped VMM did not exit")
                    .unwrap(),
            ),
            Err(_) => None,
        };
        drop(client);
        vm.reap().await;
        drop_holder(holder_child, holder_pid).await;

        let firecracker_log = std::fs::read_to_string(&log).unwrap_or_default();
        let trapped = crate::confine::last_trapped_syscall(&log);
        assert_eq!(
            trapped,
            Some(TrappedSyscall {
                thread: "fc_api".into(),
                number: number as u64,
            }),
            "start: {started:?}; Firecracker's log: {firecracker_log}"
        );
        if let Some(status) = status {
            assert!(!status.success(), "the trapped VMM exited with {status}");
        }
        let reported = String::from_utf8_lossy(&captured.lock().unwrap()).into_owned();
        let expected = format!(
            "Firecracker was stopped by its confinement policy: its fc_api thread made syscall {number}"
        );
        assert_eq!(
            reported.matches(&expected).count(),
            1,
            "the reap reports the trap once, at ERROR: {reported}"
        );
        assert!(
            reported
                .lines()
                .any(|line| line.contains("ERROR") && line.contains(&expected)),
            "{reported}"
        );
    }
}
