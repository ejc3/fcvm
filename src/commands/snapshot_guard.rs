//! The source guard of a snapshot create (#1936, #1939).
//!
//! A create changes its source VM. A memory snapshot's `--prepare-snapshot-network` closes
//! the guest's gate, freezes the payload cgroup and holds the console, and then the VMM is
//! paused. A disk-only snapshot freezes the guest's filesystems (`fsfreeze`) across the
//! reflink. The create undoes these on its own return paths, which a process that is killed
//! never reaches, and nothing else knows the source was paused or frozen: its own fcvm keeps
//! reporting it healthy.
//!
//! So a create whose source must keep running spawns a guard process before its first
//! change (`fcvm snapshot source-guard`, an exec of this binary). The guard inherits three
//! descriptors:
//!
//! - its end of a socket pair, on which the create reports how far it got ([`PREPARE`],
//!   [`PAUSE`], or for a disk-only create [`FREEZE`]) and finally that it reopened the
//!   source itself ([`DONE`]);
//! - a pidfd of the create process, which the kernel makes readable when that process is
//!   gone, whoever still holds the other end of the socket pair (a child of the create in
//!   the window between its fork and its exec);
//! - the create's per-VM snapshot lock, the same open file description, so the flock stays
//!   held from the create's death until the guard has finished: no other create, and no
//!   balloon change, can pause or snapshot the VM in between.
//!
//! When the create stops without [`DONE`] (its process died, or its future was dropped and
//! closed the socket), the guard resumes the VMM if the create had asked to pause it, then
//! reopens the guest with the create's own reopen (`reopen_source_network` in common.rs):
//! the resume one-shot with the token the VM's state holds for this create's boundary,
//! asked until the gate opens or `SOURCE_REOPEN_BOUND` has passed, with the VM's state
//! recording the gate closed until it opens. A source still gated then is left running
//! and recorded, as a live create leaves it. A disk-only create that stops after [`FREEZE`]
//! is undone by thawing the guest's filesystems (`thaw_guest_filesystems_command` in
//! common.rs, over exec), and nothing else. The guard logs one line. A prepare of this
//! create that reaches the guest after that reopen is refused there (fc-agent's
//! `PrepareCancelled`), so a create killed after it sent the prepare leaves no gate behind
//! the guard. The guard runs in its own session so a signal to the create's process group
//! does not reach it, and it has no parent-death signal: it has to outlive the create. It
//! exits on [`DONE`], at once when the create changed nothing, or after the undo, whose
//! every step has a timeout.
//!
//! A `--gpu-warm` create hands the guard its GPU steps too ([`GPU_PARKED`],
//! [`GPU_DETACHING`], [`GPU_ATTACHED`], [`GPU_UNPARKED`], and [`REOPENED`] once the core's
//! own reopen has run while the GPUs are still out). The undo then resumes and reopens as
//! above, attaches each device still detached (`PUT /device-passthrough/{id}`, the devices
//! read from the VM's state) and runs `fc-agent --gpu-unpark` only when every attach
//! succeeded, as `gpu::recover_gpus` does for a live create. One guard serves the whole
//! create: it is spawned before the park and lent to `create_snapshot_core`, because two
//! guards holding the same per-VM lock have nothing that orders them. A create killed while
//! its park exec is still running in the guest is not covered: the park has not been
//! reported, so the guard does not unpark.

use anyhow::{Context, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{debug, error, warn};

use crate::cli::{Hypervisor, SnapshotSourceGuardArgs};

/// Guard to create: the guard has checked its descriptors and watches.
const READY: u8 = b'R';
/// Guard to create, after [`DONE`]: the guard has closed its copy of the per-VM lock.
const RELEASED: u8 = b'K';
/// Create to guard: the guest boundary's prepare is about to run.
pub(crate) const PREPARE: u8 = b'P';
/// Create to guard: the VMM pause is about to be asked for.
pub(crate) const PAUSE: u8 = b'V';
/// Create to guard: a disk-only create is about to freeze the guest's filesystems.
pub(crate) const FREEZE: u8 = b'F';
/// Create to guard: the create ran its own reopen of the source; stand down.
const DONE: u8 = b'D';
/// Create to guard: the create's own reopen of the guest and VMM has run (a lent guard's
/// core sends this instead of [`DONE`], because the GPUs are still out).
const REOPENED: u8 = b'O';
/// Create to guard: `fc-agent --gpu-park` is about to run in the guest. Sent before the
/// exec, because a create killed while it runs leaves a guest that may be half parked or
/// parked, and the guest's `--gpu-unpark` undoes either (it waits for the dying park, then
/// undoes the park's journal or its record).
pub(crate) const GPU_PARKING: u8 = b'g';
/// Create to guard: `fc-agent --gpu-park` has succeeded in the guest.
pub(crate) const GPU_PARKED: u8 = b'G';
/// Create to guard: `fc-agent --gpu-unpark` has succeeded in the guest.
pub(crate) const GPU_UNPARKED: u8 = b'U';
/// Create to guard, `GPU_DETACHING | index`: device `index` of the VM's GPU list is about
/// to be detached from the VMM. Sent before the call, because the VMM carries a request
/// out whether or not its client is still there.
pub(crate) const GPU_DETACHING: u8 = 0x80;
/// Create to guard, `GPU_ATTACHED | index`: device `index` is attached to the VMM again.
pub(crate) const GPU_ATTACHED: u8 = 0xC0;
/// The most GPUs one guard tracks (the index shares a byte with its tag).
pub(crate) const MAX_GUARDED_GPUS: usize = 64;

/// How long a create waits for a guard told [`DONE`] to answer [`RELEASED`] before killing
/// it. The guard is an exec of this binary that loads its config before it reads anything,
/// so a create shorter than that start waits here for it.
const STAND_DOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the guard waits for the guest's reopen: the create's own bound on asking
/// (`SOURCE_REOPEN_BOUND`), whose every try is cut off at what is left of it, and a margin
/// for the last try's teardown. An exec whose command never finishes would otherwise wait
/// for ever, and the guard holds the per-VM snapshot lock until it exits.
const GUEST_REOPEN_TIMEOUT: Duration =
    Duration::from_secs(super::common::SOURCE_REOPEN_BOUND.as_secs() + 30);

/// How far a create got with its source, as the guard knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Phase {
    /// Nothing changed yet.
    Untouched,
    /// The guest's filesystems may be frozen (a disk-only create, which never prepares
    /// or pauses).
    Frozen,
    /// The guest's gate may be closed and its payload frozen.
    Prepared,
    /// The VMM may be paused as well.
    Paused,
    /// The create's own reopen of the guest and VMM has run; only GPU steps remain.
    Reopened,
}

/// The GPU steps a `--gpu-warm` create has taken and not yet undone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GpuState {
    /// The guest's GPUs are parked and not yet unparked.
    pub parked: bool,
    /// Bit `i`: device `i` may be detached from the VMM.
    pub detached: u64,
}

/// What the guard does once it knows the create's fate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The create reopened its source itself.
    StandDown,
    /// The create stopped at this phase without reopening the source.
    Undo(Phase, GpuState),
}

/// The bytes a create has sent, folded into what the guard must do if it stops now.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Progress {
    phase: Phase,
    gpu: GpuState,
    done: bool,
}

impl Progress {
    pub(crate) fn new() -> Self {
        Self {
            phase: Phase::Untouched,
            gpu: GpuState::default(),
            done: false,
        }
    }

    /// Fold one byte from the create. Returns true once the create has said [`DONE`].
    pub(crate) fn apply(&mut self, byte: u8) -> bool {
        match byte {
            DONE => self.done = true,
            PREPARE if !self.done => self.phase = self.phase.max(Phase::Prepared),
            PAUSE if !self.done => self.phase = self.phase.max(Phase::Paused),
            FREEZE if !self.done => self.phase = self.phase.max(Phase::Frozen),
            REOPENED if !self.done => self.phase = self.phase.max(Phase::Reopened),
            GPU_PARKING | GPU_PARKED if !self.done => self.gpu.parked = true,
            GPU_UNPARKED if !self.done => self.gpu.parked = false,
            b if b & 0xC0 == GPU_DETACHING && !self.done => {
                self.gpu.detached |= 1 << (b & 0x3F);
            }
            b if b & 0xC0 == GPU_ATTACHED && !self.done => {
                self.gpu.detached &= !(1 << (b & 0x3F));
            }
            PREPARE | PAUSE | FREEZE | REOPENED | GPU_PARKING | GPU_PARKED | GPU_UNPARKED => {}
            b if b & 0x80 != 0 => {}
            other => warn!(
                byte = other,
                "source guard ignored an unknown byte from its create"
            ),
        }
        self.done
    }

    /// The verdict when the create has stopped (or said [`DONE`]).
    pub(crate) fn verdict(&self) -> Verdict {
        if self.done {
            Verdict::StandDown
        } else {
            Verdict::Undo(self.phase, self.gpu)
        }
    }
}

/// The VM a guard watches over.
pub(crate) struct GuardTarget<'a> {
    pub hypervisor: Hypervisor,
    pub api_socket: &'a Path,
    /// None for a guest that runs no fc-agent.
    pub vsock_socket: Option<&'a Path>,
    pub vm_id: &'a str,
    pub snapshot: &'a str,
    pub resume_timeout: Duration,
    /// A disk-only or `--gpu-warm` create's token: the guard's thaw writes the freeze cancel
    /// mark it names, and its `--gpu-unpark` cancels a park of that create not yet begun.
    pub create_token: Option<&'a str>,
}

/// The create's handle on its guard. Dropping it without [`SourceGuard::disarm`] closes
/// the socket pair, which the guard takes as a create that stopped.
pub struct SourceGuard {
    link: std::sync::Arc<tokio::sync::Mutex<GuardLink>>,
    /// A handle lent to `create_snapshot_core`: its [`SourceGuard::disarm`] tells the guard
    /// [`REOPENED`], not [`DONE`], and the owner stands the guard down after the GPUs are
    /// back.
    lent: bool,
}

struct GuardLink {
    channel: tokio::net::UnixStream,
    child: tokio::process::Child,
}

impl SourceGuard {
    /// Spawn the guard. `vm_lock` is the per-VM snapshot lock the caller holds.
    pub(crate) fn spawn(target: &GuardTarget<'_>, vm_lock: &std::fs::File) -> Result<Self> {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair()
            .context("creating the source guard's socket pair")?;
        let pidfd = own_pidfd().context("opening a pidfd of this snapshot create")?;
        let inherited: [RawFd; 3] = [theirs.as_raw_fd(), pidfd.as_raw_fd(), vm_lock.as_raw_fd()];

        // /proc/self/exe is the image this process runs, even if the file was replaced.
        let mut command = tokio::process::Command::new("/proc/self/exe");
        command
            .args(["snapshot", "source-guard", "--channel-fd"])
            .arg(inherited[0].to_string())
            .arg("--pidfd")
            .arg(inherited[1].to_string())
            .arg("--lock-fd")
            .arg(inherited[2].to_string())
            .args(["--vm-id", target.vm_id, "--snapshot", target.snapshot])
            .arg("--hypervisor")
            .arg(match target.hypervisor {
                Hypervisor::Firecracker => "firecracker",
                Hypervisor::CloudHypervisor => "cloud-hypervisor",
            })
            .arg("--api-socket")
            .arg(target.api_socket)
            .arg("--resume-timeout-secs")
            .arg(target.resume_timeout.as_secs().max(1).to_string());
        if let Some(vsock) = target.vsock_socket {
            command.arg("--vsock-socket").arg(vsock);
        }
        if let Some(token) = target.create_token {
            command.arg("--create-token").arg(token);
        }
        command
            // The create's failpoints are the create's: a hold armed for it must not hold
            // the guard too.
            .env_remove("FCVM_FAILPOINT")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit());
        // SAFETY: fcntl(2) and setsid(2) are async-signal-safe and touch only the child.
        // Every descriptor this process opens is close-on-exec; the child clears that flag
        // on exactly the three it is handed. setsid puts it in a session of its own, so a
        // signal to the create's process group (a terminal's Ctrl-C, a harness's killpg)
        // does not reach it. No parent-death signal is set: it must outlive the create.
        unsafe {
            command.pre_exec(move || {
                for fd in inherited {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command
            .spawn()
            .context("spawning the snapshot source guard")?;
        // The guard has its copies; this process keeps only its own end.
        drop(theirs);
        drop(pidfd);
        ours.set_nonblocking(true)
            .context("setting the source guard's socket non-blocking")?;
        let channel = tokio::net::UnixStream::from_std(ours)
            .context("registering the source guard's socket")?;
        Ok(Self {
            link: std::sync::Arc::new(tokio::sync::Mutex::new(GuardLink { channel, child })),
            lent: false,
        })
    }

    /// A handle on this guard for the memory snapshot's core, which then reports its own
    /// reopen as [`REOPENED`] and leaves the stand-down to the caller.
    pub(crate) fn lend(&self) -> Self {
        Self {
            link: self.link.clone(),
            lent: true,
        }
    }

    /// Tell the guard the prepare is next. Nothing waits for the guard to start: it holds
    /// its descriptors from the fork, and what is written here stays in the socket for it to
    /// read, also after this process is gone. [`SourceGuard::disarm`] checks that it started.
    pub(crate) async fn arm(&self) -> Result<()> {
        self.mark(PREPARE)
            .await
            .context("telling the snapshot source guard the prepare is next")
    }

    /// Tell the guard how far the create has got.
    pub(crate) async fn mark(&self, phase: u8) -> Result<()> {
        self.link
            .lock()
            .await
            .channel
            .write_all(&[phase])
            .await
            .context("writing to the snapshot source guard")
    }

    /// The create has run its own reopen of the source (whatever its result): tell the
    /// guard to stand down and wait until it has closed its copy of the per-VM lock, so it
    /// holds the lock no longer than the create does. The guard's exit is not waited for.
    ///
    /// Fails closed: a guard that never reported ready (it could not start, or rejected its
    /// descriptors) did not guard this create, and the create fails.
    pub(crate) async fn disarm(self) -> Result<()> {
        if self.lent {
            return self.mark(REOPENED).await;
        }
        let mut link = self.link.lock().await;
        let link = &mut *link;
        let sent = link.channel.write_all(&[DONE]).await;
        let mut seen = Vec::new();
        let answer = tokio::time::timeout(STAND_DOWN_TIMEOUT, async {
            let mut byte = [0u8; 1];
            loop {
                match link.channel.read(&mut byte).await {
                    Ok(0) | Err(_) => return false,
                    Ok(_) if byte[0] == RELEASED => return true,
                    Ok(_) => seen.push(byte[0]),
                }
            }
        })
        .await;
        let ready = seen.contains(&READY);
        match answer {
            Ok(true) if ready => {
                debug!("snapshot source guard stood down");
                Ok(())
            }
            Ok(_) => {
                let status = link.child.try_wait().ok().flatten();
                let error = anyhow::anyhow!(
                    "the snapshot source guard did not guard this create (ready: {ready}, \
                     stand-down sent: {}, exit status {status:?})",
                    sent.is_ok()
                );
                error!(error = %error, "snapshot source guard");
                Err(error)
            }
            Err(_) => {
                let _ = link.child.kill().await;
                let error = anyhow::anyhow!(
                    "the snapshot source guard did not stand down within {}s; killed it",
                    STAND_DOWN_TIMEOUT.as_secs()
                );
                error!(error = %error, "snapshot source guard");
                Err(error)
            }
        }
    }
}

/// A pidfd of this process.
fn own_pidfd() -> std::io::Result<OwnedFd> {
    // SAFETY: pidfd_open(2) with no flags returns a new close-on-exec descriptor or -1.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(raw as RawFd) })
}

/// Take ownership of an inherited descriptor after checking it is open and of the
/// expected file type, and make it close-on-exec again.
fn inherited_fd(fd: RawFd, what: &str, file_type: Option<libc::mode_t>) -> Result<OwnedFd> {
    anyhow::ensure!(
        fd > 2,
        "{what} descriptor {fd} is not an inherited descriptor"
    );
    // SAFETY: fcntl on a descriptor number only reads this process's table.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("{what} descriptor {fd}"));
    }
    if let Some(expected) = file_type {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat writes the struct on success.
        if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("{what} descriptor {fd}"));
        }
        // SAFETY: fstat succeeded.
        let mode = unsafe { stat.assume_init() }.st_mode;
        anyhow::ensure!(
            mode & libc::S_IFMT == expected,
            "{what} descriptor {fd} is not of the expected file type"
        );
    }
    // SAFETY: the descriptor is open, and the create handed it to this process alone.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `fcvm snapshot source-guard`: watch one create and undo its changes if it stops.
pub async fn cmd_snapshot_source_guard(args: SnapshotSourceGuardArgs) -> Result<()> {
    // Executed as /proc/self/exe, so its name would be "exe" in ps and /proc/<pid>/comm.
    // SAFETY: PR_SET_NAME reads a NUL-terminated string of at most 16 bytes.
    unsafe { libc::prctl(libc::PR_SET_NAME, c"fcvm-src-guard".as_ptr()) };
    let channel = inherited_fd(args.channel_fd, "channel", Some(libc::S_IFSOCK))?;
    let pidfd = inherited_fd(args.pidfd, "pidfd", None)?;
    // Held, never read, until the create stands this guard down or the undo is finished: the
    // create's per-VM snapshot lock.
    let vm_lock = inherited_fd(args.lock_fd, "lock", Some(libc::S_IFREG))?;
    // SAFETY: pidfd_send_signal(2) with signal 0 checks the descriptor is a pidfd.
    let probe = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            0,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if probe < 0 {
        let error = std::io::Error::last_os_error();
        anyhow::ensure!(
            error.raw_os_error() == Some(libc::ESRCH),
            "pidfd descriptor {}: {error}",
            args.pidfd
        );
    }
    let mut channel = std::os::unix::net::UnixStream::from(channel);
    // A create that is already gone cannot read this, and what it sent before it went is
    // still in the socket: the watch reads it either way.
    if let Err(error) = std::io::Write::write_all(&mut channel, &[READY]) {
        debug!(error = %error, "the snapshot create is gone before its guard was ready");
    }
    channel
        .set_nonblocking(true)
        .context("setting the channel non-blocking")?;

    let (verdict, mut channel) = tokio::task::spawn_blocking(move || {
        let verdict = watch(&mut channel, &pidfd);
        (verdict, channel)
    })
    .await
    .context("the source guard's watch")?;
    match verdict? {
        Verdict::StandDown => {
            // The create waits for this answer, not for this process's exit.
            drop(vm_lock);
            let _ = channel.set_nonblocking(false);
            let _ = std::io::Write::write_all(&mut channel, &[RELEASED]);
            Ok(())
        }
        Verdict::Undo(Phase::Untouched, gpu) if gpu == GpuState::default() => Ok(()),
        Verdict::Undo(phase, gpu) => {
            let total = Duration::from_secs(args.resume_timeout_secs)
                + GUEST_REOPEN_TIMEOUT
                + STAND_DOWN_TIMEOUT;
            bounded_undo(&args, phase, gpu, GUEST_REOPEN_TIMEOUT, total).await;
            // An exec abandoned by the timeout keeps a blocking thread, which the runtime's
            // shutdown would wait for. Exit now: that also releases the per-VM lock.
            std::process::exit(0);
        }
    }
}

/// Block until the create says [`DONE`] or stops: its end of the channel closes, or its
/// process is gone. Everything the create sent is read before its death is acted on.
fn watch(channel: &mut std::os::unix::net::UnixStream, pidfd: &OwnedFd) -> Result<Verdict> {
    use std::io::Read;
    let mut progress = Progress::new();
    let mut creator_gone = false;
    loop {
        let mut buffer = [0u8; 16];
        loop {
            match channel.read(&mut buffer) {
                Ok(0) => return Ok(progress.verdict()),
                Ok(n) => {
                    for &byte in &buffer[..n] {
                        if progress.apply(byte) {
                            return Ok(progress.verdict());
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                // A broken channel is a create that is gone.
                Err(_) => return Ok(progress.verdict()),
            }
        }
        if creator_gone {
            return Ok(progress.verdict());
        }
        let mut fds = [
            libc::pollfd {
                fd: channel.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: pidfd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: poll(2) on two valid descriptors this function borrows.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("polling the create");
        }
        creator_gone = fds[1].revents != 0;
    }
}

/// [`undo`] with a deadline over all of it: a client timeout bounds a response's head and
/// not its body, and the guard holds the per-VM lock until it exits.
async fn bounded_undo(
    args: &SnapshotSourceGuardArgs,
    phase: Phase,
    gpu: GpuState,
    guest_timeout: Duration,
    total: Duration,
) {
    if tokio::time::timeout(total, undo(args, phase, gpu, guest_timeout))
        .await
        .is_err()
    {
        warn!(vm_id = %args.vm_id, snapshot = %args.snapshot, ?phase,
            "gave up undoing a dead snapshot create's changes after {}s", total.as_secs());
    }
}

/// The calls an undo makes on the VMM and the guest, so the order of an undo can be tested
/// against a fake of them.
#[allow(async_fn_in_trait)]
pub(crate) trait UndoSteps: crate::gpu::GpuRecoverySteps {
    /// The vsock epoch and the VMM resume; a one-line outcome.
    async fn resume_vmm(&mut self, vm_id: &str, snapshot: &str) -> String;
    /// The create's own reopen of the guest; a one-line outcome.
    async fn reopen_guest(&mut self, vm_id: &str, paused: bool) -> String;
}

/// The VMM and the guest of one source, over their sockets.
struct SocketSteps<'a> {
    args: &'a SnapshotSourceGuardArgs,
    guest_timeout: Duration,
}

impl UndoSteps for SocketSteps<'_> {
    async fn resume_vmm(&mut self, vm_id: &str, snapshot: &str) -> String {
        let args = self.args;
        super::common::record_vsock_reset_for_snapshot(vm_id, snapshot).await;
        let timeout = Duration::from_secs(args.resume_timeout_secs);
        let resumed = match args.hypervisor {
            Hypervisor::Firecracker => {
                match crate::firecracker::FirecrackerClient::new(args.api_socket.clone()) {
                    Ok(client) => {
                        client
                            .with_timeout(timeout)
                            .patch_vm_state(crate::firecracker::api::VmState {
                                state: "Resumed".to_string(),
                            })
                            .await
                    }
                    Err(error) => Err(error),
                }
            }
            Hypervisor::CloudHypervisor => {
                crate::hypervisor::cloud_hypervisor::api::ChClient::new(args.api_socket.clone())
                    .with_timeout(timeout)
                    .resume_vm()
                    .await
            }
        };
        outcome(resumed)
    }

    async fn reopen_guest(&mut self, vm_id: &str, paused: bool) -> String {
        match &self.args.vsock_socket {
            Some(vsock) => match tokio::time::timeout(
                self.guest_timeout,
                super::common::reopen_source_network(vsock, vm_id, paused),
            )
            .await
            {
                Ok(result) => outcome(result.map(|_agent_restarted| ())),
                Err(_) => format!("no answer within {}s", self.guest_timeout.as_secs_f64()),
            },
            None => "no fc-agent".to_string(),
        }
    }
}

impl crate::gpu::GpuRecoverySteps for SocketSteps<'_> {
    async fn attach(&mut self, device: &crate::firecracker::api::DevicePassthrough) -> Result<()> {
        let client = crate::firecracker::FirecrackerClient::new(self.args.api_socket.clone())?
            .with_timeout(self.guest_timeout);
        client.attach_passthrough(device).await
    }

    async fn unpark(&mut self) -> Result<()> {
        let vsock = self
            .args
            .vsock_socket
            .as_deref()
            .context("no fc-agent to unpark the GPUs")?;
        let mut unpark = vec!["--gpu-unpark"];
        unpark.extend(self.args.create_token.as_deref());
        tokio::time::timeout(
            self.guest_timeout,
            super::common::run_fc_agent_one_shot(vsock, &self.args.vm_id, &unpark),
        )
        .await
        .map_err(|_| anyhow::anyhow!("no answer within {}s", self.guest_timeout.as_secs_f64()))?
    }
}

/// The devices of a `--gpu-warm` create that may still be detached, in index order, read
/// from the VM's state (the create numbers them with `DevicePassthrough::for_gpus` too).
async fn detached_devices(
    vm_id: &str,
    detached: u64,
) -> Result<Vec<crate::firecracker::api::DevicePassthrough>> {
    let state = crate::state::StateManager::new(crate::paths::state_dir())
        .load_state(vm_id)
        .await
        .with_context(|| format!("reading the state of {vm_id} for its GPUs"))?;
    let all = crate::firecracker::api::DevicePassthrough::for_gpus(&state.config.gpus)
        .unwrap_or_default();
    anyhow::ensure!(
        all.len() <= MAX_GUARDED_GPUS
            && (detached == 0 || 64 - detached.leading_zeros() as usize <= all.len()),
        "the create reported a GPU the VM's state does not list"
    );
    Ok(all
        .into_iter()
        .enumerate()
        .filter(|(i, _)| detached & (1u64 << i) != 0)
        .map(|(_, device)| device)
        .collect())
}

/// Reopen the source the way a create that finishes does: the vsock epoch and the VMM
/// resume if the create asked for a pause, then the create's own reopen of the guest, with
/// the host's clock after a pause. Then, for a `--gpu-warm` create, the GPUs.
async fn undo(
    args: &SnapshotSourceGuardArgs,
    phase: Phase,
    gpu: GpuState,
    guest_timeout: Duration,
) {
    let vm_id = args.vm_id.as_str();
    let snapshot = args.snapshot.as_str();
    // An owner process that died took its VMM with it: nothing is left to reopen.
    if let Err(error) = tokio::net::UnixStream::connect(&args.api_socket).await {
        warn!(vm_id, snapshot, ?phase, error = %error,
            "a snapshot create stopped before reopening its source, whose VMM is gone; nothing to undo");
        return;
    }
    if phase == Phase::Frozen {
        let guest = match &args.vsock_socket {
            Some(vsock) => {
                thaw_guest(vsock, vm_id, args.create_token.as_deref(), guest_timeout).await
            }
            None => "no fc-agent".to_string(),
        };
        warn!(vm_id, snapshot, ?phase, guest_thaw = %guest,
            "thawed the filesystems of a disk-only snapshot create's source; the create stopped before thawing them");
        return;
    }
    let devices = if gpu.parked || gpu.detached != 0 {
        Some(detached_devices(vm_id, gpu.detached).await)
    } else {
        None
    };
    let mut steps = SocketSteps {
        args,
        guest_timeout,
    };
    run_undo(&mut steps, vm_id, snapshot, phase, gpu, devices).await;
}

/// The order of an undo: resume the VMM, reopen the guest, then give back the GPUs. The
/// GPUs come last because an attach on a paused VMM, or an unpark in a guest whose gate is
/// still closed, is a second failure on top of the first.
async fn run_undo<S: UndoSteps>(
    steps: &mut S,
    vm_id: &str,
    snapshot: &str,
    phase: Phase,
    gpu: GpuState,
    devices: Option<Result<Vec<crate::firecracker::api::DevicePassthrough>>>,
) {
    let reopen_wanted = matches!(phase, Phase::Prepared | Phase::Paused);
    let vmm = if phase == Phase::Paused {
        steps.resume_vmm(vm_id, snapshot).await
    } else {
        "not paused".to_string()
    };
    let guest = if reopen_wanted {
        steps.reopen_guest(vm_id, phase == Phase::Paused).await
    } else {
        "not prepared".to_string()
    };
    let gpus = match devices {
        None => "none out".to_string(),
        Some(Err(error)) => format!("not recovered: {error:#}"),
        Some(Ok(devices)) if gpu.parked || !devices.is_empty() => {
            let refs: Vec<_> = devices.iter().collect();
            let failures = crate::gpu::recover_gpus(steps, &refs).await;
            if failures.is_empty() {
                format!("attached {} and unparked", devices.len())
            } else {
                failures.join("; ")
            }
        }
        Some(Ok(_)) => "none out".to_string(),
    };
    warn!(vm_id, snapshot, ?phase, vmm_resume = %vmm, guest_reopen = %guest, gpus = %gpus,
        "undid the changes of a snapshot create that stopped before reopening its source");
}

/// Thaw the guest's filesystems the way the create's own failure paths do, within
/// `limit`: an exec whose command never finishes would otherwise hold the guard.
async fn thaw_guest(vsock: &Path, vm_id: &str, token: Option<&str>, limit: Duration) -> String {
    let thaw = super::common::thaw_guest_filesystems_command(token);
    match tokio::time::timeout(
        limit,
        super::exec::run_exec_in_vm_captured_within(vsock, &thaw, false, vm_id, Some(limit)),
    )
    .await
    {
        Ok(Ok(out)) if out.exit_code == 0 => "ok".to_string(),
        Ok(Ok(out)) => format!("exit {}: {}", out.exit_code, out.stderr.trim()),
        Ok(Err(error)) => format!("{error:#}"),
        Err(_) => format!("no answer within {}s", limit.as_secs_f64()),
    }
}

fn outcome(result: Result<()>) -> String {
    match result {
        Ok(()) => "ok".to_string(),
        Err(error) => format!("{error:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(bytes: &[u8]) -> Verdict {
        let mut progress = Progress::new();
        for &byte in bytes {
            if progress.apply(byte) {
                break;
            }
        }
        progress.verdict()
    }

    /// What a guard does with each prefix of what a create sends.
    #[test]
    fn a_stopped_create_is_undone_to_the_phase_it_reached() {
        assert_eq!(
            verdict(b""),
            Verdict::Undo(Phase::Untouched, GpuState::default())
        );
        assert_eq!(
            verdict(&[PREPARE]),
            Verdict::Undo(Phase::Prepared, GpuState::default())
        );
        assert_eq!(
            verdict(&[PREPARE, PAUSE]),
            Verdict::Undo(Phase::Paused, GpuState::default())
        );
        assert_eq!(verdict(&[PREPARE, PAUSE, DONE]), Verdict::StandDown);
        assert_eq!(verdict(&[PREPARE, DONE]), Verdict::StandDown);
        assert_eq!(verdict(&[DONE]), Verdict::StandDown);
        // Nothing after DONE re-arms it.
        assert_eq!(verdict(&[PREPARE, DONE, PAUSE]), Verdict::StandDown);
        // A disk-only create.
        assert_eq!(
            verdict(&[FREEZE]),
            Verdict::Undo(Phase::Frozen, GpuState::default())
        );
        assert_eq!(verdict(&[FREEZE, DONE]), Verdict::StandDown);
        assert_eq!(verdict(&[DONE, FREEZE]), Verdict::StandDown);
    }

    /// The guard reads what the create sent before it acts on the create's death, so a
    /// create killed right after DONE is not undone, and one killed after PAUSE is.
    #[test]
    fn the_guard_reads_the_channel_before_acting_on_a_dead_create() {
        for (sent, expected) in [
            (vec![PREPARE, PAUSE, DONE], Verdict::StandDown),
            (
                vec![PREPARE, PAUSE],
                Verdict::Undo(Phase::Paused, GpuState::default()),
            ),
            (
                vec![FREEZE],
                Verdict::Undo(Phase::Frozen, GpuState::default()),
            ),
        ] {
            let (mut create, mut guard) = std::os::unix::net::UnixStream::pair().unwrap();
            std::io::Write::write_all(&mut create, &sent).unwrap();
            // A pidfd that is already readable: a child that has exited.
            let child = std::process::Command::new("true").spawn().unwrap();
            let pid = child.id();
            let mut child = child;
            // SAFETY: pidfd_open with no flags, before the child is reaped.
            let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
            assert!(raw >= 0, "{}", std::io::Error::last_os_error());
            // SAFETY: a fresh descriptor.
            let pidfd = unsafe { OwnedFd::from_raw_fd(raw as RawFd) };
            child.wait().unwrap();
            // The create's end stays open: only the pidfd says it is gone.
            guard.set_nonblocking(true).unwrap();
            assert_eq!(watch(&mut guard, &pidfd).unwrap(), expected);
            drop(create);
        }
    }

    /// A guest whose reopen is acknowledged and then never finishes does not keep the guard,
    /// and the per-VM lock it holds, for ever. The fake agent completes the exec handshake
    /// (CONNECT, request, ACK, GO) and then says nothing.
    #[test]
    fn a_guest_reopen_that_never_finishes_does_not_hold_the_guard() {
        use std::io::{BufRead, Write};
        let dir = tempfile::tempdir().unwrap();
        let api = dir.path().join("api.sock");
        let vsock = dir.path().join("vsock.sock");
        // Listening, never accepting: the guard's check that the VMM is still there connects.
        let _api = std::os::unix::net::UnixListener::bind(&api).unwrap();
        let agent = std::os::unix::net::UnixListener::bind(&vsock).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = agent.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap(); // CONNECT <port>
            writer.write_all(b"OK 1\n").unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap(); // the request
            writeln!(writer, "{}", exec_proto::HANDSHAKE_ACK).unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap(); // GO
            loop {
                std::thread::park();
            }
        });
        let args = SnapshotSourceGuardArgs {
            channel_fd: -1,
            pidfd: -1,
            lock_fd: -1,
            vm_id: "vm-guard-test-no-state".to_string(),
            snapshot: "guard-test".to_string(),
            hypervisor: Hypervisor::Firecracker,
            api_socket: api,
            vsock_socket: Some(vsock),
            resume_timeout_secs: 1,
            create_token: Some("tok".to_string()),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let finished = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(10),
                undo(
                    &args,
                    Phase::Prepared,
                    GpuState::default(),
                    Duration::from_millis(500),
                ),
            )
            .await
        });
        // The abandoned exec's blocking thread is still reading; do not wait for it.
        runtime.shutdown_background();
        assert!(
            finished.is_ok(),
            "the guard waited 10 s on a guest reopen that never finishes"
        );
    }

    /// A disk-only create that stopped after FREEZE is undone by thawing the guest's
    /// filesystems over exec: the guard sends the create's thaw command to the guest, not
    /// the container. The fake agent records the request and then says nothing, so this also
    /// pins that an unanswered thaw does not hold the guard.
    #[test]
    fn a_stopped_disk_only_create_has_its_guest_thawed() {
        use std::io::{BufRead, Write};
        let dir = tempfile::tempdir().unwrap();
        let api = dir.path().join("api.sock");
        let vsock = dir.path().join("vsock.sock");
        // Listening, never accepting: the guard's check that the VMM is still there connects,
        // and a resume asked of it would never be answered.
        let _api = std::os::unix::net::UnixListener::bind(&api).unwrap();
        let agent = std::os::unix::net::UnixListener::bind(&vsock).unwrap();
        let (sent, requests) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let (stream, _) = agent.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap(); // CONNECT <port>
            writer.write_all(b"OK 1\n").unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap(); // the request
            sent.send(line.clone()).unwrap();
            writeln!(writer, "{}", exec_proto::HANDSHAKE_ACK).unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap(); // GO
            loop {
                std::thread::park();
            }
        });
        let args = SnapshotSourceGuardArgs {
            channel_fd: -1,
            pidfd: -1,
            lock_fd: -1,
            vm_id: "vm-guard-test-no-state".to_string(),
            snapshot: "guard-test".to_string(),
            hypervisor: Hypervisor::Firecracker,
            api_socket: api,
            vsock_socket: Some(vsock),
            resume_timeout_secs: 1,
            create_token: Some("tok".to_string()),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let finished = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(10),
                undo(
                    &args,
                    Phase::Frozen,
                    GpuState::default(),
                    Duration::from_millis(500),
                ),
            )
            .await
        });
        runtime.shutdown_background();
        assert!(
            finished.is_ok(),
            "the guard waited 10 s on a guest thaw that never finishes"
        );
        let request = requests
            .recv_timeout(Duration::from_secs(1))
            .expect("the guard sent the guest no exec");
        let request: exec_proto::ExecRequest = serde_json::from_str(request.trim()).unwrap();
        assert_eq!(
            request.command,
            super::super::common::thaw_guest_filesystems_command(Some("tok"))
        );
        assert!(
            !request.in_container,
            "the thaw runs in the guest, not the container"
        );
    }

    /// A VMM that answers the resume's head and never sends its body does not keep the guard,
    /// and the per-VM lock it holds, for ever: the client's timeout covers only the head.
    #[test]
    fn a_vmm_resume_that_never_finishes_does_not_hold_the_guard() {
        use std::io::{BufRead, Write};
        let dir = tempfile::tempdir().unwrap();
        let api = dir.path().join("api.sock");
        let vmm = std::os::unix::net::UnixListener::bind(&api).unwrap();
        std::thread::spawn(move || {
            for stream in vmm.incoming() {
                let stream = stream.unwrap();
                std::thread::spawn(move || {
                    let mut writer = stream.try_clone().unwrap();
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    // The request's head; a connection that closes is the guard's check.
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        if line == "\r\n" {
                            break;
                        }
                    }
                    writer
                        .write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 64\r\n\r\n",
                        )
                        .unwrap();
                    loop {
                        std::thread::park();
                    }
                });
            }
        });
        let args = SnapshotSourceGuardArgs {
            channel_fd: -1,
            pidfd: -1,
            lock_fd: -1,
            vm_id: "vm-guard-test-no-state".to_string(),
            snapshot: "guard-test".to_string(),
            hypervisor: Hypervisor::CloudHypervisor,
            api_socket: api,
            vsock_socket: None,
            resume_timeout_secs: 1,
            create_token: Some("tok".to_string()),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let finished = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(10),
                bounded_undo(
                    &args,
                    Phase::Paused,
                    GpuState::default(),
                    Duration::from_millis(500),
                    Duration::from_secs(2),
                ),
            )
            .await
        });
        runtime.shutdown_background();
        assert!(
            finished.is_ok(),
            "the guard waited 10 s on a VMM resume whose body never came"
        );
    }

    /// Records every call of an undo and fails the ones named in `fail`.
    #[derive(Default)]
    struct FakeSource {
        log: Vec<String>,
        fail: Vec<&'static str>,
    }

    impl FakeSource {
        fn step(&mut self, name: String) -> Result<()> {
            let failed = self.fail.contains(&name.as_str());
            self.log.push(name.clone());
            if failed {
                anyhow::bail!("{name} failed");
            }
            Ok(())
        }
    }

    impl crate::gpu::GpuRecoverySteps for FakeSource {
        async fn attach(
            &mut self,
            device: &crate::firecracker::api::DevicePassthrough,
        ) -> Result<()> {
            self.step(format!("attach {}", device.id))
        }
        async fn unpark(&mut self) -> Result<()> {
            self.step("unpark".to_string())
        }
    }

    impl UndoSteps for FakeSource {
        async fn resume_vmm(&mut self, _vm_id: &str, _snapshot: &str) -> String {
            self.log.push("resume".to_string());
            "ok".to_string()
        }
        async fn reopen_guest(&mut self, _vm_id: &str, paused: bool) -> String {
            self.log.push(format!("reopen paused={paused}"));
            "ok".to_string()
        }
    }

    fn two_gpus() -> Vec<crate::firecracker::api::DevicePassthrough> {
        crate::firecracker::api::DevicePassthrough::for_gpus(&[
            "0000:01:00.0".to_string(),
            "0000:02:00.0".to_string(),
        ])
        .unwrap()
    }

    fn undo_of(bytes: &[u8], fail: Vec<&'static str>) -> Vec<String> {
        let mut progress = Progress::new();
        for &byte in bytes {
            progress.apply(byte);
        }
        let Verdict::Undo(phase, gpu) = progress.verdict() else {
            return vec!["stood down".to_string()];
        };
        let devices = (gpu.parked || gpu.detached != 0).then(|| {
            Ok(two_gpus()
                .into_iter()
                .enumerate()
                .filter(|(i, _)| gpu.detached & (1 << i) != 0)
                .map(|(_, d)| d)
                .collect())
        });
        let mut source = FakeSource {
            fail,
            ..Default::default()
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(run_undo(&mut source, "vm", "snap", phase, gpu, devices));
        source.log
    }

    /// RED WITHOUT GPU_PARKING: a create killed while `--gpu-park` runs in the guest has told
    /// the guard nothing else, and the guest may be parked or half parked, so the guard
    /// unparks it (the guest's unpark undoes whichever it finds).
    #[test]
    fn a_warm_create_killed_during_the_park_exec_unparks_the_guest() {
        assert_eq!(undo_of(&[GPU_PARKING], vec![]), ["unpark"]);
        assert_eq!(undo_of(&[GPU_PARKING, DONE], vec![]), ["stood down"]);
    }

    /// RED WITH THE GUARD UNDOING NOTHING OF THE GPU STEPS: a create killed while the VMM is
    /// paused with both GPUs detached has them attached again after the VMM resume and the
    /// guest reopen, and the guest unparked after the last attach.
    #[test]
    fn a_killed_warm_create_has_its_gpus_attached_and_unparked_after_the_resume() {
        let log = undo_of(
            &[GPU_PARKED, GPU_DETACHING, GPU_DETACHING | 1, PREPARE, PAUSE],
            vec![],
        );
        assert_eq!(
            log,
            [
                "resume",
                "reopen paused=true",
                "attach gpu0",
                "attach gpu1",
                "unpark"
            ]
        );
    }

    /// A GPU that cannot be attached again leaves the guest parked, as a live warm create
    /// does: the other GPU is still attached.
    #[test]
    fn a_gpu_that_cannot_be_attached_leaves_the_guest_parked() {
        let log = undo_of(
            &[GPU_PARKED, GPU_DETACHING, GPU_DETACHING | 1, PREPARE, PAUSE],
            vec!["attach gpu0"],
        );
        assert_eq!(
            log,
            ["resume", "reopen paused=true", "attach gpu0", "attach gpu1",]
        );
    }

    /// What the create already gave back is not given back again: a GPU it attached is
    /// not attached a second time, and a guest it unparked is not unparked a second time.
    #[test]
    fn a_warm_create_killed_in_its_recovery_undoes_only_what_is_left() {
        let after_core = [
            GPU_PARKED,
            GPU_DETACHING,
            GPU_DETACHING | 1,
            PREPARE,
            PAUSE,
            REOPENED,
        ];
        let mut sent = after_core.to_vec();
        sent.push(GPU_ATTACHED);
        assert_eq!(undo_of(&sent, vec![]), ["attach gpu1", "unpark"]);
        sent.push(GPU_ATTACHED | 1);
        assert_eq!(undo_of(&sent, vec![]), ["unpark"]);
        sent.push(GPU_UNPARKED);
        assert_eq!(undo_of(&sent, vec![]), Vec::<String>::new());
        // Killed after the park, before any detach: nothing to attach, the guest unparks.
        assert_eq!(undo_of(&[GPU_PARKED], vec![]), ["unpark"]);
        // A detach that failed was reported as attached.
        assert_eq!(
            undo_of(&[GPU_PARKED, GPU_DETACHING, GPU_ATTACHED], vec![]),
            ["unpark"]
        );
    }

    /// A create that stands the guard down, after its own recovery or not, leaves nothing
    /// for the guard to do on the GPU side.
    #[test]
    fn a_create_that_stands_the_guard_down_leaves_the_gpus_alone() {
        assert_eq!(
            undo_of(
                &[
                    GPU_PARKED,
                    GPU_DETACHING,
                    PREPARE,
                    PAUSE,
                    REOPENED,
                    GPU_ATTACHED,
                    GPU_UNPARKED,
                    DONE
                ],
                vec![]
            ),
            ["stood down"]
        );
        // Stood down before its recovery finished: DONE is the create's word.
        assert_eq!(
            undo_of(&[GPU_PARKED, GPU_DETACHING, REOPENED, DONE], vec![]),
            ["stood down"]
        );
        // And nothing GPU-side is added to a create that never parked.
        assert_eq!(
            undo_of(&[PREPARE, PAUSE], vec![]),
            ["resume", "reopen paused=true"]
        );
    }

    /// A VM state the guard cannot read gives it no devices to attach, and it must not
    /// unpark a guest whose GPUs it could not attach.
    #[test]
    fn an_unreadable_state_attaches_and_unparks_nothing() {
        let mut source = FakeSource::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let gpu = GpuState {
            parked: true,
            detached: 1,
        };
        runtime.block_on(run_undo(
            &mut source,
            "vm",
            "snap",
            Phase::Reopened,
            gpu,
            Some(Err(anyhow::anyhow!("no state"))),
        ));
        assert!(source.log.is_empty(), "{:?}", source.log);
    }

    /// The park tells the guard "parking" before the exec that parks, and does not start the
    /// exec when the guard cannot be told.
    #[test]
    fn the_park_tells_the_guard_before_the_exec_that_parks() {
        let source = include_str!("snapshot.rs");
        let body = &source[source.find("async fn park(&mut self)").unwrap()..];
        let tell = body.find("snapshot_guard::GPU_PARKING").unwrap();
        let exec = body.find("\"--gpu-park\"").unwrap();
        assert!(tell < exec);
        assert!(
            body[tell..exec].contains("?;"),
            "a failed tell must end the park"
        );
    }

    /// The warm path arms the guard before it parks the GPUs, lends that guard to the
    /// core instead of letting the core spawn a second one, and stands it down only after
    /// its recovery steps.
    #[test]
    fn the_warm_path_arms_one_guard_before_the_park_and_stands_it_down_last() {
        let source = include_str!("snapshot.rs");
        let body = &source[source.find("async fn cmd_snapshot_create(").unwrap()..];
        let spawn = body.find("snapshot_guard::SourceGuard::spawn(").unwrap();
        let warm = body
            .find("crate::gpu::warm_gpu_snapshot(&mut steps")
            .unwrap();
        let disarm = body[warm..].find("guard.disarm().await").unwrap() + warm;
        assert!(spawn < warm && warm < disarm);
        // A guard that did not stand down fails the create: the result is merged into the
        // warm result, never only logged.
        let after = &body[disarm..];
        let after = &after[..after.find("let warm = warm?;").unwrap()];
        assert!(
            after.contains("did not stand down") && !after.contains("warn!("),
            "the warm path must fail a create whose guard did not stand down"
        );
        // The snapshot is published by then, and Firecracker has reset its dirty bitmap:
        // the failure rides in the recovery failure, which is reported only after the
        // snapshot is recorded as the VM's diff parent, never in place of the snapshot.
        assert!(
            after.contains("(Ok(mut warm), Err(guard_error))") && after.contains("warm.recovery"),
            "a guard failure after a published snapshot must not discard the snapshot"
        );
        // The core is handed the guard through the steps, from a lend of it.
        assert!(source.contains("core(self.guard.as_ref().map(|guard| guard.lend()))"));
        // The park step is the first thing that touches the guest's GPUs.
        let gpu = include_str!("../gpu/mod.rs");
        let warm_fn = &gpu[gpu.find("pub async fn warm_gpu_snapshot").unwrap()..];
        assert!(warm_fn.find("steps.park()").unwrap() < warm_fn.find("steps.detach(").unwrap());
        // A lent guard reports the core's reopen, not DONE.
        let lent = include_str!("snapshot_guard.rs");
        assert!(lent.contains("self.mark(REOPENED).await"));
    }

    /// Creates the guard's socket pair and pidfd with close-on-exec, so no other child of
    /// the create keeps them across its exec, and clears the flag only in the guard's own
    /// pre_exec, on exactly the descriptors it is handed.
    #[test]
    fn only_the_guard_inherits_its_descriptors() {
        let source = include_str!("snapshot_guard.rs");
        let spawn = &source[source.find("pub(crate) fn spawn(").unwrap()..];
        let spawn = &spawn[..spawn.find("\n    }\n").unwrap()];
        assert!(
            spawn.contains("UnixStream::pair()"),
            "the pair is created close-on-exec"
        );
        assert!(spawn.contains("libc::fcntl(fd, libc::F_SETFD, 0)"));
        assert!(spawn.contains("for fd in inherited"));
        assert!(spawn.contains("libc::setsid()"));
        assert!(
            !spawn.contains("PR_SET_PDEATHSIG"),
            "the guard must outlive the create"
        );
        assert!(
            spawn.contains("vm_lock.as_raw_fd()"),
            "the guard holds the per-VM lock"
        );
    }
}
