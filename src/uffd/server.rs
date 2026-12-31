use anyhow::{anyhow, ensure, Context, Result};
use std::fs::File;
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use memmap2::MmapOptions;
use userfaultfd::{Event, FaultKind, ReadWrite, Uffd};
use vmm_sys_util::sock_ctrl_msg::ScmSocket;

use crate::uffd::handover::{self, HandOver, Holes};
use crate::uffd::holes::{HoleMap, MemfdHoles, MemfdRun, ResidentWindow};
use crate::uffd::prefetch;
use crate::uffd::stall;
use crate::uffd::warmup::{host_page_size, Warmer};
use crate::uffd::working_set::{PageSet, WorkingSetKey, WorkingSetPersistence, WorkingSetStore};

/// 2MiB — the only huge page size fcvm supports for guest memory.
const HUGE_PAGE_2M: usize = 2 * 1024 * 1024;

/// Env var overriding [`DEFAULT_MAX_CLONES_PER_SERVER`].
pub const MAX_CLONES_ENV: &str = "FCVM_UFFD_MAX_CLONES";

/// The largest per-server clone fan-out the test suite exercises
/// (`test_snapshot_clone_stress_100_*` restores 100 clones from ONE serve process). The
/// default cap must stay above it: a bound that refuses a configuration fcvm supports is a
/// bug, not a safety feature.
const EXERCISED_MAX_CLONES_PER_SERVER: usize = 100;

/// How many clones one server serves concurrently.
///
/// Every clone attached to a server shares that server's **failure domain** (one process,
/// one page source, one set of fds) and its **fairness domain** (one task each on the same
/// runtime). An unbounded server therefore has an unbounded blast radius: a single
/// fault-handler failure, OOM, or fd exhaustion takes out every clone attached to it.
///
/// This is a **backstop, not a ration**. It sits well clear of
/// [`EXERCISED_MAX_CLONES_PER_SERVER`] so it never fires in supported use — the first
/// version of this change shipped 64 and the 100-clone stress test caught it immediately,
/// which is exactly the failure mode a too-tight bound produces. Raise it with
/// `FCVM_UFFD_MAX_CLONES` and accept the wider blast radius, or run a second
/// `fcvm snapshot serve` and split the clones across two failure domains.
pub const DEFAULT_MAX_CLONES_PER_SERVER: usize = 256;

// Lowering the default back under the fan-out fcvm actually supports is a BUILD error, not a
// mystery stress-test failure two hours later. (Shipping 64 cost exactly that.)
const _: () = assert!(
    DEFAULT_MAX_CLONES_PER_SERVER > EXERCISED_MAX_CLONES_PER_SERVER,
    "the default UFFD clone cap must exceed the per-server fan-out the stress tests restore"
);

/// How many uffd events one handler drains before yielding to the runtime.
///
/// `drain_events` is a synchronous loop that owns its worker thread while it runs, and it
/// drains until the queue is EMPTY. A clone faulting hard enough to keep refilling its queue
/// would hold that thread indefinitely and starve every other clone on the server — one
/// clone's page-in storm becomes every clone's stall. Batching bounds one handler's
/// uninterrupted turn without building a scheduler: after each batch the handler yields and
/// the runtime picks whoever has waited longest.
///
/// A yield per 128 events is noise even at a million faults a second (replay, which once yielded
/// after every populate call, measured a few microseconds per yield) — while the clones waiting behind it are vCPUs stopped dead on a fault.
const MAX_EVENTS_PER_BATCH: usize = 128;

/// Events one read of the userfaultfd returns at most.
const READ_BATCH: usize = 64;

/// A fault whose source page is cached is copied on the handler only when the read that
/// returned it held at most this many events; from a larger read it goes to a fault worker
/// like any other, so a clone with many faulting vCPUs does not queue them all behind its
/// one handler. Measured by `fault routing` on one box: in a burst of 2000 one-vCPU clones
/// every read held at most 4 events (16.1 M of the 17.6 M handler copies came from reads of
/// one), and on a 32-vCPU guest faulting 6.5 M pages 97 percent of the handler copies came
/// from reads of 9 to 32 events.
const HANDLER_COPY_MAX_READ: usize = 4;

/// How long a connecting VMM has to complete the UFFD handshake.
pub(super) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a stopping server waits for its working-set writer. A publication writes one
/// bitmap of 32 KiB per GiB of guest memory (4 MiB for 128 GiB) and renames it into place;
/// the bound is for a filesystem that has stopped answering, which must not hold the server
/// past it.
const WORKING_SET_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the handler keeps retrying parked faults without sleeping, after a fault is parked
/// and after every REMOVE event it reads.
///
/// Reading a REMOVE event does not lower `mmap_changing`. The thread inside `madvise` lowers
/// it when it next runs, and nothing signals that, so the only way to see it is to retry. A
/// retry made right after the read comes too early. While a balloon inflates, the next REMOVE
/// has raised the flag again long before a [`PARKED_RETRY_DELAY`] sleep is over, so a loop
/// that retried only after a drain and after that sleep retried while the flag was up every
/// time. Measured through these loops on a 6.16 host, against back-to-back single-page
/// `madvise` calls: of 23 faults parked during replay, 17 waited over 250 ms and 6 reached
/// the 2 s bound, and the slowest of 200 served faults waited 226 to 908 ms.
///
/// During the burst the pause between two rounds is a yield (see [`ParkedRetryPause`]). The
/// loops keep draining between rounds, so other faults are served and the balloon's next
/// event is read without waiting for the burst to end.
const PARKED_RETRY_BURST: Duration = Duration::from_millis(2);

/// How long the handler sleeps between retries of parked faults once [`PARKED_RETRY_BURST`]
/// has run out. Retries are also attempted after every drain and between prefetch chunks.
const PARKED_RETRY_DELAY: Duration = Duration::from_millis(2);

/// How long a parked fault may stay refused with no REMOVE event read before the handler fails
/// closed. The wait counts from when the fault was parked or from the last REMOVE event read,
/// whichever is later ([`ParkedFaults::refused_without_progress`]).
///
/// The bound is there for a flag that stays up: a fault whose refusal nothing will clear
/// would hang its vCPU for good. Every REMOVE that is read lowers the flag as soon as the
/// thread inside `madvise` runs again, so a balloon whose events keep arriving is not that
/// case, even when no retry gets through. When that thread and the handler share a CPU none
/// can: the thread runs only while the handler is off the CPU, and between lowering the flag
/// and raising it for its next `madvise` it does not stop. Measured on a 32-core arm64 host
/// with both pinned to one CPU, against back-to-back single-page `madvise` calls: in 2 s the
/// handler made 3,428,087 retries and read 2,656 REMOVE events, none of the retries got
/// through, and the bound, counted from the park, then killed the clone. Such a fault
/// resolves when the balloon pauses or the scheduler moves one of the two threads.
const MAX_PARKED_WAIT: Duration = Duration::from_secs(2);

/// `sockaddr_un.sun_path` is a fixed 108-byte array on Linux; bind(2) fails with a bare
/// `EINVAL` when a path overflows it. Checked up front so the error names the real problem.
pub(super) const MAX_UNIX_SOCKET_PATH_LEN: usize = 107;

/// Resolve the per-server clone cap from an explicit [`MAX_CLONES_ENV`] value.
///
/// A malformed or zero value is an error, not a silent fallback: a server that quietly
/// ignores its configured bound is exactly the unbounded server the cap exists to prevent.
fn parse_max_clones(raw: Option<&str>) -> Result<usize> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_MAX_CLONES_PER_SERVER);
    };
    let parsed: usize = raw
        .trim()
        .parse()
        .with_context(|| format!("{MAX_CLONES_ENV}={raw:?} is not a non-negative integer"))?;
    anyhow::ensure!(
        parsed > 0,
        "{MAX_CLONES_ENV}=0 would refuse every clone; set it to at least 1"
    );
    Ok(parsed)
}

/// Resolve the per-server clone cap from the environment.
fn max_clones_per_server() -> Result<usize> {
    parse_max_clones(std::env::var(MAX_CLONES_ENV).ok().as_deref())
}

/// `SO_PEERPIDFD` (Linux 6.5+). Not exposed by the `libc` crate; value from
/// `asm-generic/socket.h`.
///
/// **Linux 6.5 is therefore the minimum host kernel for a UFFD restore**, and it is not
/// negotiable: this is the only way to obtain the connecting VMM's pidfd ATOMICALLY from
/// the accepted socket. A PID read separately can be recycled between the read and the
/// kill, landing a SIGKILL on a stranger, so fail-closed would not be safe without it.
/// [`require_peer_pidfd_support`] probes it at startup, so an older kernel fails loudly at
/// `snapshot serve` rather than at the first clone that needs stopping. File-backed
/// restores (`snapshot run --snapshot`) carry no such requirement.
const SO_PEERPIDFD: libc::c_int = 77;

/// Fetch a pidfd for the peer of a connected Unix socket, atomically (see [`PeerVmm`]).
fn peer_pidfd(sock: RawFd) -> Result<OwnedFd> {
    let mut raw: libc::c_int = -1;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: getsockopt into a `c_int` with its exact size; `sock` is a live socket fd.
    let rc = unsafe {
        libc::getsockopt(
            sock,
            libc::SOL_SOCKET,
            SO_PEERPIDFD,
            std::ptr::addr_of_mut!(raw).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("getsockopt(SO_PEERPIDFD)");
    }
    // SAFETY: the kernel just installed `raw` as a fresh, owned fd in this process.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// The PID a pidfd refers to, from `/proc/self/fdinfo/<fd>`. Log-only (see [`PeerVmm::pid`]).
fn pidfd_pid(pidfd: &OwnedFd) -> Result<u32> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd()))
        .context("reading pidfd fdinfo")?;
    info.lines()
        .find_map(|l| l.strip_prefix("Pid:")?.trim().parse().ok())
        .ok_or_else(|| anyhow!("pidfd fdinfo has no parsable Pid: line"))
}

/// Refuse to start unless this kernel can pin a socket peer atomically.
///
/// Checked ONCE, at server construction, so the unsupported-kernel case is a loud startup
/// error instead of a per-connection surprise on a server that is already serving clones.
/// Without `SO_PEERPIDFD` there is no race-free way to identify the VMM behind a connection,
/// and without that there is no way to guarantee it can be stopped — which is the entire
/// premise of this server (see [`PeerVmm`]).
fn require_peer_pidfd_support() -> Result<()> {
    let (a, _b) = std::os::unix::net::UnixStream::pair().context("probing SO_PEERPIDFD")?;
    peer_pidfd(a.as_raw_fd()).map(|_| ()).context(
        "this kernel cannot report a peer pidfd (SO_PEERPIDFD, Linux 6.5+), so the UFFD \
         memory server cannot guarantee it is able to stop a clone whose page faults it \
         fails to serve — refusing to start rather than serving memory it cannot fail \
         closed on",
    )
}

/// Last-resort stop for a peer we could not pin: SIGKILL the PID `SO_PEERCRED` reports.
///
/// Only reachable when [`peer_pidfd`] fails on a kernel that passed the startup probe, i.e.
/// file-descriptor exhaustion. `SO_PEERCRED` needs no fd, so it still works there. This is
/// the one place in the server that signals a bare PID; it is justified only because the
/// alternative can abandon an in-flight clone whose future memory faults will remain frozen.
pub(super) fn kill_unpinned_peer(stream: &UnixStream, vm_id: &str) {
    let Ok(cred) = stream.peer_cred() else {
        error!(
            target: "uffd",
            vm_id = %vm_id,
            "peer could be neither pinned nor identified — a VMM may now be running on \
             unserved memory and this server cannot stop it"
        );
        return;
    };
    let Some(pid) = cred.pid() else {
        error!(target: "uffd", vm_id = %vm_id, "peer credentials carry no PID; cannot stop the VMM");
        return;
    };
    let killed = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    );
    error!(
        target: "uffd",
        vm_id = %vm_id,
        peer_pid = pid,
        result = ?killed,
        "killed an UNPINNED peer VMM (could not obtain its pidfd)"
    );
}

/// The VMM process on the other end of one clone's UFFD connection, held as a **pidfd** so
/// signalling it can never land on a different process.
///
/// This is what makes the server fail CLOSED. A clone's guest memory exists only as long as
/// this server answers its faults, and if it stops the guest does not crash and does not read
/// zeroes — it FREEZES, permanently and silently.
///
/// Firecracker KEEPS its own reference to the userfaultfd for the VM's lifetime ("Save UFFD in
/// order to keep it open in the Firecracker process, as well." — firecracker
/// `src/vmm/src/lib.rs`). So this server's death is never the final `fput`:
/// `userfaultfd_release()` (fs/userfaultfd.c) does not run, `userfaultfd_release_all()`
/// (mm/userfaultfd.c) never strips `__VM_UFFD_FLAGS`, and faults never fall through to
/// anonymous zero-fill. They just wait. Verified on a live clone — serve and firecracker each
/// holding `userfaultfd_fds=1`, and 30s after SIGKILLing the server both vCPUs sat in
/// `wchan=handle_userfault` with no exit code, no signal and nothing in any log.
///
/// (Zero-fill IS what the kernel does once the LAST reference closes — measured at 0.07ms —
/// which is why this comment used to say "corrupt memory". That path is unreachable while
/// Firecracker holds its copy. A wedge is not milder: the clone holds its memory, loopback
/// port and disk indefinitely while looking alive.)
///
/// Either way there is no in-band way to tell that guest "your memory is gone". The only
/// honest response is to stop the VMM, and the only safe way to stop it is a handle that
/// refers to the process itself — `SO_PEERPIDFD` yields that pidfd atomically from the
/// accepted socket, and `pidfd_send_signal` delivers to that exact process even if the PID
/// has since been recycled.
#[derive(Debug)]
pub(super) struct PeerVmm {
    /// The peer's PID, read back from the pidfd itself — for logs and for the name of the file that
    /// [`write_map`] writes. Every decision uses the pidfd, so a PID that has since been recycled
    /// cannot misdirect anything.
    pid: u32,
    pub(super) pidfd: OwnedFd,
    /// The clone this VMM belongs to, once [`PeerVmm::bind_clone`] has found it. It is looked
    /// up while the VMM runs and never again: a record written later could find another VM of
    /// the same fcvm process, which would then report a failure it did not have.
    clone: Arc<std::sync::OnceLock<super::failure::BoundClone>>,
    /// Closed when the lookup of [`PeerVmm::bind_clone`] has ended, found or not. Unset before
    /// it began.
    lookup: std::sync::OnceLock<tokio::sync::watch::Receiver<()>>,
    /// Whether a failure was recorded already. One is enough, and after the kill the clone
    /// may be cleaning up.
    recorded: std::sync::atomic::AtomicBool,
}

/// A non-owning view that lets Tokio register [`PeerVmm::pidfd`] without duplicating it.
///
/// `AsyncFd` only needs `AsRawFd`, but this toolchain does not implement that trait for
/// `&OwnedFd`. The `PeerVmm` borrowed by the handler outlives this wrapper, so the raw fd
/// remains valid until `AsyncFd` is dropped.
pub(super) struct PidfdRef<'a>(&'a OwnedFd);

impl AsRawFd for PidfdRef<'_> {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Register an owned userfaultfd with tokio's reactor.
pub(super) fn register_uffd(uffd: Uffd) -> std::io::Result<AsyncFd<Uffd>> {
    // SAFETY: `Uffd` owns its descriptor, closes it only on drop, and returns the same one
    // from every `as_raw_fd`. Nothing replaces it through `AsyncFd::get_mut`.
    Ok(unsafe { AsyncFd::register(uffd) }?)
}

/// Register the peer VMM's pidfd with tokio's reactor without duplicating it.
pub(super) fn register_peer_pidfd(pidfd: &OwnedFd) -> std::io::Result<AsyncFd<PidfdRef<'_>>> {
    // SAFETY: `PidfdRef` borrows `pidfd`, so the descriptor stays open and unchanged for the
    // lifetime of the returned `AsyncFd`.
    Ok(unsafe { AsyncFd::register(PidfdRef(pidfd)) }?)
}

impl PeerVmm {
    /// Pin the process that opened `stream`, atomically.
    ///
    /// `SO_PEERPIDFD` hands back a **pidfd** for the peer that was recorded at connect time.
    /// The obvious-looking alternative — `SO_PEERCRED` for a PID, then `pidfd_open(pid)` — has
    /// a real window: if the peer exits and is reaped between the two calls and the kernel
    /// recycles its PID, the pidfd pins a STRANGER, and every later decision (including a
    /// SIGKILL) lands on that stranger. There is no amount of re-checking that closes the
    /// window, because the check itself is a second observation of the same racy number. So
    /// the identity is taken from the socket in one atomic step and never re-derived.
    pub(super) fn from_stream(stream: &UnixStream) -> Result<Self> {
        let pidfd = peer_pidfd(stream.as_raw_fd())
            .context("SO_PEERPIDFD on the accepted UFFD connection")?;
        // Read the PID back OUT of the pinned handle rather than from SO_PEERCRED, so even
        // the log line cannot name a different process than the one we hold.
        let pid = pidfd_pid(&pidfd).context("reading the peer pidfd's PID from fdinfo")?;
        Ok(Self::new(pid, pidfd))
    }

    /// Pin an already-known PID via `pidfd_open`. Test-only: production identity always comes
    /// from the socket ([`PeerVmm::from_stream`]), which has no PID-reuse window.
    #[cfg(test)]
    pub(super) fn from_pid(pid: u32) -> Result<Self> {
        // SAFETY: pidfd_open(2) with no flags; the returned fd is owned by us.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("pidfd_open on PID {pid}"));
        }
        // SAFETY: `raw` is a fresh, owned, valid file descriptor.
        let pidfd = unsafe { OwnedFd::from_raw_fd(raw as RawFd) };
        Ok(Self::new(pid, pidfd))
    }

    fn new(pid: u32, pidfd: OwnedFd) -> Self {
        Self {
            pid,
            pidfd,
            clone: Arc::default(),
            lookup: std::sync::OnceLock::new(),
            recorded: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether the process `pidfd` pins has not exited. Asked of the pidfd, so another process
    /// with the same PID is never taken for it. A pidfd is readable from the exit on; signal 0
    /// still succeeds then, until the process is reaped. A signal to this thread ends even a
    /// poll that does not wait, with no answer, so that poll is made again.
    fn still_runs(pidfd: &OwnedFd) -> bool {
        let mut poll = libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: poll(2) on one pollfd that outlives the call, without waiting.
            let ready = unsafe { libc::poll(&mut poll, 1, 0) };
            if ready >= 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                return ready == 0;
            }
        }
    }

    /// Look up the clone this VMM belongs to, for [`PeerVmm::record_failure`]. The state files
    /// are read on a blocking thread, so neither the page faults this runtime serves nor a kill
    /// waits for them; only a record of a failure waits, within its bound.
    fn bind_clone(&self, state_dir: std::path::PathBuf) -> tokio::task::JoinHandle<()> {
        let pid = self.pid;
        let pidfd = self.pidfd.try_clone();
        let clone = Arc::clone(&self.clone);
        let (looking, ended) = tokio::sync::watch::channel(());
        let _ = self.lookup.set(ended);
        tokio::task::spawn_blocking(move || {
            // Dropped last, after `clone` is set, whichever way this ends.
            let _looking = looking;
            let found = pidfd
                .context("duplicating the VMM's pidfd")
                .and_then(|pidfd| {
                    let found = tokio::runtime::Handle::current()
                        .block_on(super::failure::clone_of_vmm(pid, state_dir))?;
                    // A clone's state is there for as long as its VMM runs. So a VMM still alive
                    // after the lookup means its own state was there to be found, and that no PID
                    // was reused under the lookup.
                    anyhow::ensure!(
                        Self::still_runs(&pidfd),
                        "the VMM exited before its clone was found"
                    );
                    Ok(found)
                });
            match found {
                Ok(found) => {
                    let _ = clone.set(found);
                }
                Err(error) => warn!(
                    target: "uffd",
                    peer_pid = pid,
                    error = %format!("{error:#}"),
                    "could not find the clone of this VMM; a failure to serve it will not be \
                     recorded for it"
                ),
            }
        })
    }

    /// Write `reason` into the runtime directory of the clone this VMM belongs to, before the
    /// fail-closed kill, so that clone reports the kill as its memory server's even when its
    /// own power-off watchdog signalled the VMM too (#1007; see `uffd::failure`). Bounded and
    /// best effort: the kill that follows is the fail-closed contract, this only names it.
    /// The VMM may have exited by itself (#3137). Reads no VM state: without a clone bound by
    /// [`PeerVmm::bind_clone`] nothing is written. A clone can fail before its lookup has ended,
    /// so the record waits for that, within its bound.
    async fn record_failure(&self, reason: &str) {
        if self
            .recorded
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let bound_by = tokio::time::Instant::now() + RECORD_BOUND;
        if let Some(lookup) = self.lookup.get() {
            // Nothing is sent: this returns when the lookup drops its end, or at the bound.
            let _ = tokio::time::timeout_at(bound_by, lookup.clone().changed()).await;
        }
        let Some(clone) = self.clone.get() else {
            warn!(
                target: "uffd",
                peer_pid = self.pid,
                reason = %reason,
                "the clone of this VMM is not known; its failure is not recorded for it"
            );
            return;
        };
        let recorded = tokio::time::timeout_at(bound_by, async {
            // A blocking write on a thread of its own, so a filesystem that stops answering
            // cannot hold this task past the timeout and keep the kill below from running.
            let dir = clone.runtime_dir.clone();
            let reason = reason.to_string();
            tokio::task::spawn_blocking(move || super::failure::write_failure(&dir, &reason))
                .await
                .context("joining the failure write")?
        })
        .await;
        match recorded {
            Ok(Ok(path)) => info!(
                target: "uffd",
                peer_pid = self.pid,
                clone = %clone.vm_id,
                path = %path.display(),
                "recorded the fail-closed kill for the clone"
            ),
            Ok(Err(error)) => warn!(
                target: "uffd",
                peer_pid = self.pid,
                clone = %clone.vm_id,
                error = %format!("{error:#}"),
                "could not record the fail-closed kill for the clone; killing its VMM anyway"
            ),
            Err(_) => warn!(
                target: "uffd",
                peer_pid = self.pid,
                clone = %clone.vm_id,
                "recording the fail-closed kill for the clone took over 2 s; killing its VMM anyway"
            ),
        }
    }

    /// SIGKILL the VMM. Returns whether the signal was delivered.
    ///
    /// SIGKILL, not SIGTERM: a VMM whose memory this server can no longer serve must not get
    /// to run *any* more guest instructions. A graceful shutdown can wedge as soon as it
    /// touches an unserved page and would no longer provide a bounded terminal outcome.
    pub(super) fn kill_now(&self, reason: &str) -> bool {
        // SAFETY: pidfd_send_signal(2) on an owned pidfd; no siginfo override, no flags.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null_mut::<libc::siginfo_t>(),
                0,
            )
        };
        if rc == 0 {
            error!(
                target: "uffd",
                peer_pid = self.pid,
                reason = %reason,
                "KILLED the clone's VMM: its guest memory can no longer be served, and a \
                 surviving VMM would wedge permanently on future page faults. The clone is \
                 now dead and its `fcvm snapshot run` exits non-zero."
            );
            return true;
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            info!(
                target: "uffd",
                peer_pid = self.pid,
                reason = %reason,
                "clone's VMM had already exited; nothing to fail closed on"
            );
            return false;
        }
        error!(
            target: "uffd",
            peer_pid = self.pid,
            reason = %reason,
            error = %err,
            "COULD NOT kill the clone's VMM — it may still be running on unserved memory"
        );
        false
    }
}

/// Keeps an admitted clone fail-closed even if its async task unwinds or is cancelled.
///
/// The normal Result path disarms this only after [`serve_clone_fail_closed`] has either
/// completed cleanly or killed the peer for an error. Any other exit leaves it armed.
///
/// A refused clone's task holds one too ([`PeerTaskGuard::for_refusal`]), disarmed after its
/// own kill. A stopping server cancels those tasks, which is how their VMMs are killed
/// then, so that guard's drop says so instead of reporting an admitted clone's task.
struct PeerTaskGuard {
    peer: PeerVmm,
    vm_id: String,
    armed: bool,
    refusal: bool,
}

/// What a refusal's guard logs, and gives as the kill's reason, when its task is dropped
/// before the task's own kill.
const REFUSAL_TASK_CANCELLED: &str =
    "refused clone's task was cancelled before its kill (the server is stopping)";

impl PeerTaskGuard {
    fn new(peer: PeerVmm, vm_id: impl Into<String>) -> Self {
        Self {
            peer,
            vm_id: vm_id.into(),
            armed: true,
            refusal: false,
        }
    }

    /// The guard of a refused clone's task ([`Refusals::refuse`]).
    fn for_refusal(peer: PeerVmm, vm_id: impl Into<String>) -> Self {
        Self {
            peer,
            vm_id: vm_id.into(),
            armed: true,
            refusal: true,
        }
    }

    fn peer(&self) -> &PeerVmm {
        &self.peer
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PeerTaskGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self.refusal {
            warn!(
                target: "uffd",
                vm_id = %self.vm_id,
                peer_pid = self.peer.pid,
                "{REFUSAL_TASK_CANCELLED}; killing its VMM"
            );
            self.peer.kill_now(REFUSAL_TASK_CANCELLED);
            return;
        }
        error!(
            target: "uffd",
            vm_id = %self.vm_id,
            peer_pid = self.peer.pid,
            "admitted clone task ended without normal fail-closed completion; killing VMM"
        );
        self.peer
            .kill_now("admitted clone task unwound or was cancelled");
    }
}

/// Releases one admission slot on every task exit, including an unpolled cancellation.
struct SlotGuard(Arc<AtomicUsize>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How many refusals are recorded at once.
///
/// A record reads the refused clone's own state and is bounded at 2 s, and it runs on the
/// runtime that serves the admitted clones' page faults, so a burst of refusals takes turns
/// at it. A refusal waits its turn: at C=128 against a server at its cap the accept loop
/// hands refusals over faster than a record finishes, and a clone refused without a record
/// reports only a snapshot load that failed.
const REFUSAL_RECORDS: usize = 4;

/// How many refusals can be in flight, recording or waiting their turn. Each holds a parked
/// task, the refused VMM's pidfd and its connection. Past this many, a refused clone is
/// killed without a record.
const REFUSALS_IN_FLIGHT: usize = 256;

/// The bound on one record ([`PeerVmm::record_failure`]).
const RECORD_BOUND: Duration = Duration::from_secs(2);

/// How long a copy-mode server's refusal waits its turn to record; a minor-mode server's
/// waits [`REFUSAL_WAIT_MINOR`]. Its VMM, port and disk are held until its kill, so the wait
/// is bounded as the record is: a refused clone is killed within the server's wait and the
/// record's 2 s, also when every record ahead of it runs into that bound. After the wait it
/// is killed without a record. With `REFUSALS_IN_FLIGHT` waiting, every one of them gets its
/// turn while a record takes under 156 ms on average here (10 s x 4 / 256) and under 31 ms
/// on a minor-mode server (2 s x 4 / 256); one takes milliseconds.
const REFUSAL_WAIT: Duration = Duration::from_secs(10);

/// How long Firecracker waits for a minor-mode server's greeting before it answers the
/// snapshot load with an error (`UFFD_MINOR_BACKING_HANDSHAKE_TIMEOUT`, ejc3/firecracker
/// `src/vmm/src/persist.rs`). A refused clone gets no greeting.
const FIRECRACKER_MINOR_GREETING_TIMEOUT: Duration = Duration::from_secs(5);

/// [`REFUSAL_WAIT`] for a minor-mode server. A refused clone's Firecracker gives up on the
/// greeting after [`FIRECRACKER_MINOR_GREETING_TIMEOUT`] and answers the load, and the
/// clone then reports that answer: it finds no reason yet, and an answered load gets no
/// pointer to the serve log. So the wait and the record together end before that, and the
/// clone's load ends with the kill: after the record, or with no answer.
const REFUSAL_WAIT_MINOR: Duration = Duration::from_secs(2);

const _: () = assert!(
    REFUSAL_WAIT_MINOR.as_millis() + RECORD_BOUND.as_millis()
        < FIRECRACKER_MINOR_GREETING_TIMEOUT.as_millis(),
    "a minor-mode refusal must be recorded and killed before Firecracker answers the load"
);

type RecordFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

/// What a refusal does with its reason before the kill: outside tests,
/// [`PeerVmm::record_failure`].
type RecordRefusal = Arc<dyn for<'a> Fn(&'a PeerVmm, &'a str) -> RecordFuture<'a> + Send + Sync>;

fn record_for_the_clone<'a>(peer: &'a PeerVmm, reason: &'a str) -> RecordFuture<'a> {
    Box::pin(async move {
        // A refused clone is looked up in its turn, not when it connects: a burst of refusals
        // reads `REFUSAL_RECORDS` states at a time.
        let bound = async {
            let _ = peer.bind_clone(crate::paths::state_dir()).await;
            peer.record_failure(reason).await;
        };
        if tokio::time::timeout(RECORD_BOUND, bound).await.is_err() {
            warn!(
                target: "uffd",
                peer_pid = peer.pid,
                "recording the refusal took over 2 s; killing its VMM anyway"
            );
        }
    })
}

/// Clones refused at the concurrent-clone cap, on their way to being killed.
///
/// They are kept apart from the clones being served: a refusal is not a VM this server had,
/// so it is not counted in `active_vms` and its end is not logged as `VM disconnected` and
/// `VM exited`, which tests and the bench harness read as the end of a served clone.
struct Refusals {
    tasks: JoinSet<()>,
    records: Arc<tokio::sync::Semaphore>,
    in_flight: usize,
    wait: Duration,
    record: RecordRefusal,
}

impl Refusals {
    /// The refusals of a server whose clones restore through minor faults (`minor`) or
    /// through copies.
    fn new(minor: bool) -> Self {
        Self::with(
            REFUSAL_RECORDS,
            REFUSALS_IN_FLIGHT,
            if minor {
                REFUSAL_WAIT_MINOR
            } else {
                REFUSAL_WAIT
            },
            record_for_the_clone,
        )
    }

    fn with(
        records: usize,
        in_flight: usize,
        wait: Duration,
        record: impl for<'a> Fn(&'a PeerVmm, &'a str) -> RecordFuture<'a> + Send + Sync + 'static,
    ) -> Self {
        Self {
            tasks: JoinSet::new(),
            records: Arc::new(tokio::sync::Semaphore::new(records)),
            in_flight,
            wait,
            record: Arc::new(record),
        }
    }

    /// Refuse the clone whose VMM is `peer`, which means killing that VMM.
    ///
    /// The refusal gets a task of its own, so the accept loop goes on; the guard kills the
    /// VMM if that task is dropped before it does. The task waits its turn to record, writes
    /// `reason` where the clone reads it (`record_failure`), and then kills. `connection`
    /// stays open until the kill: closed earlier, the clone's load could fail before the
    /// reason is written.
    ///
    /// Two cases kill without a record, and the clone then reports a snapshot load that got
    /// no answer, with a pointer to this server's log
    /// (`restore_failure_with_its_memory_server`): a refusal that arrives with `in_flight`
    /// refusals already in flight (killed here and now), and one whose turn has not come
    /// after the server's wait (`wait`: [`REFUSAL_WAIT`], or [`REFUSAL_WAIT_MINOR`]).
    fn refuse<C: Send + 'static>(
        &mut self,
        peer: PeerVmm,
        vm_id: String,
        reason: String,
        connection: C,
    ) {
        // Reap what has finished, so the count below is of refusals still in flight.
        while let Some(result) = self.tasks.try_join_next() {
            if let Err(e) = result {
                error!(target: "uffd", error = %e, "refusal task panicked");
            }
        }
        if self.tasks.len() >= self.in_flight {
            warn!(
                target: "uffd",
                vm_id = %vm_id,
                peer_pid = peer.pid,
                in_flight = self.tasks.len(),
                "refused clone killed without a recorded reason: that many refusals are in \
                 flight already"
            );
            peer.kill_now(&reason);
            drop(connection);
            return;
        }
        // How many are in flight with this one: more than `REFUSAL_RECORDS` means some wait.
        info!(
            target: "uffd",
            vm_id = %vm_id,
            peer_pid = peer.pid,
            refusals_in_flight = self.tasks.len() + 1,
            "refused clone waits its turn to be recorded"
        );
        let records = Arc::clone(&self.records);
        let record = Arc::clone(&self.record);
        let wait = self.wait;
        let mut guard = PeerTaskGuard::for_refusal(peer, vm_id.clone());
        self.tasks.spawn(async move {
            match tokio::time::timeout(wait, records.acquire_owned()).await {
                // The slot is held until the record is written.
                Ok(Ok(_slot)) => {
                    failpoint::hit_async("uffd.refusal.pre_record").await;
                    (*record)(guard.peer(), &reason).await
                }
                _ => warn!(
                    target: "uffd",
                    vm_id = %vm_id,
                    peer_pid = guard.peer().pid,
                    waited_ms = wait.as_millis() as u64,
                    "refused clone killed without a recorded reason: its turn to record did \
                     not come"
                ),
            }
            guard.peer().kill_now(&reason);
            guard.disarm();
            drop(connection);
            info!(
                target: "uffd",
                vm_id = %vm_id,
                peer_pid = guard.peer().pid,
                "refused clone killed"
            );
        });
    }

    /// End every refusal in flight now, for a server that is stopping. Each task is dropped
    /// where it waits, and its guard kills its VMM, without a record. Waiting for the turns
    /// and the records instead could take the server's wait and a record's bound, longer
    /// than `snapshot serve` waits for its server to stop (10 s) before it goes on without it.
    async fn shutdown(&mut self) {
        if !self.tasks.is_empty() {
            info!(
                target: "uffd",
                refusals_in_flight = self.tasks.len(),
                "killing the refused clones still in flight: the server is stopping"
            );
        }
        self.tasks.shutdown().await;
    }

    /// Wait for every refusal in flight to have killed its VMM.
    #[cfg(test)]
    async fn drain(&mut self) {
        while let Some(result) = self.tasks.join_next().await {
            if let Err(e) = result {
                error!(target: "uffd", error = %e, "refusal task panicked");
            }
        }
    }
}

/// How the server materialises snapshot pages into a clone's guest memory.
///
/// Both modes serve the same snapshot; they differ in whether the physical page a clone
/// reads is *shared* with the other clones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UffdBacking {
    /// MISSING faults on anonymous guest memory, resolved with `UFFDIO_COPY` out of a
    /// mapping of the snapshot memory file.
    ///
    /// Lazy, but every clone ends up with its own private copy of every page it touches:
    /// N clones that touch the same page cost N physical pages.
    Copy,
    /// MINOR faults on a `MAP_PRIVATE` mapping of a shared memfd, resolved with
    /// `UFFDIO_CONTINUE`.
    ///
    /// The server holds the snapshot's guest memory in one memfd and hands that fd to every
    /// clone's Firecracker over the handshake socket. Because the clone maps it
    /// `MAP_PRIVATE`, `UFFDIO_CONTINUE` installs a **read-only** PTE pointing at the shared
    /// page-cache folio (`mm/userfaultfd.c`: `if (page_in_cache && !vm_shared) writable =
    /// false`), so reads across all clones hit ONE physical copy and the first guest write
    /// takes an ordinary copy-on-write fault into private memory. The snapshot stays
    /// pristine and reusable.
    ///
    /// `hugepages` selects `MFD_HUGETLB|MFD_HUGE_2MB` for 2MiB-backed guests.
    Minor { hugepages: bool },
}

impl UffdBacking {
    /// Parse the `FCVM_UFFD_MODE` env var / `--uffd-mode` flag value.
    pub fn parse_mode(value: &str, hugepages: bool) -> Result<Self> {
        match value {
            "copy" => Ok(Self::Copy),
            "minor" => Ok(Self::Minor { hugepages }),
            other => anyhow::bail!("invalid UFFD mode {other:?} (expected \"copy\" or \"minor\")"),
        }
    }

    /// Resolve the backing mode from `FCVM_UFFD_MODE`, defaulting to [`UffdBacking::Copy`].
    pub fn from_env(hugepages: bool) -> Result<Self> {
        match std::env::var("FCVM_UFFD_MODE") {
            Ok(v) => Self::parse_mode(&v, hugepages),
            Err(_) => Ok(Self::Copy),
        }
    }

    /// The Firecracker `mem_backend.backend_type` string this mode requires.
    pub fn firecracker_backend_type(&self) -> &'static str {
        match self {
            Self::Copy => "Uffd",
            Self::Minor { .. } => "UffdMinor",
        }
    }

    /// Short name used in state files and logs.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Minor { .. } => "minor",
        }
    }
}

/// Where a clone's pages come from — the per-mode server state, shared by all clones.
enum PageSource {
    /// Read-only mapping of the snapshot memory file; pages are `UFFDIO_COPY`'d out of it.
    /// `fault_around` is the [`FaultAround`] granule in bytes, zero when the option is off.
    /// It lives here because this is the only mode that implements it. `holes` are the holes
    /// of the memory file, which read as zeros, once the server has mapped them
    /// ([`FileHoles`]): a fault on one is answered with zeros ([`zero_answer`]), replay fills
    /// a recorded one with zeros, and fault-around steps over them ([`skip_run_at`]). `nv2`
    /// says the clones run with `--enable-nv2`, so every zero answer is a private copy of
    /// zeros ([`VmContext::zero_fill`]).
    Copy {
        mmap: Arc<memmap2::Mmap>,
        fault_around: usize,
        /// The threads every clone's working-set replay copies on ([`ReplayThreads`]).
        replay: ReplayPoolSlot,
        /// The threads that answer every clone's demand faults ([`FaultPoolSlot`]).
        faults: FaultPoolSlot,
        holes: FileHoles,
        nv2: bool,
        /// `mincore` answers for this file's page cache: the server owns it, may write it, or
        /// runs as root (`storage::inherit::may_ask_residency`). For another user's file it
        /// reports every page resident, so a fault is not copied on the handler on its word.
        residency: bool,
        /// The pages of the memory file the snapshot generation's write set names
        /// (`storage::write_set`), or None when the generation has no set. Replay gives a
        /// recorded hole among them private zeros instead of the shared zero page.
        written: Option<Arc<WrittenPages>>,
        /// Probe mode only: the clones' writes are tracked here ([`WriteTracker`]).
        track: Option<Arc<WriteTracker>>,
    },
    /// A memfd holding the whole snapshot image. Handed to each Firecracker over
    /// `SCM_RIGHTS`; faults are resolved in place with `UFFDIO_CONTINUE`. `holes` lists the
    /// all-zero pages [`create_backing_memfd`] left unwritten in it and asks the memfd which
    /// of them a clone has filled since.
    Minor { backing: File, holes: MemfdHoles },
}

impl PageSource {
    /// The holes of a MINOR source's backing memfd, which starts with a hole at each all-zero
    /// page. A COPY source's holes are those of the memory file it maps, which
    /// [`zero_answer`] and [`skip_run_at`] read.
    fn memfd_holes(&self) -> Option<&MemfdHoles> {
        match self {
            Self::Minor { holes, .. } => Some(holes),
            Self::Copy { .. } => None,
        }
    }
}

/// The holes of the memory file a COPY-mode server maps, once they are known.
///
/// The server builds the map on a thread of its own once it has bound its socket
/// ([`UffdServer::run`], [`spawn_hole_map_build`]), so a memory file of millions of data runs
/// does not delay the bind, and publishes it here whole. Until then every fault is served from
/// the file, which reads a hole as zeros, so a fault is answered correctly either way and only
/// the saving waits for the map. Faults, replay and fault-around read the map only through
/// [`FileHoles::published`]. A `OnceLock` publishes it, so a reader sees either no map or the
/// whole map, never part of one, and needs no lock.
#[derive(Default)]
struct FileHoles(std::sync::OnceLock<Option<HoleMap>>);

/// The pages of the memory file a clone wrote, tracked by its server with userfaultfd
/// write-protection. Only `snapshot create`'s probe clone is served with one
/// ([`ServeShape::track_writes`]): it records the snapshot's working set and its write set
/// (`storage::write_set`) from one restore.
///
/// A copy-mode clone's guest memory is anonymous, so its page tables cannot tell a page the
/// guest wrote from one it only read, as a File-backend clone's can. So the server registers
/// the clone's regions for write-protect faults as well as missing ones, installs every page
/// that a read faults in write-protected, and marks a page written when a write faults it in
/// or when the guest's first write to a write-protected page faults. Every fault answered with
/// zeros gets a private copy, which can be write-protected, never the kernel's zero page.
/// Fault workers, fault-around and replay are off for such a clone: each would install pages
/// writable without a fault.
#[derive(Debug)]
pub struct WriteTracker {
    /// One bit per [`WRITE_TRACK_PAGE`] of the memory file.
    words: Vec<std::sync::atomic::AtomicU64>,
    /// Write-protect faults served, for the clone's log line.
    protect_faults: std::sync::atomic::AtomicU64,
}

/// The granule a [`WriteTracker`] marks in: the write set's own page (`storage::write_set`).
const WRITE_TRACK_PAGE: usize = 4096;

impl WriteTracker {
    /// A tracker for a memory file of `mem_len` bytes with nothing written.
    pub fn new(mem_len: u64) -> Arc<Self> {
        let pages = mem_len.div_ceil(WRITE_TRACK_PAGE as u64) as usize;
        Arc::new(Self {
            words: (0..pages.div_ceil(64))
                .map(|_| std::sync::atomic::AtomicU64::new(0))
                .collect(),
            protect_faults: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Marks the `len` bytes at file offset `offset` written. Offsets past the file are
    /// ignored: the handler maps only regions inside it.
    fn mark(&self, offset: usize, len: usize) {
        let first = offset / WRITE_TRACK_PAGE;
        let end = offset.saturating_add(len).div_ceil(WRITE_TRACK_PAGE);
        for page in first..end {
            if let Some(word) = self.words.get(page / 64) {
                word.fetch_or(1 << (page % 64), Ordering::Relaxed);
            }
        }
    }

    /// The written pages as byte runs of the memory file, `(offset, length)`, ascending and
    /// coalesced: the write set's own form.
    pub fn runs(&self) -> Vec<(u64, u64)> {
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for (index, word) in self.words.iter().enumerate() {
            let mut bits = word.load(Ordering::Relaxed);
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let offset = ((index * 64 + bit) * WRITE_TRACK_PAGE) as u64;
                match runs.last_mut() {
                    Some((start, length)) if *start + *length == offset => {
                        *length += WRITE_TRACK_PAGE as u64
                    }
                    _ => runs.push((offset, WRITE_TRACK_PAGE as u64)),
                }
            }
        }
        runs
    }

    /// Write-protect faults served so far.
    pub fn protect_faults(&self) -> u64 {
        self.protect_faults.load(Ordering::Relaxed)
    }
}

/// The byte ranges of the memory file that the snapshot generation's write set names: the pages
/// a clone of it writes soon after its restore (`storage::write_set`), sorted and disjoint.
///
/// Replay maps a recorded hole in the memory file to the kernel's shared zero page, so a clone
/// holds no memory for zeros it only reads. A write to that page is a copy-on-write fault, and
/// on arm64 its MMU-notifier invalidate unmaps the page from stage 2 and flushes the VM's TLB;
/// a guest block read that lands there pays the same in the VMM's I/O thread. A recorded hole
/// the write set names is written soon after restore, so replay gives it private zeros, which
/// take no copy-on-write. Measured at 2000 clones of a 256 MiB guest, 512 at once, replaying
/// one recorded set, on a c9gd.metal-48xl with main's host kernel, in two rounds: 717 and 756
/// clones a second with every recorded hole on the zero page, 886 and 908 with the write set's
/// holes private, at the same private memory per clone (9,554 and 9,550 pages in round 1).
#[derive(Debug, Default)]
struct WrittenPages(Vec<(u64, u64)>);

impl WrittenPages {
    /// The write set a restore of this generation would populate (`Target::for_restore`: its
    /// own, else the provisional one its create recorded or inherited), or None when it has
    /// none or it cannot be read. Without one every recorded hole gets the zero page.
    fn of_generation(memory: &Path, config: &Path) -> Option<Arc<Self>> {
        let read = || -> Result<Option<Self>> {
            let dir = memory
                .parent()
                .context("the memory file has no directory")?;
            let target = crate::storage::write_set::Target::at_restore(dir, memory, config)?;
            let Some(path) = target.for_restore() else {
                return Ok(None);
            };
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            Self::parse(&text).map(Some)
        };
        match read() {
            Ok(Some(set)) => {
                info!(
                    target: "uffd",
                    ranges = set.0.len(),
                    bytes = set.0.iter().map(|(start, end)| end - start).sum::<u64>(),
                    "replay gives the write set's recorded holes private zeros"
                );
                Some(Arc::new(set))
            }
            Ok(None) => None,
            Err(error) => {
                warn!(
                    target: "uffd",
                    error = %format!("{error:#}"),
                    "could not read the generation's write set; recorded holes get the zero page"
                );
                None
            }
        }
    }

    /// The set from its sidecar's text ([`crate::storage::write_set::parse`]).
    fn parse(text: &str) -> Result<Self> {
        let mut ranges = Vec::new();
        for (offset, length) in crate::storage::write_set::parse(text)? {
            let end = offset
                .checked_add(length)
                .context("a write set range past u64")?;
            ranges.push((offset, end));
        }
        ranges.sort_unstable();
        Ok(Self(ranges))
    }

    /// Whether the set names the page at file offset `at`, and how many bytes from `at`, up to
    /// `len` and in whole pages of `page`, get the same answer.
    fn run_at(&self, at: usize, len: usize, page: usize) -> (bool, usize) {
        let (at, end) = (at as u64, (at + len) as u64);
        let i = self.0.partition_point(|&(_, range_end)| range_end <= at);
        let (named, edge) = match self.0.get(i) {
            Some(&(start, range_end)) if start <= at => (true, range_end.min(end)),
            Some(&(start, _)) => (false, start.min(end)),
            None => (false, end),
        };
        let run = ((edge - at) as usize).div_ceil(page) * page;
        (named, run.clamp(page.min(len), len))
    }
}

impl FileHoles {
    /// The map, once it is published. `None` while it is being built, and for good when it
    /// could not be built.
    fn published(&self) -> Option<&HoleMap> {
        self.0.get()?.as_ref()
    }

    /// Publish the map built, or `None` for one that could not be built. The server builds
    /// the map once, so a second call changes nothing.
    fn publish(&self, map: Option<HoleMap>) {
        let _ = self.0.set(map);
    }

    /// The map's state, for a log line.
    fn state(&self) -> &'static str {
        match self.0.get() {
            None => "building",
            Some(None) => "failed",
            Some(Some(_)) => "published",
        }
    }
}

/// A read-only open file description of `file`, through `/proc/self/fd`, whose file offset
/// nothing else uses. `SEEK_DATA` and `SEEK_HOLE` move the offset, and the hole walk runs
/// while the server serves, so it does not use a duplicate of the served descriptor, which
/// would share that descriptor's offset.
fn open_for_hole_walk(file: &File) -> std::io::Result<File> {
    File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

/// Build the hole map of `file` on a thread of its own and publish it into `source`, a COPY
/// page source, when it is whole. The walk writes the memory file to disk first
/// ([`HoleMap::from_file`]), and it moves the file offset, so `file` is a description of its
/// own ([`open_for_hole_walk`]). The source is weak, so the build keeps nothing alive: a
/// server dropped before the build ends gets nothing published.
fn spawn_hole_map_build(
    snapshot_id: &str,
    source: std::sync::Weak<PageSource>,
    file: File,
    mem_size: usize,
) {
    let snapshot = snapshot_id.to_string();
    let on_failure = (snapshot.clone(), source.clone());
    let spawned = std::thread::Builder::new()
        .name("fcvm-holes".to_string())
        .spawn(move || {
            let started = std::time::Instant::now();
            let call = stall::enter(stall::Call::Holes);
            let map = HoleMap::from_file(&file, mem_size);
            drop(call);
            drop(file);
            publish_file_holes(&snapshot, &source, map, started.elapsed());
        });
    if let Err(error) = spawned {
        let (snapshot, source) = on_failure;
        publish_file_holes(
            &snapshot,
            &source,
            Err(anyhow!(error).context("starting the hole map thread")),
            Duration::ZERO,
        );
    }
}

/// Publish the outcome of a hole map build into `source` and log it: the map's size and how
/// long the build took (`took`), or why there is no map. A map that could not be built is
/// published as none, and every page is then served from the file.
fn publish_file_holes(
    snapshot: &str,
    source: &std::sync::Weak<PageSource>,
    map: Result<HoleMap>,
    took: Duration,
) {
    let Some(source) = source.upgrade() else {
        return;
    };
    let PageSource::Copy { holes, .. } = &*source else {
        return;
    };
    match map {
        Ok(map) => {
            let hole_mib = map.bytes() / (1024 * 1024);
            holes.publish(Some(map));
            info!(
                target: "uffd",
                snapshot = %snapshot,
                hole_mib,
                build_ms = took.as_millis() as u64,
                "published the hole map of the memory file; faults on its holes are answered \
                 with zeros from now on"
            );
        }
        Err(error) => {
            holes.publish(None);
            warn!(
                target: "uffd",
                snapshot = %snapshot,
                error = %format!("{error:#}"),
                "could not map the holes of the memory file; every page is served from the file"
            );
        }
    }
}

/// Whether a server records each clone's restore working set and replays it into later clones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prefetch {
    On,
    Off,
}

/// Working-set state carried by one admitted clone.
///
/// Recording/replay and persistence are one optional subsystem, but persistence may be
/// unavailable while an already-loaded hint remains usable. Keep both capabilities together
/// while preserving that degraded mode.
#[derive(Default)]
struct CloneWorkingSet {
    store: Option<Arc<WorkingSetStore>>,
    persistence: Option<WorkingSetPersistence>,
    /// Per-clone recording window, anchored at the UFFD handshake. Only consulted when
    /// `store` is present, so the zero this derives under `Default` never gates anything.
    record_window: Duration,
    /// The most of the recorded set the clone replays.
    replay_limit: ReplayLimit,
    /// Where this server's warm-up paces itself from: the clone's replay reports to it.
    progress: Option<Arc<crate::uffd::warmup::ReplayProgressHandle>>,
}

impl Prefetch {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "on" => Ok(Self::On),
            "off" => Ok(Self::Off),
            other => anyhow::bail!(
                "invalid UFFD prefetch setting {other:?} (expected \"on\" or \"off\")"
            ),
        }
    }

    pub fn from_env() -> Result<Self> {
        match std::env::var("FCVM_UFFD_PREFETCH") {
            Ok(value) => Self::parse(&value),
            Err(_) => Ok(Self::On),
        }
    }
}

/// Env var overriding [`DEFAULT_PREFETCH_RECORD_WINDOW`], in whole seconds.
pub const PREFETCH_RECORD_WINDOW_ENV: &str = "FCVM_UFFD_PREFETCH_RECORD_WINDOW";

/// How long after its UFFD handshake a clone's demand faults are recorded into the
/// snapshot's working-set hint. Faults past the window are served normally but no longer
/// recorded, so the sidecar holds the restore windows of a few clones
/// ([`crate::uffd::working_set::RECORDING_CLONES`]) instead of the lifetime footprint of the longest-lived clone (issue #858: one clone that ran for hours
/// grew a 128 GiB guest's hint from 6.5 GiB to 122 GiB).
///
/// 300 s is a safety bound pending empirical tuning, not a measured optimum: the slowest
/// restore-to-guest-ACK observed in issue #858 is 28.5 s on a 128 GiB guest, so this sits
/// more than 10x past it and cannot truncate an honest restore working set. The 128 GiB
/// workload measurement that would justify a tighter default is tracked in the issue.
pub const DEFAULT_PREFETCH_RECORD_WINDOW: Duration = Duration::from_secs(300);

/// Parse a [`PREFETCH_RECORD_WINDOW_ENV`] / `--uffd-prefetch-record-window` value.
///
/// `0` records nothing (replay of an already-recorded hint is unaffected).
pub fn parse_record_window(raw: &str) -> Result<Duration> {
    let secs: u64 = raw.trim().parse().with_context(|| {
        format!("{PREFETCH_RECORD_WINDOW_ENV}={raw:?} is not a whole number of seconds")
    })?;
    Ok(Duration::from_secs(secs))
}

/// Resolve the recording window from the environment, defaulting to
/// [`DEFAULT_PREFETCH_RECORD_WINDOW`]. Used by the implicit server inside
/// `snapshot run`, which has no serve CLI to carry the flag.
pub fn record_window_from_env() -> Result<Duration> {
    match std::env::var(PREFETCH_RECORD_WINDOW_ENV) {
        Ok(value) => parse_record_window(&value),
        Err(_) => Ok(DEFAULT_PREFETCH_RECORD_WINDOW),
    }
}

/// Env var behind `--uffd-fault-around`, in bytes.
pub const FAULT_AROUND_ENV: &str = "FCVM_UFFD_FAULT_AROUND";

/// Env var behind `--uffd-replay-threads`.
pub const REPLAY_THREADS_ENV: &str = "FCVM_UFFD_REPLAY_THREADS";

/// How many threads a memory server's copy-mode clones replay their working set on
/// (`--uffd-replay-threads`): one pool per server, shared by its clones ([`ReplayPool`]).
/// The recorded set of a large guest is millions of runs a
/// few pages long (one 128 GiB guest: 2.36 M pages in 1.00 M runs, 2.36 pages a run, and
/// merging runs across gaps of up to 4 pages would have cost 39 percent more pages), so
/// replay is bound by `UFFDIO_COPY` calls, about 15 us each on one thread: 15.3 s for that
/// set, during which the guest demand-faulted 479,129 pages replay had not reached. The
/// handler keeps reading events and serving demand faults; the copies go to these threads.
/// Minor mode replays on the handler alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayThreads(usize);

impl ReplayThreads {
    /// The handler copies alone.
    pub const ONE: Self = Self(1);
    /// The default on a host with at least this many cores; fewer cores, fewer threads.
    pub const DEFAULT: usize = 8;
    /// The most threads accepted.
    pub const MAX: usize = 64;

    pub fn new(count: u64) -> Result<Self> {
        let count = usize::try_from(count).unwrap_or(usize::MAX);
        if !(1..=Self::MAX).contains(&count) {
            anyhow::bail!(
                "--uffd-replay-threads {count}: 1 through {} threads",
                Self::MAX
            );
        }
        Ok(Self(count))
    }

    pub fn from_env() -> Result<Self> {
        match std::env::var(REPLAY_THREADS_ENV) {
            Ok(raw) => raw
                .trim()
                .parse::<u64>()
                .with_context(|| format!("{REPLAY_THREADS_ENV}={raw:?} is not a count"))
                .and_then(Self::new),
            Err(_) => Ok(Self::default()),
        }
    }

    pub fn count(self) -> usize {
        self.0
    }
}

impl ReplayThreads {
    /// The default for `snapshot serve`, whose one pool replays for every clone it serves:
    /// the host's core count, up to [`Self::MAX`]. sr3 measured a recorded set of 36.6 MB
    /// per clone, 10.8 GB/s of copies at 296 clones a second, which 512 clones of 8 threads
    /// each had covered.
    pub fn serve_default() -> Self {
        let cores = std::thread::available_parallelism().map_or(Self::DEFAULT, |n| n.get());
        Self(cores.clamp(1, Self::MAX))
    }
}

impl Default for ReplayThreads {
    /// [`Self::DEFAULT`], or fewer on a host with fewer cores: the implicit server of a
    /// restore, which serves one clone.
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(Self::DEFAULT, |n| n.get());
        Self(Self::DEFAULT.min(cores).max(1))
    }
}

/// The largest fault-around granule. It is one replay chunk, so one ioctl populates a whole
/// run of missing pages, and it is one 2 MiB guest page.
pub const MAX_FAULT_AROUND: usize = prefetch::CHUNK_BYTES;

/// Copy-mode fault-around (`--uffd-fault-around`): how much of the snapshot one demand fault
/// materialises around the page that faulted. Zero bytes, the default, is off. Experimental.
///
/// A clone takes one userfaultfd round trip for every page outside the recorded working
/// set. Replay cannot help a clone that does fresh work right after restore, because the
/// memory that work allocates lands on different pages in every clone.
///
/// The memory is the cost. Every page of a granule that the clone's balloon has not given
/// back becomes a private copy in the clone whether or not the guest ever touches it. Measured once, on a 128 GiB guest with 64 KiB
/// granules: the first real page after a restore went from 518.4 s to 336.2 s, restore to
/// healthy went from 2m23s to 4m07s, and the populate installed 14.5 pages beyond each
/// demanded one (17.5 million in all), because right after a restore almost every granule held one
/// demanded page. A locality projection from a clone that had run for a long time, where
/// touched pages are dense, had put that at 1.1 pages. It does not describe the period
/// right after a restore.
///
/// Recording stays demand-only, and a page that fault-around installed is never recorded,
/// because the guest never faults on it. With the option on, the recorded working set
/// therefore holds about one demanded page per granule, from the few clones that record
/// it, and replay never restores
/// what fault-around would have installed. Replay does not expand recorded runs to their
/// granules: right after a restore the demanded pages are sparse, so that would multiply
/// the replayed memory by up to the granule factor. Record with the option off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FaultAround(usize);

impl FaultAround {
    /// No fault-around: a demand fault materialises its own page and nothing else.
    pub const OFF: Self = Self(0);

    /// Validate a granule in bytes: 0 for off, or a power of two above the host page size
    /// through [`MAX_FAULT_AROUND`]. One host page is refused. It is the page a demand fault
    /// already serves, so the option would be announced as on and do nothing.
    pub fn new(bytes: u64) -> Result<Self> {
        // SAFETY: sysconf reads a constant and touches no memory.
        let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let host_page = usize::try_from(host_page).context("reading the host page size")?;
        Self::for_host_page(bytes, host_page)
    }

    fn for_host_page(bytes: u64, host_page: usize) -> Result<Self> {
        if bytes == 0 {
            return Ok(Self::OFF);
        }
        match usize::try_from(bytes) {
            Ok(granule)
                if granule.is_power_of_two()
                    && granule > host_page
                    && granule <= MAX_FAULT_AROUND =>
            {
                Ok(Self(granule))
            }
            _ => anyhow::bail!(
                "invalid fault-around size {bytes} (--uffd-fault-around / {FAULT_AROUND_ENV}): \
                 expected 0 for off, or a power of two above {host_page} bytes (the host page \
                 size, which a demand fault already serves) through {MAX_FAULT_AROUND} bytes \
                 (2 MiB)"
            ),
        }
    }

    /// Parse a [`FAULT_AROUND_ENV`] value: a whole number of bytes.
    pub fn parse(raw: &str) -> Result<Self> {
        let bytes: u64 = raw.trim().parse().with_context(|| {
            format!("{FAULT_AROUND_ENV}={raw:?} is not a whole number of bytes")
        })?;
        Self::new(bytes)
    }

    /// Resolve the granule from [`FAULT_AROUND_ENV`], defaulting to off. Used by the implicit
    /// server inside `snapshot run`, which has no serve CLI to carry the flag.
    pub fn from_env() -> Result<Self> {
        match std::env::var(FAULT_AROUND_ENV) {
            Ok(raw) => Self::parse(&raw),
            Err(_) => Ok(Self::OFF),
        }
    }

    /// The granule in bytes. Zero when off.
    pub fn bytes(self) -> usize {
        self.0
    }
}

/// The most of the recorded working set one clone replays, in bytes of the set, or no
/// bound (#955).
///
/// The recorded set is a union over a generation's first few clones
/// ([`crate::uffd::working_set::RECORDING_CLONES`]), and in copy mode every replayed
/// page is a private copy in each clone. Clones that do real work inside their recording
/// window add the pages that work touched: on one 128 GiB guest, 8.6 M to 14.1 M pages over
/// four such clones, and a clone of it held 52.7 GiB at healthy against 25.4 GiB for a set
/// recorded at healthy. A limit bounds that cost per clone: replay stops planning once it
/// has passed the limit, and the pages past it fault on demand. Replay goes tier by first-touch
/// tier and in ascending offset within a tier, so the limit drops the latest tiers first; within
/// the tier it cuts, a later-touched page at a lower offset can still replay. Unbounded by
/// default: the pages past a limit are ones later work wanted, and replaying them cut that
/// guest's first page render from 541 s to 305 s.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplayLimit(Option<u64>);

/// Env var for [`ReplayLimit`] for the implicit server inside `snapshot run`, in MiB.
pub const REPLAY_LIMIT_ENV: &str = "FCVM_UFFD_PREFETCH_MAX_MIB";

impl ReplayLimit {
    /// No bound.
    pub const NONE: Self = Self(None);

    /// A bound of `mib` MiB of the recorded set; 0 replays nothing.
    pub fn mib(mib: u64) -> Self {
        Self(Some(mib.saturating_mul(1024 * 1024)))
    }

    /// Parse a [`REPLAY_LIMIT_ENV`] value: a whole number of MiB.
    pub fn parse(raw: &str) -> Result<Self> {
        let mib: u64 = raw
            .trim()
            .parse()
            .with_context(|| format!("{REPLAY_LIMIT_ENV}={raw:?} is not a whole number of MiB"))?;
        Ok(Self::mib(mib))
    }

    /// From [`REPLAY_LIMIT_ENV`], unbounded when unset.
    pub fn from_env() -> Result<Self> {
        match std::env::var(REPLAY_LIMIT_ENV) {
            Ok(raw) => Self::parse(&raw),
            Err(_) => Ok(Self::NONE),
        }
    }

    /// The bound in bytes, if any.
    pub fn bytes(self) -> Option<u64> {
        self.0
    }
}

/// How a UFFD server serves pages: the materialisation mode plus the working-set
/// recording and replay knobs. `snapshot serve` resolves one from its CLI flags; the
/// implicit server inside `snapshot run` resolves one from the environment.
#[derive(Clone, Debug)]
pub struct ServeShape {
    /// Private per-clone `UFFDIO_COPY` (default) or one shared memfd resolved with
    /// `UFFDIO_CONTINUE`.
    pub backing: UffdBacking,
    /// Whether clones replay the snapshot's recorded working set.
    pub prefetch: Prefetch,
    /// How long after its UFFD handshake each clone's demand faults keep being
    /// recorded into that set. See [`DEFAULT_PREFETCH_RECORD_WINDOW`].
    pub record_window: Duration,
    /// Copy mode only: how much of the snapshot each demand fault materialises around the
    /// page that faulted. See [`FaultAround`].
    pub fault_around: FaultAround,
    /// Copy mode only: how many threads replay copies on. See [`ReplayThreads`].
    pub replay_threads: ReplayThreads,
    /// The most of the recorded set one clone replays. See [`ReplayLimit`].
    pub replay_limit: ReplayLimit,
    /// Which workload's working set the clones record and replay. See [`WorkingSetKey`].
    pub working_set_key: WorkingSetKey,
    /// The clones run with `--enable-nv2` (ARM64 NV2), which only copy mode serves. Every
    /// fault answered with zeros then gets a private copy of zeros, never the kernel's zero
    /// page. See [`VmContext::zero_fill`].
    pub nv2: bool,
    /// `snapshot create`'s probe only: track which pages the clone writes, with
    /// userfaultfd write-protection ([`WriteTracker`]). Copy mode, no fault-around, no NV2.
    /// None for every serve and every other restore, which never register write-protection.
    pub track_writes: Option<Arc<WriteTracker>>,
}

/// Async UFFD server that serves memory pages for multiple VMs from a single snapshot
pub struct UffdServer {
    snapshot_id: String,
    socket_path: PathBuf,
    source: Arc<PageSource>,
    backing: UffdBacking,
    max_clones: usize,
    mem_size: usize,
    working_set: Option<Arc<WorkingSetStore>>,
    working_set_persistence: Option<WorkingSetPersistence>,
    record_window: Duration,
    replay_limit: ReplayLimit,
    /// Page cache warm-ups for the recorded set. `Some` only for a copy-mode server with
    /// prefetch on: minor mode reads the whole image into its memfd at startup, and prefetch
    /// off loads no recorded set. Cancelling or dropping the server stops a running one.
    warmer: Option<Warmer>,
    /// The memory file, marked in use (`uffd::release`) until this server is dropped: the
    /// descriptor the mark was taken on, so the mark depends on no duplicate.
    _in_use: Arc<File>,
    /// A COPY server's memory file, opened again for the walk that maps its holes, which
    /// [`UffdServer::run`] starts once the socket is bound. Taken by that start.
    hole_walk: std::sync::Mutex<Option<File>>,
    /// The listening socket once [`UffdServer::bind`] has made it. [`UffdServer::run`] takes
    /// it, or binds the socket itself when nothing bound it first.
    listener: std::sync::Mutex<Option<UnixListener>>,
}

/// Where a memory server binds its socket.
#[derive(Debug, Clone, Copy)]
pub enum SocketAt<'a> {
    /// In a directory other servers use too (`snapshot serve`, in the data directory): named
    /// from the snapshot, the server's pid and its start time
    /// ([`UffdServer::socket_path_for`]), so no two servers' names collide and a client finds a
    /// server by its identity.
    Shared(&'a Path),
    /// In one VM's runtime directory, which no other server uses (the implicit server of a
    /// restore): [`PRIVATE_SOCKET_NAME`], short enough for the runtime directory's socket
    /// budget (`crate::paths::check_socket_path_budget_under`), which the shared name's two
    /// numbers are not (36 bytes at a 7-digit pid and a 9-digit start time).
    Private(&'a Path),
}

/// The name of a memory server's socket in a VM's runtime directory ([`SocketAt::Private`]).
pub const PRIVATE_SOCKET_NAME: &str = "uffd.sock";

impl UffdServer {
    /// The socket path the server run by `(pid, pid_start_time)` binds inside `dir`.
    ///
    /// The server-instance identity is IN the path. It used to be derived from the snapshot
    /// name (and later the PID) alone, which meant two servers could name the same socket —
    /// and since a server unlinks that path both before binding and again on drop, a second
    /// server would delete the socket a live first one was still accepting on, or delete the
    /// socket a live *second* one had just bound. Clones then connected to nothing.
    ///
    /// `(pid, pid_start_time)` is fcvm's existing process identity (`VmState::pid_start_time`,
    /// verified by `load_state_by_pid`), so no two live servers can ever produce the same
    /// name, the unlink-before-bind can only remove this same process's own leftovers, and
    /// the unlink-on-drop can only remove our own socket. It is also reconstructible: a clone
    /// reads the serve process's `pid` + `pid_start_time` out of its state file and derives
    /// exactly this path — no extra state, no lookup by scanning.
    pub fn socket_path_for(dir: &Path, name: &str, pid: u32, pid_start_time: u64) -> PathBuf {
        dir.join(format!("uffd-{name}-{pid}-{pid_start_time}.sock"))
    }

    /// Create a UFFD server that binds its socket where `socket` says.
    pub async fn new(
        snapshot_id: String,
        mem_file_path: &Path,
        generation_config_path: &Path,
        generation_lock_path: &Path,
        socket: SocketAt<'_>,
        shape: ServeShape,
    ) -> Result<Self> {
        let ServeShape {
            backing,
            prefetch,
            record_window,
            fault_around,
            replay_threads,
            replay_limit,
            working_set_key,
            nv2,
            track_writes,
        } = shape;

        // Fault-around populates with UFFDIO_COPY. A minor clone's faults are resolved with
        // UFFDIO_CONTINUE onto shared pages and there is no populate step to extend, so the
        // pairing is refused here, the one place every shape passes through. Accepting it
        // would be an option that silently does nothing.
        if matches!(backing, UffdBacking::Minor { .. }) && fault_around != FaultAround::OFF {
            anyhow::bail!(
                "--uffd-fault-around {} needs --uffd-mode copy: fault-around is not implemented \
                 for minor mode, whose faults are resolved with UFFDIO_CONTINUE onto shared \
                 pages and have no populate step to extend",
                fault_around.bytes()
            );
        }
        if fault_around != FaultAround::OFF {
            info!(
                target: "uffd",
                fault_around_bytes = fault_around.bytes(),
                "copy-mode fault-around is on"
            );
        }
        // Write tracking installs every page itself, write-protected when a read faults it in;
        // minor mode maps shared pages, fault-around installs pages writable without a fault,
        // and an NV2 clone is never a probe.
        if track_writes.is_some()
            && (matches!(backing, UffdBacking::Minor { .. })
                || fault_around != FaultAround::OFF
                || nv2)
        {
            anyhow::bail!(
                "write tracking needs a copy-mode server with no fault-around and no NV2 clones"
            );
        }

        // Before anything else: prove we can fail closed on this kernel.
        require_peer_pidfd_support()?;

        let my_pid = std::process::id();
        let my_start_time = crate::utils::process_start_time(my_pid)
            .ok_or_else(|| anyhow!("cannot read this process's own start time from /proc"))?;
        let socket_path = match socket {
            SocketAt::Shared(dir) => {
                Self::socket_path_for(dir, &snapshot_id, my_pid, my_start_time)
            }
            SocketAt::Private(dir) => dir.join(PRIVATE_SOCKET_NAME),
        };

        let path_len = socket_path.as_os_str().len();
        anyhow::ensure!(
            path_len <= MAX_UNIX_SOCKET_PATH_LEN,
            "UFFD socket path is {path_len} bytes, over the {MAX_UNIX_SOCKET_PATH_LEN}-byte \
             sun_path limit: {} — use a shorter snapshot tag or data dir",
            socket_path.display()
        );

        info!(
            target: "uffd",
            snapshot = %snapshot_id,
            mem_file = %mem_file_path.display(),
            socket = %socket_path.display(),
            mode = backing.name(),
            working_set_key = %working_set_key,
            "creating UFFD server"
        );
        let socket_path = &socket_path;

        // Open the memory snapshot file (shared across all VMs)
        let mem_file = Arc::new(File::open(mem_file_path).context("opening memory file")?);
        let mem_size = mem_file.metadata()?.len() as usize;

        // Mark the memory file in use before any of it is read: a server that starts for
        // another snapshot drops from the page cache every memory file nothing holds
        // (`uffd::release`). The server keeps this descriptor until it is dropped and lends
        // it to whichever mode reads the file, so the mark lasts as long as the server.
        // Without it a create of the file's one VM could write into it (`mark_in_use`).
        super::release::mark_in_use(&mem_file)
            .await
            .with_context(|| format!("marking {} in use", mem_file_path.display()))?;

        info!(
            target: "uffd",
            mem_size_mb = mem_size / (1024 * 1024),
            mode = backing.name(),
            "preparing snapshot page source"
        );

        // Copy mode keeps the memory file open after mapping it: the page cache warm-up asks
        // the kernel for the recorded runs through this descriptor.
        let (source, image_for_warming, hole_walk) = match backing {
            UffdBacking::Copy => {
                // Safety: We're mapping a read-only file for serving pages
                let mmap = unsafe {
                    MmapOptions::new()
                        .len(mem_size)
                        .map(&*mem_file)
                        .context("mmapping memory file")?
                };
                // The holes are mapped once `run` has bound the socket, from a description
                // of the file of its own. Faults are served from the file until then.
                let holes = FileHoles::default();
                let hole_walk = match open_for_hole_walk(&mem_file) {
                    Ok(file) => Some(file),
                    Err(error) => {
                        warn!(
                            target: "uffd",
                            snapshot = %snapshot_id,
                            %error,
                            "could not open the memory file to map its holes; every page is \
                             served from the file"
                        );
                        holes.publish(None);
                        None
                    }
                };
                // Asked once: whether a fault may be copied on the handler because its page
                // is cached rests on mincore answering for this file.
                let residency = crate::storage::inherit::may_ask_residency(mem_file_path);
                let written = WrittenPages::of_generation(mem_file_path, generation_config_path);
                (
                    PageSource::Copy {
                        mmap: Arc::new(mmap),
                        fault_around: fault_around.bytes(),
                        replay: ReplayPoolSlot::new(replay_threads.count()),
                        faults: FaultPoolSlot::default(),
                        holes,
                        nv2,
                        residency,
                        written,
                        track: track_writes,
                    },
                    Some(Arc::clone(&mem_file)),
                    hole_walk,
                )
            }
            UffdBacking::Minor { hugepages } => {
                let (backing_file, holes) = tokio::task::spawn_blocking({
                    let id = snapshot_id.clone();
                    let mem_file = Arc::clone(&mem_file);
                    move || create_backing_memfd(&id, &mem_file, mem_size, hugepages)
                })
                .await
                .context("joining memfd population task")??;
                let holes = MemfdHoles::new(holes, &backing_file);
                (
                    PageSource::Minor {
                        backing: backing_file,
                        holes,
                    },
                    None,
                    None,
                )
            }
        };

        // Ensure parent directory exists
        if let Some(parent) = socket_path.parent() {
            crate::paths::ensure_dir_async(parent)
                .await
                .context("creating socket directory")?;
        }

        // Remove leftovers at OUR path. Safe to do blindly only because the path carries
        // this process's (pid, start_time): no live server can own this name, so the only
        // thing that can be here is a file this exact identity left behind (possible across
        // a reboot, which restarts the clock-tick counter). Ignore errors — nothing to
        // remove is the normal case.
        let _ = tokio::fs::remove_file(&socket_path).await;

        // The recording is a performance hint. A missing, stale, corrupt, or unwritable
        // sidecar falls back to ordinary demand paging and must never fail a restore.
        let working_set = match prefetch {
            Prefetch::Off => {
                info!(target: "uffd", snapshot = %snapshot_id, "working-set replay disabled");
                None
            }
            Prefetch::On => match WorkingSetStore::open(
                mem_file_path,
                mem_size as u64,
                generation_config_path,
                generation_lock_path,
                &working_set_key,
            ) {
                Ok(store) => Some(Arc::new(store)),
                Err(error) => {
                    warn!(
                        target: "uffd",
                        snapshot = %snapshot_id,
                        working_set_key = %working_set_key,
                        error = %error,
                        "no usable restore working set; clones will fault on demand"
                    );
                    None
                }
            },
        };

        let working_set_persistence = match working_set.as_ref() {
            Some(store) => match WorkingSetPersistence::new(Arc::clone(store)) {
                Ok(persistence) => Some(persistence),
                Err(error) => {
                    warn!(
                        target: "uffd",
                        snapshot = %snapshot_id,
                        error = ?error,
                        "working-set persistence is unavailable; loaded hints remain usable"
                    );
                    None
                }
            },
            None => None,
        };

        // A warmer exists only where a warm-up has something to do: copy mode, the only
        // mode that kept the file, with prefetch on, the only case with a recorded set.
        let residency_map = match &source {
            PageSource::Copy {
                mmap,
                residency: true,
                ..
            } => Some(Arc::clone(mmap)),
            _ => None,
        };
        let warmer = match (image_for_warming, working_set.as_ref()) {
            (Some(image), Some(_)) => Some(Warmer::with_residency_map(
                &snapshot_id,
                image,
                mem_size as u64,
                residency_map,
            )),
            _ => None,
        };

        let server = Self {
            snapshot_id,
            socket_path: socket_path.to_path_buf(),
            source: Arc::new(source),
            backing,
            max_clones: max_clones_per_server()?,
            mem_size,
            working_set,
            working_set_persistence,
            record_window,
            replay_limit,
            warmer,
            _in_use: mem_file,
            hole_walk: std::sync::Mutex::new(hole_walk),
            listener: std::sync::Mutex::new(None),
        };
        // Copy mode reads every page it serves through the mapping, so with a cold page
        // cache a restore replays from disk one major fault at a time. Start reading the
        // recorded runs now. This only spawns a detached thread: the socket bind, the
        // caller's ready record and every clone proceed without it.
        server.warm_page_cache("serve start");
        Ok(server)
    }

    /// Start reading the recorded working set into the page cache, unless a warm-up is
    /// already running or this server has no warmer.
    fn warm_page_cache(&self, trigger: &'static str) {
        if let (Some(warmer), Some(store)) = (&self.warmer, &self.working_set) {
            let store = Arc::clone(store);
            warmer.warm_if_idle(trigger, move || store.to_prefetch());
        }
    }

    /// What one admitted clone records into and replays from: the accept loop's, and the only
    /// way a clone gets one.
    fn clone_working_set(&self) -> CloneWorkingSet {
        CloneWorkingSet {
            store: self.working_set.clone(),
            persistence: self.working_set_persistence.clone(),
            record_window: self.record_window,
            replay_limit: self.replay_limit,
            progress: self.warmer.as_ref().map(Warmer::progress),
        }
    }

    /// Get the socket path for this server
    /// Pages and bytes of the recorded restore working set this server
    /// loaded, if prefetch is on and a usable record existed. What the
    /// serve's ready record reports so a consumer knows whether its first
    /// clone will be pre-warmed or will be the one doing the recording.
    pub fn recorded_working_set(&self) -> Option<(u64, u64)> {
        self.working_set.as_ref().map(|store| {
            let set = store.to_prefetch();
            (set.len(), set.bytes())
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// The page-materialisation mode this server was created with.
    pub fn backing(&self) -> UffdBacking {
        self.backing
    }

    /// Bind the Unix socket, so that it exists and queues connects before `run` is polled.
    /// A caller that publishes the socket path calls this first. Calling it again before `run`
    /// has taken the listener is a no-op.
    pub fn bind(&self) -> Result<()> {
        let mut slot = self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(UnixListener::bind(&self.socket_path).context("binding Unix socket")?);
        }
        Ok(())
    }

    /// Run the UFFD server (blocks until cancelled via CancellationToken)
    pub async fn run(&self, cancel: tokio_util::sync::CancellationToken) -> Result<()> {
        info!(
            target: "uffd",
            snapshot = %self.snapshot_id,
            socket = %self.socket_path.display(),
            "starting UFFD server"
        );

        self.bind()?;
        let listener = self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .context("the Unix socket was taken by another run")?;

        // Until this server stops.
        let _watch = match stall::watch(&self.snapshot_id) {
            Ok(watch) => Some(watch),
            Err(error) => {
                warn!(
                    target: "uffd",
                    snapshot = %self.snapshot_id,
                    %error,
                    "nothing will say when page faults of the guest wait for a call"
                );
                None
            }
        };

        // A COPY server's memory file can hold millions of data runs, so its holes are
        // mapped on a thread of their own once clones can connect. Faults are served from
        // the file until the map is published, which reads a hole as zeros all the same.
        let hole_walk = self
            .hole_walk
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(file) = hole_walk {
            spawn_hole_map_build(
                &self.snapshot_id,
                Arc::downgrade(&self.source),
                file,
                self.mem_size,
            );
        }

        info!(target: "uffd", "UFFD server listening, waiting for VM connections...");

        let mut vm_tasks: JoinSet<String> = JoinSet::new();
        let mut refusals = Refusals::new(matches!(*self.source, PageSource::Minor { .. }));
        let mut next_vm_id = 0u64;
        // Admitted-clone count. Incremented only here (single accept loop) and decremented by
        // each connection task as it finishes, so it tracks clones that are actually being
        // served rather than tasks the JoinSet has yet to reap.
        let admitted = Arc::new(AtomicUsize::new(0));

        loop {
            tokio::select! {
                // Accept new VM connections
                accept_result = listener.accept() => {
                    match accept_result {
                        Ok((stream, _)) => {
                            let vm_id = format!("vm-{}", next_vm_id);
                            next_vm_id += 1;

                            // Pin the VMM on the other end BEFORE anything else: every
                            // failure from here on has to be able to stop it (see PeerVmm).
                            let peer = match PeerVmm::from_stream(&stream) {
                                Ok(peer) => peer,
                                Err(e) => {
                                    error!(
                                        target: "uffd",
                                        vm_id = %vm_id,
                                        error = ?e,
                                        "could not pin the connecting VMM — stopping it unpinned \
                                         rather than dropping the connection"
                                    );
                                    // Dropping the stream here would NOT be safe, though not for
                                    // the reason it is tempting to give. Firecracker KEEPS its own
                                    // reference to the userfaultfd for the VM's lifetime ("Save
                                    // UFFD in order to keep it open in the Firecracker process, as
                                    // well." — firecracker src/vmm/src/lib.rs), so closing this
                                    // socket does not drop the last reference and the guest does
                                    // NOT fall through to zero pages. It FREEZES: with a reference
                                    // still held, userfaultfd_release() never runs, the VMAs stay
                                    // registered, and every fault waits forever. Verified on a live
                                    // clone — both vCPUs parked in wchan=handle_userfault 30s after
                                    // its server died, with no exit code, no signal and no log.
                                    //
                                    // A frozen clone holds its memory, its loopback port and its
                                    // disk indefinitely while looking alive. SO_PEERPIDFD is
                                    // probed at startup, so the only
                                    // way here is fd exhaustion mid-flight; the unpinned PID from
                                    // SO_PEERCRED is then the only handle left, and a vanishingly
                                    // unlikely mis-signal beats a CERTAIN wedge.
                                    kill_unpinned_peer(&stream, &vm_id);
                                    continue;
                                }
                            };

                            let in_flight = admitted.load(Ordering::Acquire);
                            if in_flight >= self.max_clones {
                                error!(
                                    target: "uffd",
                                    vm_id = %vm_id,
                                    peer_pid = peer.pid,
                                    active_clones = in_flight,
                                    max_clones = self.max_clones,
                                    "REFUSING clone: this server is at its concurrent-clone cap. \
                                     Start another `fcvm snapshot serve` (a second failure domain) \
                                     or raise {}.",
                                    MAX_CLONES_ENV
                                );
                                // Closing the socket is not enough to refuse safely — but not
                                // because of zero pages. Firecracker holds its own uffd
                                // reference for the VM's lifetime, so dropping this connection
                                // never releases the last one; the guest WEDGES instead, both
                                // vCPUs parked in handle_userfault forever with no exit code
                                // and no signal. A refused clone that merely hangs still holds
                                // its memory, port and disk. Refusal means killing.
                                //
                                // The reason goes into the clone's runtime directory first,
                                // so the clone reports the cap instead of a snapshot load
                                // that failed with "connection closed" (see `Refusals`).
                                let reason = format!(
                                    "the memory server is at its concurrent-clone cap of {} \
                                     ({} clones running); start another `fcvm snapshot serve` \
                                     or raise {}",
                                    self.max_clones, in_flight, MAX_CLONES_ENV
                                );
                                refusals.refuse(peer, vm_id, reason, stream);
                                continue;
                            }
                            admitted.fetch_add(1, Ordering::AcqRel);
                            // Not waited for: the first page fault is.
                            peer.bind_clone(crate::paths::state_dir());

                            // A long-lived serve's image is evicted as its clones grow, so
                            // the cache this clone is about to replay from may be cold
                            // again. Start a warm-up unless one is running. The accept loop
                            // pays a compare-and-swap and a thread spawn: the bitmap is
                            // copied on the new thread, and asking again for a page that is
                            // still cached costs that thread under a microsecond.
                            self.warm_page_cache("clone admission");

                            let source = Arc::clone(&self.source);
                            let working_set = self.clone_working_set();
                            let mem_size = self.mem_size;
                            let admitted_slot = Arc::clone(&admitted);

                            info!(
                                target: "uffd",
                                vm_id = %vm_id,
                                peer_pid = peer.pid,
                                active_clones = in_flight + 1,
                                max_clones = self.max_clones,
                                "new VM connection"
                            );

                            // Spawn per-connection task so the accept loop returns
                            // immediately — no blocking on slow/misbehaving clones.
                            // Both guards are constructed BEFORE the future. If JoinSet drops
                            // it before its first poll, the captured guards still kill the
                            // unserved VMM and release its admission slot.
                            let slot_guard = SlotGuard(admitted_slot);
                            let peer_guard = PeerTaskGuard::new(peer, vm_id.clone());
                            vm_tasks.spawn(async move {
                                // Release the slot from a Drop guard, not a trailing
                                // statement. A panic inside serve_clone_fail_closed skips
                                // everything after the await, so a bare fetch_sub leaks the
                                // slot PERMANENTLY: the cap never comes back down, and after
                                // `max_clones` panics the server refuses every future clone
                                // as "at its concurrent-clone cap" while serving nothing.
                                // Drop runs during unwind; a trailing statement does not.
                                let _slot = slot_guard;
                                let mut peer_guard = peer_guard;
                                serve_clone_fail_closed(
                                    &vm_id,
                                    stream,
                                    source,
                                    working_set,
                                    mem_size,
                                    peer_guard.peer(),
                                )
                                .await;
                                peer_guard.disarm();
                                drop(peer_guard);
                                vm_id
                            });
                        }
                        Err(e) => {
                            error!(target: "uffd", error = %e, "failed to accept connection");
                        }
                    }
                }

                // Handle completed VM tasks
                Some(result) = vm_tasks.join_next() => {
                    match result {
                        Ok(vm_id) => info!(target: "uffd", vm_id = %vm_id, "VM disconnected"),
                        Err(e) => error!(target: "uffd", error = %e, "VM task panicked"),
                    }

                    info!(target: "uffd", active_vms = vm_tasks.len(), "VM exited");
                }

                // Reap a finished refusal. It was not a VM this server had, so nothing
                // is logged for it here: its task logged the kill.
                Some(result) = refusals.tasks.join_next() => {
                    if let Err(e) = result {
                        error!(target: "uffd", error = %e, "refusal task panicked");
                    }
                }

                // Shut down when cancellation token is triggered (Ctrl-C / SIGTERM)
                _ = cancel.cancelled() => {
                    info!(target: "uffd", "cancellation requested, shutting down server");
                    // The serve is going away, so stop asking for pages. `snapshot serve`
                    // cancels after its clones are gone. `snapshot run` cancels its implicit
                    // server first and ends its VM afterwards, so a clone can still fault
                    // after this point, and those faults are served on demand, as they were
                    // before there was a warm-up. This sets a flag and returns.
                    if let Some(warmer) = &self.warmer {
                        warmer.stop();
                    }
                    break;
                }
            }
        }

        // Stop accepting new connections, but keep serving page faults for VMs that are
        // already connected until each Firecracker exit is observed through its pidfd.
        // Aborting the handlers here would close the uffds while those VMs are still
        // running. Firecracker holds its OWN uffd reference for the VM's lifetime, so the
        // kernel never falls through to zero-fill; those guests would WEDGE instead, both
        // vCPUs parked in handle_userfault forever with no exit code and no signal.
        // (Measured — see the PeerVmm doc for the evidence and the kernel path.)
        drop(listener);
        // The refused clones still in flight are killed now, not waited for.
        refusals.shutdown().await;
        if !vm_tasks.is_empty() {
            info!(
                target: "uffd",
                active_vms = vm_tasks.len(),
                "draining VM handlers before shutdown"
            );
        }
        while let Some(result) = vm_tasks.join_next().await {
            match result {
                Ok(vm_id) => info!(target: "uffd", vm_id = %vm_id, "VM disconnected"),
                Err(e) => error!(target: "uffd", error = %e, "VM task panicked"),
            }
        }
        // Every handler has scheduled its clone's faults by now. Give the writer a bounded
        // time to publish them before the process exits with them only in memory, and retry
        // once a publication the busy sidecar skipped after the last handler's own retry.
        if let Some(persistence) = self.working_set_persistence.clone() {
            let started = std::time::Instant::now();
            let drained = tokio::task::spawn_blocking(move || {
                persistence.drain_and_retry("shutdown", WORKING_SET_DRAIN_TIMEOUT)
            })
            .await
            .unwrap_or(false);
            if drained {
                debug!(
                    target: "uffd",
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "working-set publications finished before shutdown"
                );
            } else {
                warn!(
                    target: "uffd",
                    timeout_secs = WORKING_SET_DRAIN_TIMEOUT.as_secs(),
                    "the working-set writer was still busy at shutdown; this server's \
                     recording stays unpublished"
                );
            }
        }

        info!(target: "uffd", "UFFD server stopped");
        Ok(())
    }
}

impl Drop for UffdServer {
    fn drop(&mut self) {
        // Safe to remove unconditionally: `socket_path_for` puts this process's
        // (pid, start_time) in the name, so this path can only ever be ours — dropping one
        // server can no longer unlink the socket another live server is accepting on.
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Serve one admitted clone, and KILL its VMM if serving fails at any point.
///
/// This is the whole fail-closed contract in one place. Before it, a handler error was only
/// logged while the guest remained alive. Firecracker retains its UFFD reference, so future
/// faults then freeze permanently with no in-band error. A request service cannot depend on
/// someone reading a log or noticing that silent wedge. Now the failure is converted into the
/// one state a caller cannot miss: a dead VMM, which makes the clone's `fcvm snapshot run`
/// exit non-zero (see `vmm_exit_failure` in `commands/snapshot.rs`).
async fn serve_clone_fail_closed(
    vm_id: &str,
    stream: UnixStream,
    source: Arc<PageSource>,
    working_set: CloneWorkingSet,
    mem_size: usize,
    peer: &PeerVmm,
) {
    match serve_clone(vm_id, stream, source, working_set, mem_size, peer).await {
        Ok(()) => info!(
            target: "uffd",
            vm_id = %vm_id,
            peer_pid = peer.pid,
            "VM handler exited cleanly"
        ),
        Err(e) => {
            error!(
                target: "uffd",
                vm_id = %vm_id,
                peer_pid = peer.pid,
                peer_alive = PeerVmm::still_runs(&peer.pidfd),
                error = ?e,
                "clone's UFFD service FAILED — killing its VMM"
            );
            let reason = format!("{e:#}");
            if PeerVmm::still_runs(&peer.pidfd) {
                peer.record_failure(&reason).await;
            }
            peer.kill_now(&reason);
        }
    }
}

/// Serve one clone end to end: handshake, then page faults until its VMM exits.
///
/// Every error path out of this function is a fail-closed event for that clone — see the
/// caller in [`UffdServer::run`], which kills the VMM. Two failure classes exist and both
/// have the same remedy: the handshake can fail with the clone's userfaultfd already in
/// flight (COPY mode sends the fd and the mappings in ONE message, so a malformed message
/// means we hold an fd we cannot use), and the fault handler can fail after serving for
/// hours. In both cases this handler can no longer serve the guest while Firecracker still
/// holds its UFFD reference, so future faults freeze until the fail-closed caller kills the
/// VMM.
async fn serve_clone(
    vm_id: &str,
    stream: UnixStream,
    source: Arc<PageSource>,
    working_set: CloneWorkingSet,
    mem_size: usize,
    peer: &PeerVmm,
) -> Result<()> {
    let backing = match &*source {
        PageSource::Minor { backing, .. } => Some(backing),
        PageSource::Copy { .. } => None,
    };
    let (uffd, mappings) =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake(stream, backing, mem_size))
            .await
            .map_err(|_| anyhow!("UFFD handshake did not complete within {HANDSHAKE_TIMEOUT:?}"))?
            .context("UFFD handshake failed")?;

    info!(
        target: "uffd",
        vm_id = %vm_id,
        regions = mappings.len(),
        "received UFFD with {} memory regions",
        mappings.len()
    );

    handle_vm_page_faults(
        vm_id.to_string(),
        uffd,
        mappings,
        source,
        working_set,
        mem_size,
        peer,
    )
    .await
}

/// Whether a UFFDIO_CONTINUE error means the page is already mapped in the clone.
///
/// Two threads in the guest can fault on the same page before the first `UFFDIO_CONTINUE`
/// lands; the kernel reports `EEXIST` for the loser. Nothing is wrong — the page is present.
fn continue_hit_present_page(e: &userfaultfd::Error) -> bool {
    // Compare the raw errno: the `userfaultfd` crate pins its own `nix` version, which is
    // not necessarily the one fcvm depends on.
    matches!(
        e,
        userfaultfd::Error::SystemError(errno) if (*errno as i32) == libc::EEXIST
    )
}

/// Wake any faulter stranded on an EEXIST'd granule.
///
/// EEXIST from UFFDIO_CONTINUE or UFFDIO_COPY proves the PTE/page is present — NOT that
/// the faulter was woken. The kernel's check-then-sleep window lets a faulter enqueue
/// AFTER the racing winner's wake scan, and userfaultfd(2) requires an explicit
/// UFFDIO_WAKE after EEXIST for exactly that case (Linux's own uffd selftests wake after
/// COPY EEXIST). Without it the faulter sleeps forever: the 4K-minor clone wedge — VMM
/// device thread parked in `handle_userfault`, victim uffd fdinfo `pending:0 total:1`,
/// whole virtio plane dead. A failed wake is the hang this call exists to prevent, so it
/// propagates into the fail-closed kill path rather than being logged and limped past.
fn wake_eexist_waiters(uffd: &Uffd, addr: usize, len: usize) -> Result<()> {
    uffd.wake(addr as *mut std::ffi::c_void, len)
        .map_err(|wake_error| {
            anyhow!(
                "UFFDIO_WAKE after EEXIST failed at 0x{:x}+{}: {:?} — a stranded faulter \
             would hang its thread permanently",
                addr,
                len,
                wake_error
            )
        })
}

/// Whether a UFFDIO_CONTINUE error is the kernel saying "not now, try again".
///
/// The ioctl fails with `EAGAIN` (and zero progress) while the context's `mmap_changing`
/// flag is raised — an event-generating operation (fork, mremap, madvise) is mid-flight
/// and its event is sitting in the uffd queue waiting to be READ. The fault is NOT
/// resolved and the faulting vCPU stays asleep until a successful CONTINUE wakes it, so
/// the caller must drain the event queue (which is what lets the blocked operation finish
/// and clear `mmap_changing`) and retry. Dropping the fault = a permanently hung vCPU.
fn continue_would_block(e: &userfaultfd::Error) -> bool {
    matches!(
        e,
        userfaultfd::Error::SystemError(errno) if (*errno as i32) == libc::EAGAIN
    )
}

/// Whether a UFFDIO_CONTINUE error means the clone's mm is gone (process exited).
fn continue_vm_gone(e: &userfaultfd::Error) -> bool {
    matches!(
        e,
        userfaultfd::Error::SystemError(errno) if (*errno as i32) == libc::ESRCH
    )
}

/// How one attempt at resolving a fault ended, for a MINOR fault ([`continue_page`]) and a
/// MISSING one ([`copy_page`]) alike.
enum FaultOutcome {
    /// The whole granule is mapped in the clone and its faulter woken. For a MINOR fault that
    /// includes a granule a racing fault mapped first (EEXIST). For a MISSING fault that case
    /// is [`FaultOutcome::AlreadyPresent`].
    Resolved,
    /// `UFFDIO_COPY` found the page already present (EEXIST): another populator installed it
    /// first. The faulter has been woken, so the fault is resolved just the same. It is an
    /// outcome of its own because fault-around must not populate a range that another
    /// populator owns.
    AlreadyPresent,
    /// `ENOENT`: the page is not in the userfaultfd. It was handed to the kernel
    /// ([`super::handover`]), if this clone's memory was. The faulter has been woken, and the
    /// kernel answers its retried fault.
    Unregistered,
    /// `EAGAIN` with no progress: `mmap_changing` is set. The fault is still pending and
    /// MUST be retried after the event queue has been drained.
    Retry,
    /// `ESRCH`: the clone exited while we were resolving. Nothing left to serve.
    VmGone,
}

/// Resolve one faulting granule (`page_size` bytes: 4 KiB shmem / 2 MiB hugetlb) with
/// `UFFDIO_CONTINUE`, handling every outcome the kernel documents:
///
/// * `Ok(mapped)`: the kernel maps from the start of the range and reports the bytes it
///   installed. A short count means it stopped early (the ioctl signals this as `EAGAIN`
///   after partial progress); advance past the mapped bytes and continue the remainder
///   instead of discarding the count.
/// * `EEXIST`: the granule at the current position is already mapped (a racing guest
///   thread won). That sub-range is DONE; skip it, it is not an error.
/// * `EAGAIN` with zero progress: `mmap_changing` is set; report [`FaultOutcome::Retry`]
///   so the caller drains the event queue and retries. Never drop the fault.
/// * `ESRCH`: the clone died; report [`FaultOutcome::VmGone`].
/// * anything else: a real error; propagate loudly (a dropped fault is a hung vCPU).
fn continue_page(uffd: &Uffd, vm_id: &str, page: usize, page_size: usize) -> Result<FaultOutcome> {
    let mut done = 0usize;
    while done < page_size {
        let addr = (page + done) as *mut std::ffi::c_void;
        let remaining = page_size - done;
        match uffd.r#continue(addr, remaining, true) {
            Ok(mapped) => {
                let mapped = usize::try_from(mapped).unwrap_or(0);
                // The kernel never reports zero-byte success; guard against a spin.
                anyhow::ensure!(
                    mapped > 0,
                    "UFFDIO_CONTINUE reported zero mapped bytes at 0x{:x}",
                    page + done
                );
                done += mapped;
            }
            Err(e) if continue_hit_present_page(&e) => {
                debug!(
                    target: "uffd",
                    vm_id = %vm_id,
                    fault_addr = format!("0x{:x}", page + done),
                    "UFFDIO_CONTINUE skipped - page already mapped (EEXIST), waking waiters"
                );
                // See wake_eexist_waiters: EEXIST != woken; the explicit wake is the
                // userfaultfd(2) contract and the fix for the 4K-minor clone wedge.
                wake_eexist_waiters(uffd, page + done, remaining)?;
                // EEXIST refers to the granule at the current position; with per-granule
                // requests that is the whole remaining range.
                done += remaining;
            }
            Err(e) if continue_would_block(&e) => return Ok(FaultOutcome::Retry),
            Err(e) if continue_vm_gone(&e) => return Ok(FaultOutcome::VmGone),
            Err(e) => {
                error!(
                    target: "uffd",
                    vm_id = %vm_id,
                    fault_addr = format!("0x{:x}", page + done),
                    error = ?e,
                    "UFFDIO_CONTINUE failed"
                );
                return Err(e.into());
            }
        }
    }
    Ok(FaultOutcome::Resolved)
}

/// Resolve one MISSING fault by copying its granule (`page_size` bytes) out of `mmap`, which
/// is the snapshot mapping or the granule of zeros, with `UFFDIO_COPY`. `offset_in_file` is
/// where the granule starts in `mmap`.
///
/// The outcomes mirror [`continue_page`]'s:
///
/// * `Ok`: the granule is installed and its faulter woken.
/// * `EEXIST`: a racing fault for the same page already filled it. Expected
///   (<https://docs.kernel.org/admin-guide/mm/userfaultfd.html>: "the kernel must cope with
///   it returning -EEXIST from ioctl(UFFDIO_COPY) as expected"), and resolved once this
///   event's faulter has been woken. Reported as [`FaultOutcome::AlreadyPresent`], so the
///   caller can tell a page it installed from one that another populator owns. On hugetlb
///   memory the kernel also says `EEXIST` when the pool has no page left, which
///   [`ReplayGate::is_there`] tells apart and is reported as the `ENOMEM` it is.
/// * `EAGAIN` with nothing copied: `mmap_changing` is raised, which for a COPY clone means a
///   balloon REMOVE event. The flag drops only when the thread inside `madvise` runs again,
///   and it can do that once the handler has read the event. The fault is NOT resolved and
///   its vCPU stays asleep, so report [`FaultOutcome::Retry`] and let the caller park it.
///   Never drop the fault. The `userfaultfd` crate reports this case as `PartiallyCopied`
///   and not as an errno, which [`prefetch::errno_of`] decodes.
/// * `ESRCH`: the clone exited with this fault in flight. That is an ordinary end of life
///   and not a service failure, which would kill a VMM and report the clone FAILED. Report
///   [`FaultOutcome::VmGone`].
/// * anything else: a real error. Propagate loudly (a dropped fault is a hung vCPU).
///
/// `protect` installs the granule write-protected (`UFFDIO_COPY_MODE_WP`), for a probe clone
/// whose writes are tracked ([`WriteTracker`]): the guest's first write to it then faults.
#[allow(clippy::too_many_arguments)]
fn copy_page(
    uffd: &Uffd,
    vm_id: &str,
    gate: &ReplayGate,
    mmap: &[u8],
    page: usize,
    offset_in_file: usize,
    page_size: usize,
    protect: bool,
) -> Result<FaultOutcome> {
    // `mmap` is the memory image, or the granule of zeros with offset 0 for a page the
    // balloon gave back. `validate_mappings` admits only page-aligned regions that end
    // inside the image, and no page size above 2 MiB is admitted, so the granule is wholly
    // inside either source. Checked, not indexed: a broken invariant fails through the
    // ordinary error path.
    let src = offset_in_file
        .checked_add(page_size)
        .and_then(|end| mmap.get(offset_in_file..end))
        .ok_or_else(|| {
            anyhow!(
                "fault at 0x{page:x} maps to file offset {offset_in_file}, outside the {}-byte \
                 snapshot mapping",
                mmap.len()
            )
        })?;

    let call = stall::enter(stall::Call::Fill);
    // SAFETY: `src` is `page_size` readable bytes that outlive the ioctl, and `page` is a
    // granule-aligned address inside a region the clone registered with this uffd.
    let result = if protect {
        unsafe { crate::uffd::protect::copy_protected(uffd, src.as_ptr(), page, page_size) }
    } else {
        unsafe {
            uffd.copy(
                src.as_ptr() as *const std::ffi::c_void,
                page as *mut std::ffi::c_void,
                page_size,
                true,
            )
        }
    };
    drop(call);
    let Err(mut e) = result else {
        return Ok(FaultOutcome::Resolved);
    };
    if page_size as u64 > host_page_size() && prefetch::errno_of(&e) == Some(libc::EEXIST) {
        match gate.is_there(uffd, page, page_size) {
            Ok(true) => {}
            Ok(false) => e = userfaultfd::Error::PartiallyCopied(-(libc::ENOMEM as isize) as usize),
            Err(error) => e = error,
        }
    }
    if let Some(outcome) = missing_fill_refused(uffd, vm_id, "UFFDIO_COPY", page, page_size, &e)? {
        return Ok(outcome);
    }
    // Real error - log with Debug format to show errno
    error!(
        target: "uffd",
        vm_id = %vm_id,
        fault_addr = format!("0x{:x}", page),
        source_offset = offset_in_file,
        error = ?e,
        "UFFD copy failed"
    );
    Err(copy_failed(&e, page_size))
}

/// Why a page could not be copied into a clone, for the error the clone ends with. The crate's
/// own text is "Copy failed", with no errno.
fn copy_failed(e: &userfaultfd::Error, page_size: usize) -> anyhow::Error {
    let Some(errno) = prefetch::errno_of(e) else {
        return anyhow!("{e}");
    };
    let cause = std::io::Error::from_raw_os_error(errno);
    if errno == libc::ENOMEM && page_size == HUGE_PAGE_2M {
        return anyhow!(
            "copying a page failed: the host's pool of 2 MiB pages is used up ({cause}). Raise vm.nr_hugepages, run \
             fewer clones, or use a memory server in minor mode, which refuses a clone that the \
             pool cannot hold before it starts"
        );
    }
    anyhow!("copying a page failed: {cause}")
}

/// Registers a probe clone's regions for write-protect faults as well as missing ones, when
/// its writes are tracked ([`WriteTracker`]). True when it did. Every other clone keeps the
/// missing-only registration its Firecracker made.
fn register_write_tracking(
    uffd: &Uffd,
    mappings: &[GuestRegionUffdMapping],
    source: &PageSource,
) -> Result<bool> {
    if !matches!(source, PageSource::Copy { track: Some(_), .. }) {
        return Ok(false);
    }
    for mapping in mappings {
        crate::uffd::protect::register_missing_and_protect(
            uffd,
            mapping.base_host_virt_addr,
            mapping.size as u64,
        )
        .with_context(|| {
            format!(
                "registering {} bytes at 0x{:x} for write-protect faults",
                mapping.size, mapping.base_host_virt_addr
            )
        })?;
    }
    Ok(true)
}

/// Clear the write-protection of the probe clone's `page` and wake its writer. `Ok(false)` when
/// the clone has exited. While `mmap_changing` is raised (a balloon REMOVE not yet read) the
/// kernel refuses with EAGAIN; the writer is woken instead, and its write faults again once the
/// handler has read the event that raised it.
fn unprotect_page(uffd: &Uffd, vm_id: &str, page: usize, len: usize) -> Result<bool> {
    let refused = match crate::uffd::protect::clear_protection(uffd, page, len) {
        Ok(()) => return Ok(true),
        Err(e) => e,
    };
    match prefetch::errno_of(&refused) {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EAGAIN) => match uffd.wake(page as *mut std::ffi::c_void, len) {
            Ok(()) => Ok(true),
            Err(e) if prefetch::errno_of(&e) == Some(libc::ESRCH) => Ok(false),
            Err(e) => Err(anyhow!(
                "waking the writer at 0x{page:x} for vm {vm_id} failed: {e:?}"
            )),
        },
        _ => Err(anyhow!(
            "clearing the write-protection at 0x{page:x} for vm {vm_id} failed: {refused:?}"
        )),
    }
}

/// Resolve one MISSING fault with the kernel's shared zero page (`UFFDIO_ZEROPAGE`), mapped
/// read-only. A read of the page then costs the clone no memory. The guest's first write to
/// it is an ordinary copy-on-write fault, which the kernel resolves without the server,
/// because a COPY clone registers MISSING faults only.
///
/// The outcomes are [`copy_page`]'s, handled by the same code, and `None` when the kernel
/// refuses the ioctl with EINVAL, as hugetlb memory does. The caller then answers the fault
/// with a copy of zeros ([`resolve_fault`]).
fn zero_page(
    uffd: &Uffd,
    vm_id: &str,
    page: usize,
    page_size: usize,
) -> Result<Option<FaultOutcome>> {
    // SAFETY: `page` is a granule-aligned address inside a region the clone registered with
    // this uffd.
    let result = unsafe { uffd.zeropage(page as *mut std::ffi::c_void, page_size, true) };
    let Err(e) = result else {
        return Ok(Some(FaultOutcome::Resolved));
    };
    if let Some(outcome) =
        missing_fill_refused(uffd, vm_id, "UFFDIO_ZEROPAGE", page, page_size, &e)?
    {
        return Ok(Some(outcome));
    }
    if prefetch::errno_of(&e) == Some(libc::EINVAL) {
        return Ok(None);
    }
    error!(
        target: "uffd",
        vm_id = %vm_id,
        fault_addr = format!("0x{:x}", page),
        error = ?e,
        "UFFD zero page failed"
    );
    Err(e.into())
}

/// The outcome of a MISSING-fault ioctl (`ioctl`) that failed with `e` and resolved nothing,
/// for the errors [`copy_page`] documents: `EEXIST` wakes the faulter, `ESRCH` is the clone's
/// exit and `EAGAIN` is a retry. `None` for any other error, which the caller logs and returns.
fn missing_fill_refused(
    uffd: &Uffd,
    vm_id: &str,
    ioctl: &str,
    page: usize,
    page_size: usize,
    e: &userfaultfd::Error,
) -> Result<Option<FaultOutcome>> {
    match prefetch::errno_of(e) {
        Some(libc::EEXIST) => {
            debug!(
                target: "uffd",
                vm_id = %vm_id,
                fault_addr = format!("0x{:x}", page),
                ioctl,
                "page already filled (EEXIST), waking waiters"
            );
            // See wake_eexist_waiters: a MISSING fill has the same check-then-sleep window
            // as CONTINUE, this fault event is already consumed, and Linux's uffd selftests
            // wake after COPY EEXIST for exactly this reason.
            wake_eexist_waiters(uffd, page, page_size)?;
            Ok(Some(FaultOutcome::AlreadyPresent))
        }
        // [`ReplayGate::checked`] wakes the thread behind it.
        Some(libc::ENOENT) => Ok(Some(FaultOutcome::Unregistered)),
        Some(libc::ESRCH) => {
            info!(
                target: "uffd",
                vm_id = %vm_id,
                fault_addr = format!("0x{:x}", page),
                "VM exited while its fault was being served"
            );
            Ok(Some(FaultOutcome::VmGone))
        }
        Some(libc::EAGAIN) => Ok(Some(FaultOutcome::Retry)),
        _ => Ok(None),
    }
}

async fn wait_for_peer_vmm_exit(
    async_peer_pidfd: &AsyncFd<PidfdRef<'_>>,
    vm_id: &str,
    peer_pid: u32,
) -> Result<()> {
    let _peer_ready = async_peer_pidfd
        .readable()
        .await
        .context("waiting for peer VMM exit")?;
    info!(
        target: "uffd",
        vm_id,
        peer_pid,
        "peer VMM exited; stopping page-fault handler"
    );
    Ok(())
}

/// Per-fault trace, enabled only by `FCVM_UFFD_FAULT_TRACE=<dir>`.
///
/// Records `(guest_file_offset, ns_before_resolve, ns_after_resolve)` for every fault this
/// handler serves and writes them to `<dir>/<serve_pid>-<vm_id>.faults` as little-endian u64
/// triples when the handler exits. The offset is into the snapshot memory file, NOT a host
/// virtual address: host addresses differ per clone, so only the file offset can be compared
/// between clones of the same snapshot.
///
/// A fault answered with zeros, on a page the clone's balloon gave back or on a hole of the
/// memory file, is recorded like any other. Only a given-back page faults again after its
/// fill, so an offset that repeats in a trace is either a second read of the snapshot or a
/// zero fill of a given-back page, which the balloon line counts (`zero_filled_pages`). The
/// faults on holes are counted on the exit line (`hole_zero_filled`).
///
/// This is what `bench/chromium/faultbench.py` collects and `faultanalyze.py` reduces; it is
/// the instrument behind the fault-count, cross-clone Jaccard and sequentiality figures the
/// `working_set` module cites.
///
/// It is a measurement facility, not part of serving: it costs one `Vec::push` and two
/// `Instant::elapsed()` calls per fault, and is entirely inert unless the env var is set.
/// The flush lives in `Drop` so that every handler exit path — clean VM exit, `VmGone`
/// mid-CONTINUE, or an error return — writes the trace.
struct FaultTrace {
    path: PathBuf,
    origin: std::time::Instant,
    records: Vec<[u64; 3]>,
}

impl FaultTrace {
    fn from_env(vm_id: &str, origin: std::time::Instant) -> Option<Self> {
        let dir = PathBuf::from(std::env::var(FAULT_TRACE_ENV).ok()?);
        if let Err(e) = crate::paths::ensure_dir(&dir) {
            warn!(
                target: "uffd",
                dir = %dir.display(),
                error = %e,
                "FCVM_UFFD_FAULT_TRACE directory not usable - fault tracing disabled"
            );
            return None;
        }
        Some(Self {
            path: dir.join(format!("{}-{}.faults", std::process::id(), vm_id)),
            origin,
            // 2GiB of 4KiB granules is 512Ki faults worst case; start big enough that
            // the hot path does not reallocate for a typical restore working set.
            records: Vec::with_capacity(1 << 16),
        })
    }

    #[inline]
    fn now_ns(&self) -> u64 {
        self.origin.elapsed().as_nanos() as u64
    }

    #[inline]
    fn record(&mut self, file_offset: u64, before_ns: u64, after_ns: u64) {
        self.records.push([file_offset, before_ns, after_ns]);
    }
}

impl Drop for FaultTrace {
    fn drop(&mut self) {
        // Fault workers finish out of order: a fault that waits on the disk is recorded after
        // later ones whose pages were cached. The file is in demand order, the time the
        // handler read each fault, which is what faultanalyze.py reads it as.
        self.records.sort_by_key(|record| record[1]);
        let mut buf = Vec::with_capacity(self.records.len() * 24);
        for rec in &self.records {
            for v in rec {
                buf.extend_from_slice(&v.to_le_bytes());
            }
        }
        match std::fs::write(&self.path, &buf) {
            Ok(()) => info!(
                target: "uffd",
                path = %self.path.display(),
                faults = self.records.len(),
                "wrote UFFD fault trace"
            ),
            Err(e) => warn!(
                target: "uffd",
                path = %self.path.display(),
                error = %e,
                "failed to write UFFD fault trace"
            ),
        }
    }
}

/// Record every served fault into `<dir>` as a binary trace. Unset means no tracing.
pub const FAULT_TRACE_ENV: &str = "FCVM_UFFD_FAULT_TRACE";

struct VmContext<'a> {
    vm_id: &'a str,
    mappings: &'a [GuestRegionUffdMapping],
    source: &'a PageSource,
    page_size: usize,
    page_mask: usize,
    mem_size: usize,
    /// Keeps replay workers' copies and the handler's REMOVE reads apart ([`ReplayGate`]).
    gate: &'a Arc<ReplayGate>,
}

impl<'a> VmContext<'a> {
    /// The fault-around granule in force for this clone, in bytes, and the snapshot mapping
    /// it copies from. `None` when the option is off, when the clone is served in minor
    /// mode, and when the clone's own page is already that large: a hugepage clone's 2 MiB
    /// page is the largest granule there is.
    fn fault_around(&self) -> Option<(usize, &'a [u8])> {
        match self.source {
            PageSource::Copy {
                mmap,
                fault_around,
                track: None,
                ..
            } if *fault_around > self.page_size => Some((*fault_around, &mmap[..])),
            _ => None,
        }
    }

    /// The clone's regions as the populate plans take them.
    fn regions(&self) -> Vec<prefetch::Region> {
        self.mappings
            .iter()
            .map(GuestRegionUffdMapping::region)
            .collect()
    }

    /// The probe's write tracker ([`WriteTracker`]), or None for every other clone.
    fn tracker(&self) -> Option<&'a WriteTracker> {
        match self.source {
            PageSource::Copy {
                track: Some(track), ..
            } => Some(track),
            _ => None,
        }
    }

    /// The server's replay pool, started if this is the first clone to replay. `None` when
    /// the handler copies alone: minor mode, one thread, or a pool that could not start.
    fn replay_pool(&self) -> Option<Arc<ReplayPool>> {
        match self.source {
            PageSource::Copy { mmap, replay, .. } => replay.pool(mmap, self.vm_id),
            PageSource::Minor { .. } => None,
        }
    }
}

/// The ioctl that resolves a fault, and what it maps.
enum Resolution<'a> {
    /// `UFFDIO_CONTINUE` onto the page already in a MINOR clone's backing memfd.
    Continue,
    /// `UFFDIO_COPY` of the snapshot's bytes out of this mapping of the memory file.
    CopySnapshot(&'a [u8]),
    /// `UFFDIO_ZEROPAGE`, for a fault answered with the kernel's zero page
    /// ([`ZeroFill::SharedZeroPage`]).
    ZeroPage,
    /// `UFFDIO_COPY` of a granule of zeros, for a fault answered with a private page of zeros
    /// ([`ZeroFill::PrivateCopy`]).
    CopyZeros,
}

impl Resolution<'_> {
    fn ioctl(&self) -> &'static str {
        match self {
            Self::Continue => "UFFDIO_CONTINUE",
            Self::CopySnapshot(_) | Self::CopyZeros => "UFFDIO_COPY",
            Self::ZeroPage => "UFFDIO_ZEROPAGE",
        }
    }
}

/// How a fault answered with zeros ([`zero_answer`]) is filled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ZeroFill {
    /// `UFFDIO_ZEROPAGE`: the kernel's shared zero page, mapped read-only. A read of it costs
    /// the clone no memory. The guest's first write to it is the kernel's copy-on-write fault,
    /// which the server never sees, because a COPY clone registers MISSING faults only.
    SharedZeroPage,
    /// `UFFDIO_COPY` of zeros: a private page, mapped writable, so a write to it takes no
    /// further fault.
    PrivateCopy,
}

impl<'a> VmContext<'a> {
    /// How this clone fills a zero answer for a fault that is a `write`, or a read.
    ///
    /// A read fault gets the kernel's zero page. Everything else gets a private copy of zeros:
    ///
    /// * A write fault. On the zero page its write would fault again at once for the kernel's
    ///   copy-on-write, an extra exit on x86.
    /// * Every fault of an NV2 clone, whose guest writes the page sooner or later. On arm64 the
    ///   MMU-notifier invalidate of that copy-on-write reaches `kvm_nested_s2_unmap` and drops
    ///   every nested stage-2 mapping, which is why NV2 restores avoid the File backend.
    /// * Hugetlb memory, which refuses `UFFDIO_ZEROPAGE` (EINVAL). A clone page larger than the
    ///   host's base page is taken to be hugetlb memory.
    /// * A clone whose `UFFDIO_ZEROPAGE` has been refused with EINVAL once
    ///   (`zero_page_refused`), in case that inference is ever wrong.
    /// * A probe clone whose writes are tracked ([`WriteTracker`]): a write to the zero page
    ///   is a copy-on-write the server never sees, and a copy can be write-protected.
    fn zero_fill(&self, write: bool, zero_page_refused: bool) -> ZeroFill {
        let nv2 = matches!(self.source, PageSource::Copy { nv2: true, .. });
        let hugetlb = self.page_size as u64 > host_page_size();
        if write || nv2 || hugetlb || zero_page_refused || self.tracker().is_some() {
            ZeroFill::PrivateCopy
        } else {
            ZeroFill::SharedZeroPage
        }
    }

    /// How a fault on this clone is resolved. `zero` says it is answered with zeros
    /// ([`zero_answer`]), filled as [`VmContext::zero_fill`] picked.
    fn resolution(&self, zero: Option<ZeroFill>) -> Resolution<'a> {
        match (self.source, zero) {
            (PageSource::Minor { .. }, _) => Resolution::Continue,
            (PageSource::Copy { mmap, .. }, None) => Resolution::CopySnapshot(&mmap[..]),
            (PageSource::Copy { .. }, Some(ZeroFill::SharedZeroPage)) => Resolution::ZeroPage,
            (PageSource::Copy { .. }, Some(ZeroFill::PrivateCopy)) => Resolution::CopyZeros,
        }
    }
}

/// Which path answered a clone's demand faults, logged when the clone ends (`fault routing`).
/// Faults are counted by the number of events the userfaultfd read that returned them held,
/// in buckets 1, 2, 3-4, 5-8, 9-16, 17-32 and 33-64 ([`READ_BATCH`]): how many faults a
/// handler had queued is what decides whether copying one here holds up the others.
#[derive(Default, Debug)]
struct FaultRouting {
    /// Faults whose answer is the snapshot's bytes and whose source page was in the host page
    /// cache, copied on the handler, by read size.
    handler_cached: [u64; 7],
    /// Faults handed to a fault worker, by read size.
    handed: [u64; 7],
    /// Every demand fault, by read size.
    faults: [u64; 7],
    /// Of the clone's `hole_zero_filled`, the faults whose answer was decided before the
    /// hand-over of its long holes had ended ([`HandOverState::unfinished`]). The others are on
    /// holes that stay in the userfaultfd.
    holes_before_hand_over: u64,
}

impl FaultRouting {
    fn bucket(read_len: usize) -> usize {
        (usize::BITS - read_len.max(1).saturating_sub(1).leading_zeros()).min(6) as usize
    }
}

/// What fault-around added to one clone, logged when its handler exits.
#[derive(Default)]
struct FaultAroundStats {
    /// Granules in which fault-around populated at least one page.
    granules: u64,
    /// Bytes fault-around populated. The demanded pages are not in this count, and neither
    /// are pages that were already present.
    extra_bytes: u64,
    /// Granules abandoned part-way because the kernel refused a copy. Their remaining pages
    /// fault on demand.
    refused: u64,
    /// Bytes of granules stepped over because their source pages were not in the host page
    /// cache ([`source_residency_run`]). Their pages fault on demand.
    uncached_bytes: u64,
    /// Demand faults that got no fault-around because working-set replay was running.
    during_replay: u64,
}

/// A fault whose resolving ioctl (`UFFDIO_CONTINUE` for a MINOR clone, `UFFDIO_COPY` for a
/// COPY one) returned a zero-progress EAGAIN and is waiting for a retry.
struct ParkedFault {
    parked_at: std::time::Instant,
    /// Where the granule starts in the snapshot file. A COPY retry reads its bytes from
    /// there, and the fault's trace record is keyed by it.
    file_offset: usize,
    /// Whether a fault on the page was a write. A retry answered with zeros fills the page as
    /// that fault calls for ([`VmContext::zero_fill`]).
    write: bool,
    /// `t0_ns` of the trace interval this fault opened, carried so the retry that actually
    /// releases the vCPU is what closes it. Closing it around the FAILED ioctl instead would
    /// report the EAGAIN as the fault's resolution cost, and `faultanalyze.py` reads these
    /// intervals as exact ioctl service time. `None` when tracing is off.
    trace_t0: Option<u64>,
}

/// What the handler does between two rounds of retrying parked faults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParkedRetryPause {
    /// `mmap_changing` is about to drop: let other tasks run and go round again at once.
    Yield,
    /// The burst ran out without a retry going through: sleep [`PARKED_RETRY_DELAY`].
    Sleep,
}

impl ParkedRetryPause {
    async fn wait(self) {
        match self {
            Self::Yield => tokio::task::yield_now().await,
            Self::Sleep => tokio::time::sleep(PARKED_RETRY_DELAY).await,
        }
    }
}

/// The faults waiting for a retry, by page address.
#[derive(Default)]
struct ParkedFaults {
    by_page: std::collections::BTreeMap<usize, ParkedFault>,
    /// Until when the pause between retries is a yield; see [`PARKED_RETRY_BURST`].
    retry_without_sleeping_until: Option<std::time::Instant>,
    /// When a REMOVE event was last read; see [`MAX_PARKED_WAIT`].
    last_remove_read: Option<std::time::Instant>,
}

impl ParkedFaults {
    fn is_empty(&self) -> bool {
        self.by_page.is_empty()
    }

    /// Whether a fault parked before `instant` is still parked.
    fn parked_before(&self, instant: std::time::Instant) -> bool {
        self.by_page
            .values()
            .any(|parked| parked.parked_at < instant)
    }

    /// Park a fault whose resolving ioctl returned EAGAIN, keeping the trace interval OPEN.
    ///
    /// A fault already parked keeps its original start: the vCPU has been blocked
    /// since that first attempt, and that is the cost the trace is measuring. It is also
    /// where [`MAX_PARKED_WAIT`] starts counting, so a second fault on the page cannot extend
    /// the wait; only a REMOVE event read can. A second fault that is a write makes the
    /// parked fault a write, so the retry fills the page writable for every faulter waiting
    /// on it.
    fn park(&mut self, page: usize, file_offset: usize, write: bool, trace_t0: Option<u64>) {
        let now = std::time::Instant::now();
        let parked = self.by_page.entry(page).or_insert(ParkedFault {
            parked_at: now,
            file_offset,
            write,
            trace_t0,
        });
        parked.write |= write;
        // The refusal means the flag is up, and the event behind it may already have been
        // read, in which case no REMOVE is left to start the burst.
        self.retry_without_sleeping_from(now);
    }

    /// A REMOVE event was read just now, so the thread inside `madvise` can run again and
    /// `mmap_changing` is about to drop.
    fn a_remove_was_read(&mut self) {
        let now = std::time::Instant::now();
        self.last_remove_read = Some(now);
        self.retry_without_sleeping_from(now);
    }

    /// How long `parked` has been refused since anything was read that lowers the flag: since
    /// it was parked, or since the last REMOVE event read if that came later. This, not the
    /// time since the park, is what [`MAX_PARKED_WAIT`] bounds.
    fn refused_without_progress(&self, parked: &ParkedFault, now: std::time::Instant) -> Duration {
        let since = match self.last_remove_read {
            Some(read) if read > parked.parked_at => read,
            _ => parked.parked_at,
        };
        now.saturating_duration_since(since)
    }

    fn retry_without_sleeping_from(&mut self, now: std::time::Instant) {
        self.retry_without_sleeping_until = Some(now + PARKED_RETRY_BURST);
    }

    /// How the handler pauses before the next round of retries. Both loops ask this, and
    /// only while something is parked.
    fn retry_pause(&self) -> ParkedRetryPause {
        self.retry_pause_at(std::time::Instant::now())
    }

    fn retry_pause_at(&self, now: std::time::Instant) -> ParkedRetryPause {
        match self.retry_without_sleeping_until {
            Some(until) if now < until => ParkedRetryPause::Yield,
            _ => ParkedRetryPause::Sleep,
        }
    }
}

/// A granule of zeros to `UFFDIO_COPY` from, as large as the largest page fcvm serves and as
/// the longest run one populate call takes. It is the source of every private page of zeros:
/// a zero answer [`VmContext::zero_fill`] makes a copy ([`Resolution::CopyZeros`]), and a
/// recorded hole that replay fills for an NV2 clone or on hugetlb memory.
///
/// It is an anonymous mapping that is only read, so it holds no memory of its own: a read of
/// it maps the kernel's zero page. A `static` array of zeros would be 2 MiB of `.rodata` in
/// the binary. It is mapped at the first zero answer that needs it, so a serve that never
/// gives one never maps it.
fn zero_granule() -> Result<&'static [u8]> {
    static ZERO_GRANULE: std::sync::OnceLock<memmap2::Mmap> = std::sync::OnceLock::new();
    if let Some(zeros) = ZERO_GRANULE.get() {
        return Ok(&zeros[..]);
    }
    let zeros = MmapOptions::new()
        .len(HUGE_PAGE_2M)
        .map_anon()
        .and_then(memmap2::MmapMut::make_read_only)
        .context("mapping a granule of zeros")?;
    Ok(&ZERO_GRANULE.get_or_init(|| zeros)[..])
}

/// The granules of a COPY clone's memory that its balloon has given back, by offset in the
/// snapshot file.
///
/// A balloon gives pages back with `madvise(MADV_DONTNEED)`. The kernel reports the range in
/// a REMOVE event and drops the pages once the event has been read. The guest keeps nothing
/// in such a page, so when it touches one again the fault is answered with zeros and the
/// snapshot is not read.
///
/// A granule never leaves the set. Once it has been given back the snapshot's bytes are no
/// longer its contents, so every later fault on it is answered with zeros. Replay and
/// fault-around ask the set before each chunk and step over a granule in it, so such a
/// granule is filled only by the guest's own fault.
///
/// A fill does not end that. The thread inside `madvise` lowers `mmap_changing` once its
/// REMOVE has been read and drops the pages after that, so a zero fill can land in between
/// and be dropped with them. The handler sees no second REMOVE for that drop, and the fault
/// that follows has to get zeros again.
///
/// One bit per granule of the memory image, allocated at the first REMOVE event, so a clone
/// without a balloon pays nothing. A 128 GiB guest of 4 KiB pages takes 4 MiB.
#[derive(Default)]
struct RemovedPages {
    bits: Vec<u64>,
    /// Granules in the set.
    marked: u64,
}

impl RemovedPages {
    /// Add every granule that lies wholly inside `[file_offset, file_offset + len)`.
    /// `mem_size` is the length of the memory image, which sizes the set the first time.
    ///
    /// A granule the range only partly covers is left out. The kernel removes whole pages,
    /// so that is a range this server did not expect, and such a granule is then served
    /// from the snapshot as it was before this set existed.
    fn insert_range(&mut self, file_offset: usize, len: usize, page_size: usize, mem_size: usize) {
        let Some(end) = file_offset.checked_add(len) else {
            return;
        };
        let first = file_offset.div_ceil(page_size);
        let past_last = end.min(mem_size) / page_size;
        if first >= past_last {
            return;
        }
        if self.bits.is_empty() {
            self.bits = vec![0; mem_size.div_ceil(page_size).div_ceil(64)];
        }
        let mut granule = first;
        while granule < past_last {
            let Some(word) = self.bits.get_mut(granule / 64) else {
                return;
            };
            // The bits of this word that the range covers, set in one step.
            let from = granule % 64;
            let upto = (past_last - granule + from).min(64);
            let mask = (u64::MAX >> (64 - (upto - from))) << from;
            self.marked += u64::from((mask & !*word).count_ones());
            *word |= mask;
            granule += upto - from;
        }
    }

    fn has(&self, granule: usize) -> bool {
        self.bits
            .get(granule / 64)
            .is_some_and(|word| word & (1u64 << (granule % 64)) != 0)
    }

    fn contains(&self, file_offset: usize, page_size: usize) -> bool {
        self.has(file_offset / page_size)
    }

    /// Whether the granule at `file_offset` is in the set, and how many bytes from there, up
    /// to `max_len`, get that same answer. Replay and fault-around ask this before each
    /// chunk: they step over a run that is in the set, and populate no further than a run
    /// that is not. A clone whose balloon gave nothing back gets `max_len` at once.
    ///
    /// Once anything is in the set an answer covers at most one chunk
    /// ([`prefetch::CHUNK_BYTES`]). A populate call takes no more than that, and a longer
    /// answer would be scanned again for every chunk of the run. `file_offset` is page
    /// aligned and `max_len` is not zero.
    fn run_at(&self, file_offset: usize, max_len: usize, page_size: usize) -> (bool, usize) {
        if self.marked == 0 {
            return (false, max_len);
        }
        let max_len = max_len.min(prefetch::CHUNK_BYTES);
        let first = file_offset / page_size;
        let inside = self.has(first);
        let granules = max_len.div_ceil(page_size);
        let mut run = 1usize;
        while run < granules && self.has(first.saturating_add(run)) == inside {
            run += 1;
        }
        (inside, run.saturating_mul(page_size).min(max_len))
    }
}

/// The fewest fault workers a server starts by default: what one clone had to itself when
/// each clone started its own.
const DEFAULT_FAULT_WORKERS: usize = 16;

/// The most fault workers one server starts, whatever [`FAULT_WORKERS_ENV`] asks for.
/// `fcvm-fault-255` fits /proc's comm.
const MAX_FAULT_WORKERS: usize = 256;

/// Overrides the fault workers a memory server starts, shared by all its copy-mode clones
/// ([`FaultPoolSlot`]): a whole number of threads, 0 to answer every fault on the handler.
/// The default is the host's core count, at least [`DEFAULT_FAULT_WORKERS`].
pub const FAULT_WORKERS_ENV: &str = "FCVM_UFFD_FAULT_WORKERS";

fn default_fault_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(DEFAULT_FAULT_WORKERS, |n| n.get())
        .clamp(DEFAULT_FAULT_WORKERS, MAX_FAULT_WORKERS)
}

fn fault_worker_count(raw: Option<&str>) -> usize {
    let count = match raw.map(str::trim) {
        None => default_fault_workers(),
        Some(raw) => raw.parse().unwrap_or_else(|_| {
            warn!(
                target: "uffd",
                value = raw,
                "{FAULT_WORKERS_ENV} is not a whole number; using the default"
            );
            default_fault_workers()
        }),
    };
    if count > MAX_FAULT_WORKERS {
        warn!(
            target: "uffd",
            asked = count,
            "{FAULT_WORKERS_ENV} asks for more than {MAX_FAULT_WORKERS} fault workers; using {MAX_FAULT_WORKERS}"
        );
    }
    count.min(MAX_FAULT_WORKERS)
}

/// How a fault worker answers a fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerAnswer {
    /// Read the page out of the snapshot mapping and `UFFDIO_COPY` it.
    Snapshot,
    /// A hole in the memory file, filled as [`VmContext::zero_fill`] picked.
    Hole(ZeroFill),
}

/// A demand fault handed to a fault worker.
#[derive(Debug, Clone, Copy)]
struct FaultJob {
    page: usize,
    offset: usize,
    write: bool,
    trace_t0: u64,
    answer: WorkerAnswer,
    /// The hand-over of the clone's long holes had not ended when the handler decided the
    /// answer.
    before_hand_over: bool,
    /// The [`ReplayGate`] generation the handler decided the answer under. A REMOVE read
    /// since may have given the page back, so a worker that finds a later generation answers
    /// nothing and returns the job.
    generation: u64,
}

/// What a fault worker sends back to the handler. A fault it answered sends nothing back
/// unless the clone is traced.
enum WorkerReturn {
    /// A REMOVE was read after the handler decided this answer; the handler decides again.
    Stale(FaultJob),
    /// The kernel refused the fill while a REMOVE is unread (`EAGAIN`); the handler parks it.
    Retry(FaultJob),
    /// `UFFDIO_ZEROPAGE` was refused with EINVAL and the fault was answered with a copy of
    /// zeros; the clone's later zero answers are copies from the start.
    ZeroPageRefused,
    /// The trace interval of an answered fault (`FCVM_UFFD_FAULT_TRACE`).
    Traced { offset: usize, t0: u64, t1: u64 },
    /// The clone's address space is gone.
    VmGone,
    /// The ioctl failed: the fail-closed path kills the VMM.
    Failed(String),
}

/// The threads that answer a memory server's copy-mode demand faults (#1050), one pool per
/// server, shared by its clones.
///
/// The handler reads the events, decides each fault's answer (the snapshot's bytes, or zeros
/// for a hole) and queues it; any free worker takes it, reads its source page, which is where
/// a page that is not in the host page cache waits on the disk, and fills it. So a read held
/// up by the disk holds up one worker, not every fault behind it, and the copies run on as
/// many threads as there are workers instead of on the handler alone: one handler answered
/// about 280,000 faults a second at one core.
///
/// What stays on the handler: reading events, REMOVEs and every fault on a page the balloon
/// gave back, parked faults, fault-around, minor mode, and every fault while working-set
/// replay runs (#1694). A worker holds the clone's [`ReplayGate`] from its generation check
/// through one fill, as a replay worker does, so a REMOVE the handler reads after deciding a
/// fault's answer makes the job stale and it comes back. The source read happens before the
/// gate is taken, so the handler never waits on the disk to read an event.
///
/// The pool is started when the server's first copy-mode clone connects ([`FaultPoolSlot`])
/// and each clone queues on a [`FaultLane`] of its own: its userfaultfd, its gate, where its
/// returns go. Sixteen threads started and joined for every clone cost the serve its
/// `mmap_lock` and the host's `tasklist_lock` with hundreds of clones starting at once.
/// Faults are taken in the order they were queued, whichever clone queued them.
pub(crate) struct FaultPoolSlot {
    pool: std::sync::Mutex<Option<Arc<FaultPool>>>,
}

impl Default for FaultPoolSlot {
    fn default() -> Self {
        Self {
            pool: std::sync::Mutex::new(None),
        }
    }
}

impl FaultPoolSlot {
    /// The pool, started on the first call with [`fault_worker_count`] threads. `None` when
    /// that is 0, or when the pool could not start: logged, and the clone's handler answers
    /// every fault; the next clone tries again.
    fn pool(&self, snapshot: &Arc<memmap2::Mmap>, vm_id: &str) -> Option<Arc<FaultPool>> {
        let mut slot = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pool) = slot.as_ref() {
            return Some(Arc::clone(pool));
        }
        let count = fault_worker_count(std::env::var(FAULT_WORKERS_ENV).ok().as_deref());
        if count == 0 {
            return None;
        }
        match FaultPool::start(count, Arc::clone(snapshot)) {
            Ok(pool) => {
                info!(
                    target: "uffd",
                    vm_id = %vm_id,
                    fault_workers = count,
                    "started this server's fault workers"
                );
                *slot = Some(Arc::clone(&pool));
                Some(pool)
            }
            Err(error) => {
                warn!(
                    target: "uffd",
                    vm_id = %vm_id,
                    error = %format!("{error:#}"),
                    "fault workers could not start; the handler answers every fault"
                );
                None
            }
        }
    }
}

/// One clone's share of the [`FaultPool`].
struct FaultLane {
    /// A duplicate of the clone's userfaultfd. It closes when the last holder drops the
    /// lane: the clone's [`FaultWorkers`], a job still queued, or a worker filling one.
    uffd: Uffd,
    gate: Arc<ReplayGate>,
    vm_id: String,
    page_size: usize,
    trace_origin: Option<std::time::Instant>,
    back: tokio::sync::mpsc::UnboundedSender<WorkerReturn>,
    /// Faults the workers answered, of those how many were holes they filled with zeros, and
    /// of these how many were decided before the hand-over had ended.
    answered: std::sync::atomic::AtomicU64,
    holes: std::sync::atomic::AtomicU64,
    holes_before_hand_over: std::sync::atomic::AtomicU64,
    /// Set when the clone's [`FaultWorkers`] is dropped or a worker finds the clone gone. A
    /// worker reads it before each job's source read, so the clone's jobs still queued then
    /// are not read.
    stop: std::sync::atomic::AtomicBool,
    /// Jobs of this lane a worker has taken and not finished, so dropping the clone's
    /// [`FaultWorkers`] can wait for them and read exact counters.
    busy: std::sync::atomic::AtomicUsize,
}

struct FaultQueue {
    jobs: std::collections::VecDeque<(Arc<FaultLane>, FaultJob)>,
    shutdown: bool,
}

struct FaultShared {
    queue: std::sync::Mutex<FaultQueue>,
    wake: std::sync::Condvar,
    /// Shared with the server, so a worker never reads an unmapped snapshot.
    snapshot: Arc<memmap2::Mmap>,
}

impl FaultShared {
    fn lock(&self) -> std::sync::MutexGuard<'_, FaultQueue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next job, its lane marked busy under the queue's lock. `None` once the pool shuts
    /// down.
    fn next_job(&self) -> Option<(Arc<FaultLane>, FaultJob)> {
        let mut queue = self.lock();
        loop {
            if queue.shutdown {
                return None;
            }
            if let Some((lane, job)) = queue.jobs.pop_front() {
                lane.busy.fetch_add(1, Ordering::AcqRel);
                return Some((lane, job));
            }
            queue = self.wake.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }
}

pub(crate) struct FaultPool {
    shared: Arc<FaultShared>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl FaultPool {
    fn start(threads: usize, snapshot: Arc<memmap2::Mmap>) -> Result<Arc<Self>> {
        let shared = Arc::new(FaultShared {
            queue: std::sync::Mutex::new(FaultQueue {
                jobs: std::collections::VecDeque::new(),
                shutdown: false,
            }),
            wake: std::sync::Condvar::new(),
            snapshot,
        });
        let mut pool = Self {
            shared,
            handles: Vec::with_capacity(threads),
        };
        for index in 0..threads {
            let shared = Arc::clone(&pool.shared);
            let handle = std::thread::Builder::new()
                .name(format!("fcvm-fault-{index}"))
                .spawn(move || fault_pool_worker(&shared))
                .context("spawning a fault worker thread")?;
            // A failed spawn drops the pool, which stops and joins the threads started.
            pool.handles.push(handle);
        }
        Ok(Arc::new(pool))
    }

    #[cfg(test)]
    fn thread_ids(&self) -> Vec<std::thread::ThreadId> {
        self.handles.iter().map(|h| h.thread().id()).collect()
    }
}

impl Drop for FaultPool {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.wake.notify_all();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// One clone's fault workers: its lane on the server's [`FaultPool`].
struct FaultWorkers {
    pool: Arc<FaultPool>,
    lane: Arc<FaultLane>,
    back: tokio::sync::mpsc::UnboundedReceiver<WorkerReturn>,
    /// Faults handed to the workers.
    handed: u64,
    stale: u64,
}

impl FaultWorkers {
    /// A lane on the server's fault pool for a copy-mode clone, or `None` when there are no
    /// workers (minor mode, fault-around on, [`FAULT_WORKERS_ENV`] at 0, or a pool or lane
    /// that could not start, which is logged and leaves every fault on the handler).
    fn start(
        uffd: &Uffd,
        source: &Arc<PageSource>,
        ctx: &VmContext<'_>,
        trace_origin: Option<std::time::Instant>,
    ) -> Option<Self> {
        let PageSource::Copy { mmap, faults, .. } = &**source else {
            return None;
        };
        if ctx.fault_around().is_some() {
            return None;
        }
        let pool = faults.pool(mmap, ctx.vm_id)?;
        match Self::lane(pool, uffd, ctx, trace_origin) {
            Ok(workers) => Some(workers),
            Err(error) => {
                warn!(
                    target: "uffd",
                    vm_id = %ctx.vm_id,
                    error = %format!("{error:#}"),
                    "could not open a lane on the fault workers; the handler answers every fault"
                );
                None
            }
        }
    }

    fn lane(
        pool: Arc<FaultPool>,
        uffd: &Uffd,
        ctx: &VmContext<'_>,
        trace_origin: Option<std::time::Instant>,
    ) -> Result<Self> {
        use std::os::fd::AsFd;
        // F_DUPFD_CLOEXEC: a child the server spawns meanwhile must not inherit it.
        let fd = uffd
            .as_fd()
            .try_clone_to_owned()
            .context("duplicating the clone's userfaultfd for the fault workers")?;
        // SAFETY: `fd` is a userfaultfd this lane now owns.
        let uffd = unsafe { Uffd::from_raw_fd(fd.into_raw_fd()) };
        let (back_tx, back) = tokio::sync::mpsc::unbounded_channel();
        Ok(Self {
            pool,
            lane: Arc::new(FaultLane {
                uffd,
                gate: Arc::clone(ctx.gate),
                vm_id: ctx.vm_id.to_string(),
                page_size: ctx.page_size,
                trace_origin,
                back: back_tx,
                answered: std::sync::atomic::AtomicU64::new(0),
                holes: std::sync::atomic::AtomicU64::new(0),
                holes_before_hand_over: std::sync::atomic::AtomicU64::new(0),
                stop: std::sync::atomic::AtomicBool::new(false),
                busy: std::sync::atomic::AtomicUsize::new(0),
            }),
            back,
            handed: 0,
            stale: 0,
        })
    }

    /// Queue `job` for the next free worker. `false` when the clone's lane is stopped (a
    /// worker found the clone gone), which leaves the fault to the handler.
    fn submit(&mut self, job: FaultJob) -> bool {
        if self.lane.stop.load(Ordering::Acquire) {
            return false;
        }
        self.pool
            .shared
            .lock()
            .jobs
            .push_back((Arc::clone(&self.lane), job));
        self.pool.shared.wake.notify_one();
        self.handed += 1;
        true
    }
}

/// What a clone's fault workers did, read once none of its jobs was in a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RetiredWorkers {
    count: usize,
    handed: u64,
    answered: u64,
    holes: u64,
    holes_before_hand_over: u64,
    stale: u64,
}

impl FaultWorkers {
    /// Stop the clone's lane and wait for the jobs a worker holds (`Drop`), then read its
    /// counters.
    fn retire(self) -> RetiredWorkers {
        let (count, handed, stale) = (self.pool.handles.len(), self.handed, self.stale);
        let lane = Arc::clone(&self.lane);
        drop(self);
        RetiredWorkers {
            count,
            handed,
            answered: lane.answered.load(Ordering::Relaxed),
            holes: lane.holes.load(Ordering::Relaxed),
            holes_before_hand_over: lane.holes_before_hand_over.load(Ordering::Relaxed),
            stale,
        }
    }
}

impl Drop for FaultWorkers {
    /// Stop the clone's lane and wait until no worker holds one of its jobs. A worker finishes
    /// the fault it holds, if any: one source read and one fill, which with the clone gone
    /// fails at once. The lane's jobs still queued are skipped unread when they come up. The
    /// wait is what lets [`Self::retire`] count every fill: a worker can fill a page, wake the
    /// guest and only then count it, and the clone can exit in between.
    fn drop(&mut self) {
        self.lane.stop.store(true, Ordering::Release);
        // A worker marks a job's lane busy under the queue's lock when it takes the job, so
        // once the lock has been taken here every job taken before the stop is counted.
        drop(self.pool.shared.lock());
        while self.lane.busy.load(Ordering::Acquire) > 0 {
            std::thread::yield_now();
        }
    }
}

/// Test only: a fault at this file offset panics in the worker that answers it.
#[cfg(test)]
const PANICKING_FAULT: usize = usize::MAX - 0xfff;

/// One pool thread: take the next fault, answer it with its lane's userfaultfd under its
/// lane's gate, send what the handler needs back on its lane.
fn fault_pool_worker(shared: &FaultShared) {
    let mmap = &shared.snapshot[..];
    while let Some((lane, job)) = shared.next_job() {
        if !lane.stop.load(Ordering::Acquire) {
            // A fault that panics is reported failed, which takes the clone down the
            // fail-closed path, and the pool keeps its thread.
            let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                answer_fault(&lane, mmap, job)
            }))
            .unwrap_or_else(|_| Some(WorkerReturn::Failed("a fault worker panicked".into())));
            if let Some(reply) = reply {
                let _ = lane.back.send(reply);
            }
        }
        lane.busy.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Answer one fault for `lane`: what goes back to its handler, if anything.
fn answer_fault(lane: &FaultLane, mmap: &[u8], job: FaultJob) -> Option<WorkerReturn> {
    #[cfg(test)]
    if job.offset == PANICKING_FAULT {
        panic!("the test's panicking fault");
    }
    if job.answer == WorkerAnswer::Snapshot {
        read_source_range(mmap, job.offset, lane.page_size);
    }
    let filled = {
        let _copying = lane.gate.copying();
        if lane.gate.generation() != job.generation {
            None
        } else {
            let filled = fill_on_worker(
                &lane.uffd,
                &lane.vm_id,
                &lane.gate,
                mmap,
                &job,
                lane.page_size,
            );
            Some(filled.and_then(|(outcome, refused)| {
                let gate = &lane.gate;
                let outcome =
                    gate.checked(outcome, job.offset, &lane.uffd, job.page, lane.page_size)?;
                Ok((outcome, refused))
            }))
        }
    };
    match filled {
        None => Some(WorkerReturn::Stale(job)),
        Some(Ok((
            outcome @ (FaultOutcome::Resolved
            | FaultOutcome::AlreadyPresent
            | FaultOutcome::Unregistered),
            refused,
        ))) => {
            lane.answered.fetch_add(1, Ordering::Relaxed);
            // Counted as the handler counts its own: only a fill that installed the page. One
            // another populator got to first installed nothing.
            if matches!(job.answer, WorkerAnswer::Hole(_))
                && matches!(outcome, FaultOutcome::Resolved)
            {
                lane.holes.fetch_add(1, Ordering::Relaxed);
                lane.holes_before_hand_over
                    .fetch_add(u64::from(job.before_hand_over), Ordering::Relaxed);
            }
            if refused {
                let _ = lane.back.send(WorkerReturn::ZeroPageRefused);
            }
            lane.trace_origin.map(|origin| WorkerReturn::Traced {
                offset: job.offset,
                t0: job.trace_t0,
                t1: origin.elapsed().as_nanos() as u64,
            })
        }
        Some(Ok((FaultOutcome::Retry, _))) => Some(WorkerReturn::Retry(job)),
        Some(Ok((FaultOutcome::VmGone, _))) => {
            lane.stop.store(true, Ordering::Release);
            Some(WorkerReturn::VmGone)
        }
        Some(Err(error)) => Some(WorkerReturn::Failed(format!("{error:#}"))),
    }
}

/// Fill one fault on a worker. Returns the outcome and whether `UFFDIO_ZEROPAGE` was refused
/// with EINVAL and the fault got a copy of zeros instead.
fn fill_on_worker(
    uffd: &Uffd,
    vm_id: &str,
    gate: &ReplayGate,
    mmap: &[u8],
    job: &FaultJob,
    page_size: usize,
) -> Result<(FaultOutcome, bool)> {
    let copy_zeros = || {
        copy_page(
            uffd,
            vm_id,
            gate,
            zero_granule()?,
            job.page,
            0,
            page_size,
            false,
        )
    };
    Ok(match job.answer {
        WorkerAnswer::Snapshot => (
            copy_page(
                uffd, vm_id, gate, mmap, job.page, job.offset, page_size, false,
            )?,
            false,
        ),
        WorkerAnswer::Hole(ZeroFill::PrivateCopy) => (copy_zeros()?, false),
        WorkerAnswer::Hole(ZeroFill::SharedZeroPage) => {
            match zero_page(uffd, vm_id, job.page, page_size)? {
                Some(outcome) => (outcome, false),
                None => (copy_zeros()?, true),
            }
        }
    })
}

/// Touch every host page of `[offset, offset + len)` of the snapshot mapping, which reads it
/// into the page cache, before the fill takes the gate.
fn read_source_range(mmap: &[u8], offset: usize, len: usize) {
    let _call = stall::enter(stall::Call::Read);
    let host_page = host_page_size() as usize;
    let end = offset.saturating_add(len).min(mmap.len());
    let mut at = offset;
    while at < end {
        // SAFETY: `at` is inside the mapping.
        unsafe { std::ptr::read_volatile(mmap.as_ptr().add(at)) };
        at += host_page;
    }
}

/// Handle what the fault workers sent back. `Ok(false)` means the clone is gone.
///
/// A stale job is decided again as a parked fault's retry is: a REMOVE read since the handler
/// decided it makes it a fault on a given-back page, answered here with zeros.
fn finish_worker_returns(uffd: &Uffd, ctx: &VmContext<'_>, state: &mut VmState) -> Result<bool> {
    let mut back = Vec::new();
    if let Some(workers) = state.fault_workers.as_mut() {
        while back.len() < MAX_EVENTS_PER_BATCH {
            match workers.back.try_recv() {
                Ok(reply) => back.push(reply),
                Err(_) => break,
            }
        }
    }
    handle_worker_returns(uffd, ctx, state, back)
}

fn handle_worker_returns(
    uffd: &Uffd,
    ctx: &VmContext<'_>,
    state: &mut VmState,
    back: Vec<WorkerReturn>,
) -> Result<bool> {
    for reply in back {
        match reply {
            WorkerReturn::Traced { offset, t0, t1 } => {
                if let Some(t) = state.trace.as_mut() {
                    t.record(offset as u64, t0, t1);
                }
            }
            WorkerReturn::ZeroPageRefused => state.zero_page_refused = true,
            WorkerReturn::VmGone => return Ok(false),
            WorkerReturn::Failed(error) => {
                return Err(anyhow!(
                    "a fault worker of vm {} could not answer a fault: {error}",
                    ctx.vm_id
                ))
            }
            WorkerReturn::Retry(job) => {
                let trace_t0 = state.trace.is_some().then_some(job.trace_t0);
                state
                    .parked_faults
                    .park(job.page, job.offset, job.write, trace_t0);
            }
            WorkerReturn::Stale(job) => {
                if let Some(workers) = state.fault_workers.as_mut() {
                    workers.stale += 1;
                }
                let zero = zero_answer(ctx, &state.removed, job.offset);
                let before_hand_over = state.hand_over.unfinished();
                let fill = zero.map(|_| ctx.zero_fill(job.write, state.zero_page_refused));
                match resolve_fault(
                    uffd,
                    ctx,
                    job.page,
                    job.offset,
                    job.write,
                    fill,
                    &mut state.zero_page_refused,
                )? {
                    outcome @ (FaultOutcome::Resolved
                    | FaultOutcome::AlreadyPresent
                    | FaultOutcome::Unregistered) => {
                        if let Some(t) = state.trace.as_mut() {
                            let t1 = t.now_ns();
                            t.record(job.offset as u64, job.trace_t0, t1);
                        }
                        let installed = matches!(outcome, FaultOutcome::Resolved);
                        state.count_zero_fill(zero, installed, before_hand_over);
                    }
                    FaultOutcome::VmGone => return Ok(false),
                    FaultOutcome::Retry => {
                        let trace_t0 = state.trace.is_some().then_some(job.trace_t0);
                        state
                            .parked_faults
                            .park(job.page, job.offset, job.write, trace_t0);
                    }
                }
            }
        }
    }
    Ok(true)
}

/// Resolves when a fault worker has sent something back, and never for a clone without them.
async fn worker_returned(state: &mut VmState) -> Option<WorkerReturn> {
    match state.fault_workers.as_mut() {
        Some(workers) => workers.back.recv().await,
        None => std::future::pending().await,
    }
}

/// What a clone's balloon gave back and what the handler did about it, logged when the
/// handler exits.
#[derive(Default)]
struct GivenBackStats {
    /// REMOVE events read.
    events: u64,
    /// Bytes those events covered inside the clone's regions. A range given back twice
    /// counts twice.
    bytes: u64,
    /// Faults on a given-back granule that were answered with zeros.
    zero_filled: u64,
}

/// Why a fault is answered with zeros and not with the snapshot's bytes. Only a COPY clone is
/// answered this way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ZeroReason {
    /// The clone's balloon gave the granule back, so the guest keeps nothing in it.
    GivenBack,
    /// The granule is a hole in the memory file, which reads as zeros.
    Hole,
}

/// Whether a fault on the clone page at `file_offset` is answered with zeros, and why. The
/// fault path and every retry of a parked fault ask this.
fn zero_answer(
    ctx: &VmContext<'_>,
    removed: &RemovedPages,
    file_offset: usize,
) -> Option<ZeroReason> {
    let PageSource::Copy { holes, .. } = ctx.source else {
        return None;
    };
    if removed.contains(file_offset, ctx.page_size) {
        Some(ZeroReason::GivenBack)
    } else if holes
        .published()
        .is_some_and(|map| map.covers(file_offset, ctx.page_size))
    {
        Some(ZeroReason::Hole)
    } else {
        None
    }
}

/// Whether the snapshot from `file_offset` is a run the balloon gave back, or a run of holes
/// in a COPY source's memory file, and how many bytes from there, up to `max_len`, get the
/// same answer. Replay steps over a given-back run and fills a run of holes with zeros.
/// Fault-around steps over both. `file_offset` is page aligned and `max_len` is not zero.
///
/// A MINOR clone's given-back set stays empty, because its REMOVE events are ignored, and its
/// holes are those of the backing memfd, which replay asks about separately.
fn skip_run_at(
    ctx: &VmContext<'_>,
    removed: &RemovedPages,
    file_offset: usize,
    max_len: usize,
) -> (Option<ZeroReason>, usize) {
    let (given_back, run) = removed.run_at(file_offset, max_len, ctx.page_size);
    if given_back {
        return (Some(ZeroReason::GivenBack), run);
    }
    let Some(holes) = (match ctx.source {
        PageSource::Copy { holes, .. } => holes.published(),
        PageSource::Minor { .. } => None,
    }) else {
        return (None, run);
    };
    // Asked no further than the run that is not given back, so every byte of the answer gets
    // the same one.
    let (hole, run) = holes.run_at(file_offset, run, ctx.page_size);
    (hole.then_some(ZeroReason::Hole), run)
}

/// Remember `[start, end)` of the clone's address space as given back by its balloon.
/// Returns the bytes of it that lie inside the clone's registered regions.
fn remember_removed(
    ctx: &VmContext<'_>,
    removed: &mut RemovedPages,
    start: usize,
    end: usize,
) -> usize {
    let mut bytes = 0usize;
    for mapping in ctx.mappings {
        let base = mapping.base_host_virt_addr as usize;
        let Some(region_end) = base.checked_add(mapping.size) else {
            continue;
        };
        let (from, to) = (start.max(base), end.min(region_end));
        if from >= to {
            continue;
        }
        let Some(file_offset) = usize::try_from(mapping.offset)
            .ok()
            .and_then(|offset| offset.checked_add(from - base))
        else {
            continue;
        };
        removed.insert_range(file_offset, to - from, ctx.page_size, ctx.mem_size);
        bytes += to - from;
    }
    bytes
}

struct VmState {
    fault_count: u64,
    /// Which path answered this clone's demand faults, for the exit line.
    routing: FaultRouting,
    /// What fault-around populated beyond the demanded pages.
    fault_around: FaultAroundStats,
    parked_faults: ParkedFaults,
    /// What the clone's balloon has given back.
    removed: RemovedPages,
    given_back: GivenBackStats,
    /// Faults on a hole of the memory file that were answered with zeros.
    hole_zero_filled: u64,
    /// `UFFDIO_ZEROPAGE` failed with EINVAL once, so every later zero answer of this clone is
    /// a private copy ([`VmContext::zero_fill`]).
    zero_page_refused: bool,
    /// Working-set replay is running. Fault-around stands down for its duration: the
    /// recorded set is the better prediction, and the two compete for the one task that
    /// serves faults (#978).
    replaying: bool,
    /// The clone's long holes, which the kernel answers once they are handed over.
    hand_over: HandOverState,
    /// Copy mode: the threads that answer demand faults beside the handler (#1050).
    fault_workers: Option<FaultWorkers>,
    /// Events one read of the userfaultfd returns at most: [`READ_BATCH`]. A test that
    /// needs a fault read ahead of a REMOVE queued behind it reads one at a time.
    read_batch: usize,
    /// Where this clone's replay reports how far it has got, for the warm-up (#1066).
    replay_progress: Option<Arc<crate::uffd::warmup::ReplayProgressHandle>>,
    /// The most of the recorded set this clone replays (#955).
    replay_limit: ReplayLimit,
    recorded: Option<PageSet>,
    /// Where `recorded` goes when its window closes or the clone exits (#955).
    recording_sink: Option<RecordingSink>,
    /// When this clone's recording window closes. `None` means unbounded (a window too
    /// large for the clock to represent). Faults are always SERVED regardless; the deadline
    /// only stops them being recorded, so the persisted hint stays a restore working set
    /// instead of growing into a long-lived clone's lifetime footprint (issue #858).
    record_until: Option<std::time::Instant>,
    /// When the clone's fault service ended, captured before retiring fault workers so worker
    /// cleanup time cannot inflate exit-time tier coverage.
    service_ended: Option<std::time::Instant>,
    started: std::time::Instant,
    /// `Some` only under `FCVM_UFFD_FAULT_TRACE`; see [`FaultTrace`].
    trace: Option<FaultTrace>,
}

/// Whether a clone's long holes were handed to the kernel ([`super::handover`]).
#[derive(Default)]
enum HandOverState {
    /// Not yet: the hole map may still be under way.
    #[default]
    Waiting,
    Started(HandOver),
    /// There is nothing to hand over, or this clone's memory may not be.
    Not,
}

impl HandOverState {
    /// Whether the hand-over is under way.
    fn running(&self) -> bool {
        matches!(self, Self::Started(hand_over) if !hand_over.is_finished())
    }

    /// Whether a long hole can still be in the userfaultfd although it is to be handed over.
    /// Asked before the ioctl that answers a fault: once the hand-over has ended, no populate
    /// call installs a page in a hole it took.
    fn unfinished(&self) -> bool {
        matches!(self, Self::Waiting) || self.running()
    }
}

impl VmState {
    /// Start handing the clone's long holes to the kernel, once the hole map is there.
    ///
    /// Not those of an NV2 clone: the kernel answers a read there with the shared zero page, and
    /// on arm64 the copy-on-write of the write after it drops every nested stage-2 mapping
    /// ([`VmContext::zero_fill`]). Not hugetlb memory, whose pages come from a pool that this
    /// server counts. Not a clone whose writes are tracked, because the server would not see
    /// them.
    fn hand_over_free_memory(&mut self, ctx: &VmContext<'_>, uffd: &Uffd) {
        if !matches!(self.hand_over, HandOverState::Waiting) {
            return;
        }
        let map = match ctx.source {
            PageSource::Copy {
                holes,
                nv2: false,
                track: None,
                ..
            } if ctx.page_size as u64 == host_page_size() => match holes.0.get() {
                Some(Some(map)) => map,
                // Still being built: the next pass looks again.
                None => return,
                Some(None) => {
                    self.hand_over = HandOverState::Not;
                    return;
                }
            },
            _ => {
                self.hand_over = HandOverState::Not;
                return;
            }
        };
        let (min, max) = handover::limits();
        let holes = Holes::of(map, &ctx.regions(), min, max);
        if holes.bytes() == 0 {
            self.hand_over = HandOverState::Not;
            return;
        }
        // Before the first call: a fault worker can meet the first page at once.
        let holes = Arc::clone(ctx.gate.handed_over.get_or_init(|| Arc::new(holes)));
        self.hand_over = match HandOver::start(uffd, holes, ctx.vm_id) {
            Ok(started) => HandOverState::Started(started),
            Err(error) => {
                warn!(
                    target: "uffd",
                    vm_id = %ctx.vm_id,
                    error = %format!("{error:#}"),
                    "the clone's free memory stays with this server"
                );
                HandOverState::Not
            }
        };
    }
}

/// The store a recording clone reports to, and the writer that publishes it when there is one.
struct RecordingSink {
    store: Arc<WorkingSetStore>,
    persistence: Option<WorkingSetPersistence>,
}

impl VmState {
    /// The state a clone's fault handler starts from, at `started`, right after its
    /// handshake, and the store it replays from. The one constructor an admitted clone's
    /// state goes through.
    fn for_clone(
        vm_id: &str,
        working_set: CloneWorkingSet,
        started: std::time::Instant,
    ) -> (Self, Option<Arc<WorkingSetStore>>) {
        let CloneWorkingSet {
            store,
            persistence,
            record_window,
            replay_limit,
            progress,
        } = working_set;
        let state = VmState {
            fault_count: 0,
            routing: FaultRouting::default(),
            fault_around: FaultAroundStats::default(),
            parked_faults: ParkedFaults::default(),
            removed: RemovedPages::default(),
            given_back: GivenBackStats::default(),
            hole_zero_filled: 0,
            zero_page_refused: false,
            replaying: false,
            read_batch: READ_BATCH,
            hand_over: HandOverState::default(),
            fault_workers: None,
            replay_progress: progress,
            replay_limit,
            recorded: store
                .as_deref()
                .filter(|_| !record_window.is_zero())
                .and_then(WorkingSetStore::admit_recorder),
            recording_sink: store.as_ref().map(|store| RecordingSink {
                store: Arc::clone(store),
                persistence,
            }),
            // Anchored here, right after the handshake: the window is measured from the
            // moment this clone could first fault, not from server startup. A window the
            // clock cannot represent (checked_add overflow) means unbounded recording.
            record_until: started.checked_add(record_window),
            service_ended: None,
            started,
            trace: FaultTrace::from_env(vm_id, started),
        };
        (state, store)
    }

    /// End this clone's recording at `now`: once its window has closed, or at exit
    /// (`at_exit`) whether or not it has. A recording counts toward the bound only when its
    /// window closed ([`WorkingSetStore::finish_recording`]); merging at the close, not only at
    /// exit, publishes it while the clone keeps running (#955). An unbounded window
    /// (`record_until` is `None`) closes at exit after [`DEFAULT_PREFETCH_RECORD_WINDOW`].
    fn finish_recording(&mut self, vm_id: &str, now: std::time::Instant, at_exit: bool) {
        let now = if at_exit {
            self.service_ended.unwrap_or(now)
        } else {
            now
        };
        let completed = match self.record_until {
            Some(deadline) => now >= deadline,
            None => {
                at_exit
                    && now.saturating_duration_since(self.started) >= DEFAULT_PREFETCH_RECORD_WINDOW
            }
        };
        if !(completed || at_exit) {
            return;
        }
        let Some(sink) = self.recording_sink.as_ref() else {
            return;
        };
        let Some(observed) = self.recorded.take() else {
            // Recorded already, at its window's close. If the sidecar was busy then, no tick
            // may come before this clone's handler ends: retry here, or the recording stays
            // only in memory.
            if at_exit {
                if let Some(persistence) = &sink.persistence {
                    persistence.retry_if_unpublished(vm_id);
                }
            }
            return;
        };
        let elapsed_open = match self.record_until {
            Some(deadline) => now.min(deadline).saturating_duration_since(self.started),
            None => now.saturating_duration_since(self.started),
        };
        let covered = super::working_set::covered_tiers(elapsed_open, completed);
        match &sink.persistence {
            Some(persistence) => persistence.finish(vm_id, observed, covered),
            None => {
                sink.store.finish_recording(&observed, covered);
            }
        }
    }

    /// Stop and join the fault workers, and add the holes they filled to
    /// `hole_zero_filled`, so the exit line counts the handler's and the workers' fills. The
    /// join comes first: a worker can fill a page, wake the guest and only then count it,
    /// and the clone can exit in between.
    fn retire_fault_workers(&mut self) -> Option<RetiredWorkers> {
        let retired = self.fault_workers.take()?.retire();
        self.hole_zero_filled += retired.holes;
        self.routing.holes_before_hand_over += retired.holes_before_hand_over;
        Some(retired)
    }

    /// Count a fault answered with zeros, under its reason, when this handler's ioctl
    /// installed the page (`installed`). A page another populator installed first is not
    /// counted. `before_hand_over` is [`HandOverState::unfinished`] from before the ioctl.
    fn count_zero_fill(
        &mut self,
        zero: Option<ZeroReason>,
        installed: bool,
        before_hand_over: bool,
    ) {
        match zero.filter(|_| installed) {
            Some(ZeroReason::GivenBack) => self.given_back.zero_filled += 1,
            Some(ZeroReason::Hole) => {
                self.hole_zero_filled += 1;
                self.routing.holes_before_hand_over += u64::from(before_hand_over);
            }
            None => {}
        }
    }

    /// Close a parked fault's trace interval at the retry that resolved it.
    fn close_parked_trace(&mut self, parked: &ParkedFault) {
        if let (Some(t0), Some(t)) = (parked.trace_t0, self.trace.as_mut()) {
            let t1 = t.now_ns();
            t.record(parked.file_offset as u64, t0, t1);
        }
    }

    /// The recorder for a demand fault observed at `now`, with the fault's first-touch time,
    /// or `None` once the recording window has closed.
    fn fault_recorder(
        &mut self,
        now: std::time::Instant,
    ) -> Option<(&mut PageSet, super::working_set::FirstTouch)> {
        match self.record_until {
            Some(deadline) if now >= deadline => None,
            _ => {
                let stamp = super::working_set::first_touch_stamp(
                    now.saturating_duration_since(self.started),
                );
                self.recorded.as_mut().map(|set| (set, stamp))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplayStep {
    VmExited,
    RetryPending,
    Populate,
    DrainAgain,
}

fn replay_steps_after_drain(outcome: DrainOutcome) -> &'static [ReplayStep] {
    const EXITED: &[ReplayStep] = &[ReplayStep::VmExited];
    const DRAINED: &[ReplayStep] = &[ReplayStep::RetryPending, ReplayStep::Populate];
    // A full batch still gets the same parked-fault retry as an empty queue before it
    // yields. Sustained demand must not bypass a parked fault's retry or fail-closed deadline.
    const FULL: &[ReplayStep] = &[ReplayStep::RetryPending, ReplayStep::DrainAgain];
    match outcome {
        DrainOutcome::VmExited => EXITED,
        DrainOutcome::QueueDrained => DRAINED,
        DrainOutcome::BatchFull => FULL,
    }
}

/// When replay yields to the runtime.
///
/// Replay drains the fault queue before every populate call the handler makes, so a guest fault
/// never waits behind more than one of the handler's calls of speculation (the workers' copies
/// run beside the fault service). What it does once per batch is yield. A batch ends after
/// [`prefetch::CHUNK_BYTES`] of population or [`ReplayPacer::MAX_POPULATES`] populate calls,
/// whichever comes first. A populate the kernel refused and a step over a run that is given
/// back or a hole each count as a call. A fragmented recording needs the second bound: a
/// 128 GiB guest's set is millions of runs a few pages long (six clones' recordings unioned to
/// 9.4M pages in 3.09M runs), and a yield after every one of those small copies cost more than
/// the copy.
#[derive(Debug, Default)]
struct ReplayPacer {
    populates: u32,
    bytes: usize,
}

impl ReplayPacer {
    const MAX_POPULATES: u32 = 32;

    /// Count one populate call that made `bytes` resident, and say whether replay yields now.
    fn populated(&mut self, bytes: usize) -> bool {
        self.populates += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        let batch_ended =
            self.populates >= Self::MAX_POPULATES || self.bytes >= prefetch::CHUNK_BYTES;
        if batch_ended {
            *self = Self::default();
        }
        batch_ended
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplayAfterRetry {
    Populate,
    WaitForPending,
}

fn replay_after_retry(has_pending: bool) -> ReplayAfterRetry {
    if has_pending {
        ReplayAfterRetry::WaitForPending
    } else {
        ReplayAfterRetry::Populate
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultFinalizationStep {
    Kill,
    Persist,
}

fn fault_finalization_steps(failed: bool) -> &'static [FaultFinalizationStep] {
    const CLEAN: &[FaultFinalizationStep] = &[FaultFinalizationStep::Persist];
    const FAILED: &[FaultFinalizationStep] =
        &[FaultFinalizationStep::Kill, FaultFinalizationStep::Persist];
    if failed {
        FAILED
    } else {
        CLEAN
    }
}

/// Handle page faults for a single VM.
async fn handle_vm_page_faults(
    vm_id: String,
    uffd: Uffd,
    mappings: Vec<GuestRegionUffdMapping>,
    source: Arc<PageSource>,
    working_set: CloneWorkingSet,
    mem_size: usize,
    peer: &PeerVmm,
) -> Result<()> {
    let page_size = mappings.first().map(|m| m.page_size).unwrap_or(4096);
    let page_mask = !(page_size - 1);

    info!(
        target: "uffd",
        vm_id = %vm_id,
        page_size,
        "page fault handler started"
    );

    let uffd_fd = uffd.as_raw_fd();
    // SAFETY: `uffd_fd` is live for this scope and F_SETFL changes only its status flags.
    unsafe {
        let flags = libc::fcntl(uffd_fd, libc::F_GETFL);
        libc::fcntl(uffd_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    // Before the first fault is read.
    if register_write_tracking(&uffd, &mappings, &source)? {
        info!(
            target: "uffd",
            vm_id = %vm_id,
            regions = mappings.len(),
            "tracking this clone's writes with write-protect faults"
        );
    }

    let async_uffd = register_uffd(uffd).context("creating AsyncFd for UFFD")?;
    // Firecracker keeps its own UFFD reference for the VMM's lifetime, and this handler
    // owns another one. Consequently, a normal VMM exit does not make OUR UFFD readable
    // or close it: the pidfd is the only authoritative lifetime signal.
    let async_peer_pidfd =
        register_peer_pidfd(&peer.pidfd).context("registering peer VMM pidfd with the reactor")?;

    let gate = Arc::new(ReplayGate::default());
    let ctx = VmContext {
        vm_id: &vm_id,
        mappings: &mappings,
        source: &source,
        page_size,
        page_mask,
        mem_size,
        gate: &gate,
    };
    if let PageSource::Copy { fault_around, .. } = ctx.source {
        match ctx.fault_around() {
            Some((granule, _)) => info!(
                target: "uffd",
                vm_id = %vm_id,
                fault_around_bytes = granule,
                "fault-around is on for this clone"
            ),
            None if *fault_around != 0 => warn!(
                target: "uffd",
                vm_id = %vm_id,
                fault_around_bytes = *fault_around,
                page_size,
                "fault-around does nothing for this clone: its own pages are already that large"
            ),
            None => {}
        }
    }
    let (mut state, working_set) =
        VmState::for_clone(&vm_id, working_set, std::time::Instant::now());
    // After the state, so the trace origin exists; dropped with the state at the end of this
    // function, which joins the workers. A clone whose writes are tracked gets none: a worker
    // installs pages writable.
    if ctx.tracker().is_none() {
        state.fault_workers = FaultWorkers::start(
            async_uffd.get_ref(),
            &source,
            &ctx,
            state.trace.as_ref().map(|trace| trace.origin),
        );
    }

    // Before the first fault is answered, when the hole map is there already.
    state.hand_over_free_memory(&ctx, async_uffd.get_ref());

    let served = replay_then_serve(
        &ctx,
        &async_uffd,
        &async_peer_pidfd,
        peer.pid,
        &mut state,
        working_set.as_deref(),
    )
    .await;
    // A vCPU that meets the marker of [`ReplayGate::is_there`] ends the VMM, and the loop can
    // see that exit before the refused copy.
    let result = served.and_then(|()| gate.pool_had_a_page(page_size));

    state
        .service_ended
        .get_or_insert_with(std::time::Instant::now);
    let mut persisted = false;
    for step in fault_finalization_steps(result.is_err()) {
        match step {
            FaultFinalizationStep::Kill => {
                let error = result
                    .as_ref()
                    .expect_err("failed finalization has an error");
                error!(
                    target: "uffd",
                    vm_id = %vm_id,
                    peer_pid = peer.pid,
                    peer_alive = PeerVmm::still_runs(&peer.pidfd),
                    error = ?error,
                    "clone's UFFD service FAILED — killing its VMM before persistence"
                );
                // Before the kill: the clone reads the reason when it has reaped its VMM. A VMM
                // that exited by itself is not this server's failure, unless a marker ended it.
                if PeerVmm::still_runs(&peer.pidfd) || gate.pool_had_a_page(page_size).is_err() {
                    peer.record_failure(&format!("{error:#}")).await;
                }
                peer.kill_now(&format!("{error:#}"));
            }
            FaultFinalizationStep::Persist => {
                assert!(!persisted, "working-set persistence runs exactly once");
                persisted = true;
                state.finish_recording(&vm_id, std::time::Instant::now(), true);
            }
        }
    }

    result
}

async fn replay_then_serve(
    ctx: &VmContext<'_>,
    async_uffd: &AsyncFd<Uffd>,
    async_peer_pidfd: &AsyncFd<PidfdRef<'_>>,
    peer_pid: u32,
    state: &mut VmState,
    working_set: Option<&WorkingSetStore>,
) -> Result<()> {
    // A clone whose writes are tracked replays nothing: replay installs pages writable.
    if let Some(store) = working_set.filter(|_| ctx.tracker().is_none()) {
        let recorded = store.to_prefetch_ordered();
        if recorded.iter().any(|tier| !tier.is_empty())
            && replay_working_set(ctx, async_uffd, recorded, state).await? == Replay::Exited
        {
            log_clone_finished(ctx, state, "clone exited during working-set replay");
            return Ok(());
        }
    }

    serve_faults(ctx, async_uffd, async_peer_pidfd, peer_pid, state).await
}

/// What keeps a replay worker's copy and the handler's reading of a balloon REMOVE apart.
///
/// Reading a REMOVE lets the kernel zap the range and then accept copies into it again. A
/// worker that checked a job before the REMOVE was read and copied after the zap would install
/// the snapshot's bytes in memory the guest gave back, which the handler answers with zeros
/// ([`RemovedPages`]). So the handler holds `READING` while it reads an event and, for a
/// REMOVE, records the range and bumps `generation`; a worker holds a copier count from its
/// check of a job's generation through one copy, and skips a job whose generation is stale.
/// The two exclude each other: the handler waits for the copies in flight to finish before it
/// reads, and a worker that finds `READING` set waits until it is clear.
///
/// Fast path is one lock-free atomic CAS with zero syscalls; contended callers park immediately
/// via process-private `FUTEX_WAIT_BITSET_PRIVATE` on separate reader and copier bitsets so a
/// wakeup for the handler can never wake a copier instead, and waiting threads burn 0 CPU while
/// the holder runs a blocking `UFFDIO_COPY` or `read_events` syscall or is preempted (spinning
/// burned 25-28 CPU-ms/start at 700-775 starts/s on a 192-core host).
#[derive(Debug, Default)]
pub(crate) struct ReplayGate {
    generation: std::sync::atomic::AtomicU64,
    /// Packed state word:
    /// - bit 31 (`READING`): a reader owns or is draining active copiers.
    /// - bit 30 (`READER_WAITING`): a reader is parked on `BIT_READER` waiting for copiers == 0.
    /// - bit 29 (`COPIERS_WAITING`): copiers (or a second reader) are parked on `BIT_COPIER`
    ///   waiting for `READING` to clear.
    /// - bits 0..29 (`COPIER_MASK`): count of active copiers.
    state: std::sync::atomic::AtomicU32,
    /// The holes that are handed to the kernel, set before the first of them is
    /// ([`super::handover`]). A page of these can turn out not to be in the userfaultfd.
    handed_over: std::sync::OnceLock<Arc<Holes>>,
    /// Whether [`Self::is_there`] found a page missing, which ends the clone.
    pool_empty: std::sync::Mutex<bool>,
}

impl ReplayGate {
    const READING: u32 = 1 << 31;
    const READER_WAITING: u32 = 1 << 30;
    const COPIERS_WAITING: u32 = 1 << 29;
    const COPIER_MASK: u32 = (1 << 29) - 1;
    const BIT_READER: u32 = 1 << 0;
    const BIT_COPIER: u32 = 1 << 1;

    /// Whether the kernel answers the hole at `offset`, and how many bytes from there, up to
    /// `len`, get the same answer.
    fn handed_over_run(&self, offset: usize, len: usize) -> (bool, usize) {
        match self.handed_over.get() {
            Some(holes) => holes.run_at(offset, len),
            None => (false, len),
        }
    }

    /// Whether the hugetlb page at `page`, whose copy was refused with `EEXIST`, is there.
    ///
    /// The kernel refuses with `EEXIST` also when the pool has no page to copy into
    /// (`hugetlb_mfill_atomic_pte`, which takes the page table entry it has just made for
    /// another thread's page). Taken for a page that is there, the vCPU was woken, faulted
    /// again and got the same answer, 70,000 times a second and without end (#3108).
    ///
    /// A poison marker needs no page, and the kernel refuses to put one over anything. So
    /// `EEXIST` for the marker means the page is there, and a marker that went in means it
    /// was not. That clone has to end. The marker wakes nobody, and once one is in, no copy
    /// of this clone counts as there: a vCPU that was woken would meet the marker.
    ///
    /// A vCPU that is running and first touches the page after that meets it too, and
    /// Firecracker exits on the SIGBUS. The clone is ending either way, and its fcvm waits for
    /// the reason after such an exit (`failure::reason_after_exit`, #3137). `PAGEMAP_SCAN` would
    /// put nothing in the guest, but it reads the entry without the page table lock and can
    /// find it empty while the kernel migrates the page, which would end a healthy clone.
    fn is_there(&self, uffd: &Uffd, page: usize, page_size: usize) -> userfaultfd::Result<bool> {
        let mut pool_empty = self
            .pool_empty
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *pool_empty {
            return Ok(false);
        }
        match crate::uffd::protect::poison_without_waking(uffd, page, page_size) {
            Ok(()) => {
                *pool_empty = true;
                drop(pool_empty);
                failpoint::hit("uffd.marker_placed");
                Ok(false)
            }
            Err(error) => match prefetch::errno_of(&error) {
                // A kernel before 6.6 has no poison markers. There the refused copy is taken
                // at its word.
                Some(libc::EEXIST | libc::EINVAL | libc::ENOTTY) => Ok(true),
                _ => Err(error),
            },
        }
    }

    /// The error of a clone in which [`Self::is_there`] found a page missing.
    fn pool_had_a_page(&self, page_size: usize) -> Result<()> {
        let pool_empty = *self
            .pool_empty
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if pool_empty {
            let refused = userfaultfd::Error::PartiallyCopied(-(libc::ENOMEM as isize) as usize);
            return Err(copy_failed(&refused, page_size));
        }
        Ok(())
    }

    /// `outcome` of the fault on `page`, which is at `offset` of the memory file.
    ///
    /// An event for a page outside the userfaultfd is consumed, and the thread behind it can be
    /// one that the unregister call left asleep (`handover::unregister`): nothing else wakes it.
    /// It is woken only when the page was handed over. The kernel would answer any other page
    /// with zeros, and the guest would lose what it held, so that is an error and the thread
    /// stays asleep.
    fn checked(
        &self,
        outcome: FaultOutcome,
        offset: usize,
        uffd: &Uffd,
        page: usize,
        page_size: usize,
    ) -> Result<FaultOutcome> {
        if matches!(outcome, FaultOutcome::Unregistered) {
            ensure!(
                self.handed_over_run(offset, 1).0,
                "the page at file offset {offset} is not in the clone's userfaultfd"
            );
            uffd.wake(page as *mut std::ffi::c_void, page_size)
                .with_context(|| format!("waking the thread at 0x{page:x}, outside the uffd"))?;
        }
        Ok(outcome)
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn copiers(&self) -> u32 {
        self.state.load(Ordering::SeqCst) & Self::COPIER_MASK
    }

    #[cfg(test)]
    fn is_reading(&self) -> bool {
        self.state.load(Ordering::SeqCst) & Self::READING != 0
    }

    /// Bump when a REMOVE was recorded.
    fn removed(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Hold while reading an event and recording a REMOVE. Returns once no copy is in flight;
    /// a worker that arrives meanwhile parks until the read finishes.
    fn reading(&self) -> ReadingGuard<'_> {
        // Marked only once it has to wait.
        let mut waits = None;
        // Phase 1: acquire the exclusive READING bit.
        loop {
            let s = self.state.load(Ordering::Acquire);
            if s & Self::READING == 0 {
                if self
                    .state
                    .compare_exchange_weak(
                        s,
                        s | Self::READING,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    break;
                }
                continue;
            }
            let expected = if s & Self::COPIERS_WAITING == 0 {
                if self
                    .state
                    .compare_exchange_weak(
                        s,
                        s | Self::COPIERS_WAITING,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_err()
                {
                    continue;
                }
                s | Self::COPIERS_WAITING
            } else {
                s
            };
            waits.get_or_insert_with(|| stall::enter(stall::Call::Gate));
            futex_wait_bitset(&self.state, expected, Self::BIT_COPIER);
        }

        // Phase 2: wait for active copiers to drain to 0. Because READING is set, no new
        // copier can increment COPIER_MASK.
        loop {
            let s = self.state.load(Ordering::Acquire);
            if s & Self::COPIER_MASK == 0 {
                return ReadingGuard(self);
            }
            let expected = if s & Self::READER_WAITING == 0 {
                if self
                    .state
                    .compare_exchange_weak(
                        s,
                        s | Self::READER_WAITING,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_err()
                {
                    continue;
                }
                s | Self::READER_WAITING
            } else {
                s
            };
            waits.get_or_insert_with(|| stall::enter(stall::Call::Gate));
            futex_wait_bitset(&self.state, expected, Self::BIT_READER);
        }
    }

    /// Hold from the check of a job's generation through one copy. Returns once the handler is
    /// not reading.
    fn copying(&self) -> CopyingGuard<'_> {
        loop {
            let s = self.state.load(Ordering::Acquire);
            if s & Self::READING == 0 {
                debug_assert!((s & Self::COPIER_MASK) < Self::COPIER_MASK);
                if self
                    .state
                    .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    return CopyingGuard(self);
                }
                continue;
            }
            let expected = if s & Self::COPIERS_WAITING == 0 {
                if self
                    .state
                    .compare_exchange_weak(
                        s,
                        s | Self::COPIERS_WAITING,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_err()
                {
                    continue;
                }
                s | Self::COPIERS_WAITING
            } else {
                s
            };
            futex_wait_bitset(&self.state, expected, Self::BIT_COPIER);
        }
    }
}

fn futex_wait_bitset(atom: &std::sync::atomic::AtomicU32, expected: u32, bitset: u32) {
    // SAFETY: `atom` is a valid aligned `u32` for the duration of the syscall;
    // `FUTEX_WAIT_BITSET_PRIVATE` with null timeout reads `*atom` and parks only if it equals
    // `expected`, returning on wakeup, `EAGAIN`, or `EINTR` (all handled by the caller's loop).
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            atom as *const std::sync::atomic::AtomicU32 as *const u32,
            libc::FUTEX_WAIT_BITSET | libc::FUTEX_PRIVATE_FLAG,
            expected,
            std::ptr::null::<libc::timespec>(),
            std::ptr::null::<u32>(),
            bitset,
        );
    }
}

fn futex_wake_bitset(atom: &std::sync::atomic::AtomicU32, count: i32, bitset: u32) {
    // SAFETY: `atom` is a valid aligned `u32`; `FUTEX_WAKE_BITSET_PRIVATE` wakes up to `count`
    // process-private waiters parked with a matching `bitset`.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            atom as *const std::sync::atomic::AtomicU32 as *const u32,
            libc::FUTEX_WAKE_BITSET | libc::FUTEX_PRIVATE_FLAG,
            count,
            std::ptr::null::<libc::timespec>(),
            std::ptr::null::<u32>(),
            bitset,
        );
    }
}

/// The handler's hold on the [`ReplayGate`].
struct ReadingGuard<'a>(&'a ReplayGate);

impl Drop for ReadingGuard<'_> {
    fn drop(&mut self) {
        let prev = self.0.state.fetch_and(
            !(ReplayGate::READING | ReplayGate::READER_WAITING | ReplayGate::COPIERS_WAITING),
            Ordering::Release,
        );
        debug_assert_eq!(
            prev & ReplayGate::COPIER_MASK,
            0,
            "copier entered while reading guard was held"
        );
        if prev & ReplayGate::COPIERS_WAITING != 0 {
            futex_wake_bitset(&self.0.state, i32::MAX, ReplayGate::BIT_COPIER);
        }
    }
}

/// A worker's hold on the [`ReplayGate`].
struct CopyingGuard<'a>(&'a ReplayGate);

impl Drop for CopyingGuard<'_> {
    fn drop(&mut self) {
        loop {
            let s = self.0.state.load(Ordering::Relaxed);
            debug_assert!((s & ReplayGate::COPIER_MASK) >= 1, "copier count underflow");
            let wake_reader =
                (s & ReplayGate::COPIER_MASK) == 1 && (s & ReplayGate::READER_WAITING) != 0;
            let next = if wake_reader {
                (s - 1) & !ReplayGate::READER_WAITING
            } else {
                s - 1
            };
            if self
                .0
                .state
                .compare_exchange_weak(s, next, Ordering::Release, Ordering::Relaxed)
                .is_ok()
            {
                if wake_reader {
                    futex_wake_bitset(&self.0.state, i32::MAX, ReplayGate::BIT_READER);
                }
                break;
            }
        }
    }
}

/// One run of recorded pages for a replay worker to copy: a place in the clone, a place in
/// the snapshot, a length of at most [`ReplayWorkers::COPY_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReplayRun {
    host_addr: usize,
    file_offset: u64,
    len: usize,
}

impl ReplayRun {
    fn segment(&self) -> prefetch::Segment {
        prefetch::Segment {
            host_addr: self.host_addr,
            file_offset: self.file_offset,
            len: self.len,
        }
    }
}

/// A batch of runs for one worker, and the [`ReplayGate`] generation they were planned under.
/// A recorded set is millions of runs a few pages long, so a job holds up to
/// [`ReplayWorkers::RUNS_PER_JOB`] of them, or one chunk of bytes: one queue slot, one wake of
/// the handler and one outcome per batch, not per run.
#[derive(Debug)]
struct ReplayJob {
    runs: Vec<ReplayRun>,
    generation: u64,
}

/// What a replay worker did with one job.
enum ReplayOutcome {
    /// The job's pages are resident, bar the ones that already were.
    Done { populated: usize },
    /// The kernel refused a copy and the REMOVE behind it was not read in time: the rest of
    /// the job faults on demand.
    Refused { populated: usize },
    /// The job was planned before a REMOVE the handler has since read. `rest` is what the
    /// worker had not copied, for the handler to re-plan.
    Stale { populated: usize, rest: ReplayJob },
    /// The clone's mm is gone.
    VmGone,
}

/// Where a memory server's replay pool lives: started the first time a clone replays, then
/// shared by every clone the server handles ([`ReplayPool`]).
pub(crate) struct ReplayPoolSlot {
    threads: usize,
    pool: std::sync::Mutex<Option<Arc<ReplayPool>>>,
}

impl ReplayPoolSlot {
    pub(crate) fn new(threads: usize) -> Self {
        Self {
            threads,
            pool: std::sync::Mutex::new(None),
        }
    }

    /// The pool, started on the first call. `None` for one thread, where the handler copies
    /// alone, and when the pool could not be started: that is logged, the clone's handler
    /// copies alone, and the next clone tries again.
    fn pool(&self, snapshot: &Arc<memmap2::Mmap>, vm_id: &str) -> Option<Arc<ReplayPool>> {
        if self.threads <= 1 {
            return None;
        }
        let mut slot = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pool) = slot.as_ref() {
            return Some(Arc::clone(pool));
        }
        match ReplayPool::start(self.threads, Arc::clone(snapshot)) {
            Ok(pool) => {
                info!(
                    target: "uffd",
                    vm_id = %vm_id,
                    replay_threads = pool.threads(),
                    "started this server's replay pool"
                );
                *slot = Some(Arc::clone(&pool));
                Some(pool)
            }
            Err(error) => {
                warn!(
                    target: "uffd",
                    vm_id = %vm_id,
                    error = %format!("{error:#}"),
                    "the replay pool could not start; the handler copies alone"
                );
                None
            }
        }
    }
}

/// A clone's share of a [`ReplayPool`]: its own userfaultfd, its own gate, and where the
/// outcomes of its jobs go. A job is copied with the lane it was queued on, so it carries its
/// clone's userfaultfd and is checked against its clone's generation, whatever else the pool
/// is copying.
struct Lane {
    id: u64,
    /// A duplicate of the clone's userfaultfd, one per clone. It closes when the last holder
    /// of the lane drops it: the clone's [`ReplayWorkers`], the lane's entry in the pool, or a
    /// worker in the middle of one of its jobs.
    uffd: Uffd,
    gate: Arc<ReplayGate>,
    vm_id: String,
    page_size: usize,
    /// Set when the clone's [`ReplayWorkers`] is dropped, or when a worker found the clone's
    /// VMM gone: no further copy starts for the lane, and its jobs that come up are discarded.
    stop: std::sync::atomic::AtomicBool,
    /// Signalled each time a worker takes one of the lane's jobs: room in its queue.
    room: tokio::sync::Notify,
    results: tokio::sync::mpsc::UnboundedSender<ReplayOutcome>,
}

/// A lane's queued jobs, held in the pool.
struct LaneQueue {
    lane: Arc<Lane>,
    jobs: std::collections::VecDeque<ReplayJob>,
    /// The lane's id is in the pool's ring.
    in_ring: bool,
}

#[derive(Default)]
struct PoolState {
    /// The lanes with queued jobs, each once, in the order workers take from them.
    ring: std::collections::VecDeque<u64>,
    lanes: std::collections::HashMap<u64, LaneQueue>,
    next_lane: u64,
    shutdown: bool,
}

struct PoolShared {
    state: std::sync::Mutex<PoolState>,
    wake: std::sync::Condvar,
    /// The snapshot mapping, shared with the server, so a worker never copies out of an
    /// unmapped snapshot whatever order the server, the clones and the pool are dropped in.
    snapshot: Arc<memmap2::Mmap>,
    /// Jobs one lane may hold queued: [`ReplayWorkers::QUEUE_PER_WORKER`] per thread, the
    /// bound one clone's own queue had when each clone had its own threads.
    lane_jobs: usize,
}

impl PoolShared {
    fn lock(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next job, round-robin between lanes: the front lane gives one job and goes to the
    /// back of the ring if it has more. `None` once the pool shuts down.
    fn next_job(&self) -> Option<(Arc<Lane>, ReplayJob)> {
        let mut state = self.lock();
        loop {
            if state.shutdown {
                return None;
            }
            let pool = &mut *state;
            while let Some(id) = pool.ring.pop_front() {
                // A lane that left the pool may still be named in the ring.
                let Some(queue) = pool.lanes.get_mut(&id) else {
                    continue;
                };
                let Some(job) = queue.jobs.pop_front() else {
                    queue.in_ring = false;
                    continue;
                };
                if queue.jobs.is_empty() {
                    queue.in_ring = false;
                } else {
                    pool.ring.push_back(id);
                }
                return Some((Arc::clone(&queue.lane), job));
            }
            state = self.wake.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// The threads every copy-mode clone of one memory server replays on ([`ReplayThreads`]).
///
/// Started once, the first time a clone replays ([`ReplayPoolSlot`]), and shared by every
/// clone after it: a clone opens a [`Lane`] and its handler queues jobs on it
/// ([`ReplayWorkers`]). Starting threads for every clone cost the serve process its
/// `mmap_lock` (stacks and malloc arenas mapped at spawn and unmapped at exit) and the
/// host's `tasklist_lock`: 1035 ms of lock wait per clone with 512 clones starting at once.
///
/// Workers take jobs round-robin between lanes, so a clone that starts replaying while
/// others are waits behind one job of each, not behind every job queued. Each lane holds at
/// most [`PoolShared::lane_jobs`] queued jobs, so one clone alone can keep every thread busy.
pub(crate) struct ReplayPool {
    shared: Arc<PoolShared>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl ReplayPool {
    fn start(threads: usize, snapshot: Arc<memmap2::Mmap>) -> Result<Arc<Self>> {
        let shared = Arc::new(PoolShared {
            state: std::sync::Mutex::new(PoolState::default()),
            wake: std::sync::Condvar::new(),
            snapshot,
            lane_jobs: threads * ReplayWorkers::QUEUE_PER_WORKER,
        });
        let mut pool = Self {
            shared,
            handles: Vec::with_capacity(threads),
        };
        for index in 0..threads {
            let shared = Arc::clone(&pool.shared);
            let handle = std::thread::Builder::new()
                .name(format!("fcvm-replay-{index}"))
                .spawn(move || replay_pool_worker(&shared))
                .context("spawning a replay pool thread")?;
            // A failed spawn drops the pool, which stops and joins the threads started.
            pool.handles.push(handle);
        }
        Ok(Arc::new(pool))
    }

    fn threads(&self) -> usize {
        self.handles.len()
    }

    #[cfg(test)]
    fn thread_ids(&self) -> Vec<std::thread::ThreadId> {
        self.handles.iter().map(|h| h.thread().id()).collect()
    }

    /// Open a lane for one clone: a duplicate of its userfaultfd and its gate.
    fn lane(
        self: &Arc<Self>,
        uffd: &Uffd,
        vm_id: &str,
        page_size: usize,
        gate: &Arc<ReplayGate>,
    ) -> Result<ReplayWorkers> {
        use std::os::fd::AsFd;
        // F_DUPFD_CLOEXEC: a child the server spawns meanwhile must not inherit it.
        let fd = uffd
            .as_fd()
            .try_clone_to_owned()
            .context("duplicating the clone's userfaultfd for the replay pool")?;
        // SAFETY: `fd` is a userfaultfd this lane now owns.
        let uffd = unsafe { Uffd::from_raw_fd(fd.into_raw_fd()) };
        let (results_tx, results) = tokio::sync::mpsc::unbounded_channel();
        let mut state = self.shared.lock();
        let id = state.next_lane;
        state.next_lane += 1;
        let lane = Arc::new(Lane {
            id,
            uffd,
            gate: Arc::clone(gate),
            vm_id: vm_id.to_string(),
            page_size,
            stop: std::sync::atomic::AtomicBool::new(false),
            room: tokio::sync::Notify::new(),
            results: results_tx,
        });
        state.lanes.insert(
            id,
            LaneQueue {
                lane: Arc::clone(&lane),
                jobs: std::collections::VecDeque::new(),
                in_ring: false,
            },
        );
        drop(state);
        Ok(ReplayWorkers {
            pool: Arc::clone(self),
            lane,
            results,
            pending: Vec::with_capacity(ReplayWorkers::RUNS_PER_JOB),
            pending_bytes: 0,
            pending_generation: gate.generation(),
            stale: Vec::new(),
            dispatched: 0,
            reported: 0,
            runs: 0,
            populated: 0,
            refused: 0,
            requeued: 0,
            vm_gone: false,
        })
    }
}

impl Drop for ReplayPool {
    /// Stop the threads and join them. Each finishes at most the copy it is in. Nothing waits
    /// for a job still queued: every clone's handler holds the pool, so none is left.
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.wake.notify_all();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// One clone's replay on its server's [`ReplayPool`], on the handler's side.
///
/// The handler plans the segments, steps over the runs replay must not copy (given-back
/// pages, holes), copies zeros itself, keeps reading events and serving demand faults, and
/// queues the plain runs on its lane in batches ([`ReplayJob`]). The lane's queue is bounded,
/// and the handler waits for room, or for the last outcomes, together with the userfaultfd's
/// readability, so a demand fault is served while it waits. A job planned before a REMOVE the
/// handler has since read comes back and is planned again ([`ReplayGate`]).
struct ReplayWorkers {
    pool: Arc<ReplayPool>,
    lane: Arc<Lane>,
    results: tokio::sync::mpsc::UnboundedReceiver<ReplayOutcome>,
    /// Runs planned and not yet submitted: the next job, and the generation its first run
    /// was planned under.
    pending: Vec<ReplayRun>,
    pending_bytes: usize,
    pending_generation: u64,
    /// Jobs that came back stale, for the handler to re-plan.
    stale: Vec<ReplayJob>,
    dispatched: u64,
    /// Outcomes received: one for every job dispatched, unless the VMM is gone.
    reported: u64,
    runs: u64,
    populated: u64,
    refused: u64,
    requeued: u64,
    vm_gone: bool,
}

impl ReplayWorkers {
    /// Jobs queued ahead of the workers, per worker.
    const QUEUE_PER_WORKER: usize = 4;
    /// Runs in one job, at most. A job also closes at one chunk of bytes.
    const RUNS_PER_JOB: usize = 64;
    /// Bytes in one worker copy, at most, on small pages: what the handler waits for at the
    /// gate before it reads an event, so a demand fault behind a worker's copy waits for 16
    /// pages, not a 2 MiB chunk. A clone on 2 MiB hugetlb pages copies one page per piece,
    /// since `UFFDIO_COPY` takes nothing smaller than the registered page
    /// ([`PlainRuns::piece_cap`]).
    const COPY_BYTES: usize = 64 * 1024;

    /// Queue one job without waiting. `Err(job)` says the lane's queue is full: the caller
    /// waits for room.
    fn try_submit(&mut self, job: ReplayJob) -> std::result::Result<(), ReplayJob> {
        let runs = job.runs.len() as u64;
        let mut state = self.pool.shared.lock();
        let pool = &mut *state;
        let Some(queue) = pool.lanes.get_mut(&self.lane.id) else {
            unreachable!("a lane leaves the pool only when its ReplayWorkers is dropped");
        };
        if queue.jobs.len() >= self.pool.shared.lane_jobs {
            return Err(job);
        }
        queue.jobs.push_back(job);
        if !queue.in_ring {
            queue.in_ring = true;
            pool.ring.push_back(self.lane.id);
        }
        drop(state);
        self.pool.shared.wake.notify_one();
        self.dispatched += 1;
        self.runs += runs;
        Ok(())
    }

    /// Wait for room in the lane's queue while the handler keeps serving demand faults,
    /// parked ones included: a fault the kernel refused while a REMOVE was unread is retried
    /// here, as [`serve_faults`] retries it, not when the wait ends. The lane's outcomes end
    /// the wait too: a worker that found the VMM gone ends it as `VmExited`, since a VMM that
    /// has exited sends no event.
    async fn wait_for_room(
        &mut self,
        ctx: &VmContext<'_>,
        async_uffd: &AsyncFd<Uffd>,
        state: &mut VmState,
    ) -> Result<DrainOutcome> {
        self.collect();
        if self.vm_gone {
            return Ok(DrainOutcome::VmExited);
        }
        let retry_due = parked_retry_due(state);
        let outcome = tokio::select! {
            biased;
            readable = async_uffd.readable() => {
                let mut guard = readable.context("waiting for UFFD readability")?;
                let outcome = drain_events(guard.get_inner(), ctx, state)?;
                if outcome == DrainOutcome::QueueDrained {
                    guard.clear_ready();
                }
                outcome
            }
            _ = self.lane.room.notified() => DrainOutcome::QueueDrained,
            Some(reply) = worker_returned(state) => {
                if handle_worker_returns(async_uffd.get_ref(), ctx, state, vec![reply])? {
                    DrainOutcome::QueueDrained
                } else {
                    DrainOutcome::VmExited
                }
            }
            Some(outcome) = self.results.recv() => {
                self.tally(outcome);
                if self.vm_gone {
                    DrainOutcome::VmExited
                } else {
                    DrainOutcome::QueueDrained
                }
            }
            _ = retry_due => DrainOutcome::QueueDrained,
        };
        if outcome != DrainOutcome::VmExited
            && !retry_parked_faults(ctx, async_uffd.get_ref(), state)?
        {
            return Ok(DrainOutcome::VmExited);
        }
        Ok(outcome)
    }

    /// Tally the outcomes reported so far; stale jobs wait in `stale` for the handler.
    fn collect(&mut self) {
        while let Ok(outcome) = self.results.try_recv() {
            self.tally(outcome);
        }
    }

    fn tally(&mut self, outcome: ReplayOutcome) {
        self.reported += 1;
        match outcome {
            ReplayOutcome::Done { populated } => self.populated += populated as u64,
            ReplayOutcome::Refused { populated } => {
                self.populated += populated as u64;
                self.refused += 1;
            }
            ReplayOutcome::Stale { populated, rest } => {
                self.populated += populated as u64;
                self.requeued += 1;
                if !rest.runs.is_empty() {
                    self.stale.push(rest);
                }
            }
            ReplayOutcome::VmGone => self.vm_gone = true,
        }
    }

    /// Submit the runs still pending, then take an outcome for every job dispatched while
    /// still serving demand faults. The runs of a job that came back stale meanwhile are left
    /// to demand paging, as a refused copy's are: replay is a hint. Once the VMM is gone
    /// nothing is waited for: dropping `self` discards the lane's queued jobs.
    async fn finish(
        mut self,
        ctx: &VmContext<'_>,
        async_uffd: &AsyncFd<Uffd>,
        state: &mut VmState,
    ) -> Result<ReplayWorkersTally> {
        if !self.vm_gone {
            self.flush(ctx, async_uffd, state).await?;
        }
        self.collect();
        while !self.vm_gone && self.reported < self.dispatched {
            let retry_due = parked_retry_due(state);
            tokio::select! {
                biased;
                readable = async_uffd.readable() => {
                    let mut guard = readable.context("waiting for UFFD readability")?;
                    match drain_events(guard.get_inner(), ctx, state)? {
                        DrainOutcome::VmExited => self.vm_gone = true,
                        DrainOutcome::QueueDrained => guard.clear_ready(),
                        DrainOutcome::BatchFull => {}
                    }
                }
                Some(outcome) = self.results.recv() => self.tally(outcome),
                Some(reply) = worker_returned(state) => {
                    if !handle_worker_returns(async_uffd.get_ref(), ctx, state, vec![reply])? {
                        self.vm_gone = true;
                    }
                }
                _ = retry_due => {}
            }
            if !self.vm_gone && !retry_parked_faults(ctx, async_uffd.get_ref(), state)? {
                self.vm_gone = true;
            }
        }
        let stale = self.stale.len() as u64;
        Ok(ReplayWorkersTally {
            dispatched: self.dispatched,
            runs: self.runs,
            populated: self.populated,
            refused: self.refused + stale,
            requeued: self.requeued,
            vm_gone: self.vm_gone,
        })
    }

    /// Plan `[file_offset, file_offset + len)` of the snapshot at `host_addr` onto the pending
    /// job: the pages the guest has given back are left out, the rest is cut into runs of at
    /// most one chunk, and the job is submitted once it is full.
    async fn dispatch_run(
        &mut self,
        ctx: &VmContext<'_>,
        async_uffd: &AsyncFd<Uffd>,
        state: &mut VmState,
        host_addr: usize,
        file_offset: u64,
        len: usize,
    ) -> Result<()> {
        // The generation these runs are planned under, read before the split and kept across
        // the flushes between them: a flush that waits for room can read a REMOVE, and the
        // pieces still to come were split against the given-back pages before it, so the
        // flush that submits them must find them stale and plan them again.
        let planned = ctx.gate.generation();
        if self.pending.is_empty() {
            self.pending_generation = planned;
        }
        let mut plain = PlainRuns::new(host_addr, file_offset, len);
        while let Some(run) = plain.next(&state.removed, ctx.page_size) {
            self.pending_bytes += run.len;
            self.pending.push(run);
            if self.pending.len() >= Self::RUNS_PER_JOB
                || self.pending_bytes >= prefetch::CHUNK_BYTES
            {
                self.flush(ctx, async_uffd, state).await?;
                if self.vm_gone {
                    return Ok(());
                }
                self.pending_generation = planned;
            }
        }
        Ok(())
    }

    /// Submit the pending job, waiting for room while serving demand faults. A job the
    /// handler still holds when the gate's generation moves (a REMOVE was read while it
    /// waited, or while its runs were planned) is planned again against the given-back pages,
    /// never re-stamped.
    async fn flush(
        &mut self,
        ctx: &VmContext<'_>,
        async_uffd: &AsyncFd<Uffd>,
        state: &mut VmState,
    ) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut job = ReplayJob {
            runs: std::mem::replace(&mut self.pending, Vec::with_capacity(Self::RUNS_PER_JOB)),
            generation: self.pending_generation,
        };
        self.pending_bytes = 0;
        loop {
            if job.generation != ctx.gate.generation() {
                // A REMOVE was read since these runs were planned: they are planned again.
                job = split_job_against_removed(ctx, &state.removed, job);
                if job.runs.is_empty() {
                    return Ok(());
                }
            }
            match self.try_submit(job) {
                Ok(()) => return Ok(()),
                Err(returned) => {
                    job = returned;
                    if self.wait_for_room(ctx, async_uffd, state).await? == DrainOutcome::VmExited {
                        self.vm_gone = true;
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Re-plan the jobs that came back stale: each is split again against the given-back
    /// pages and its plain runs are submitted under the current generation.
    async fn replan_stale(
        &mut self,
        ctx: &VmContext<'_>,
        async_uffd: &AsyncFd<Uffd>,
        state: &mut VmState,
    ) -> Result<()> {
        let stale = std::mem::take(&mut self.stale);
        for job in stale {
            for run in job.runs {
                self.dispatch_run(
                    ctx,
                    async_uffd,
                    state,
                    run.host_addr,
                    run.file_offset,
                    run.len,
                )
                .await?;
                if self.vm_gone {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// Resolves when the next round of parked-fault retries is due, never while nothing is
/// parked. The handler's waits select on it so a parked fault is retried on time.
fn parked_retry_due(state: &VmState) -> impl std::future::Future<Output = ()> {
    let pause = (!state.parked_faults.is_empty()).then(|| state.parked_faults.retry_pause());
    async move {
        match pause {
            Some(pause) => pause.wait().await,
            None => std::future::pending::<()>().await,
        }
    }
}

impl Drop for ReplayWorkers {
    /// Every path out of a clone's replay ends here: the lane leaves the pool, with every job
    /// still queued on it, and `stop` keeps a worker inside one of its jobs from starting
    /// another copy. Nothing waits: a queued job would wait MAX_PARKED_WAIT for a copy that a
    /// REMOVE nobody reads now refuses, and no other clone's job may wait behind it. The
    /// lane, with the userfaultfd it duplicated, goes when that worker lets go of it.
    fn drop(&mut self) {
        self.lane.stop.store(true, Ordering::Release);
        let left = self.pool.shared.lock().lanes.remove(&self.lane.id);
        drop(left);
    }
}

/// Test only: a run at this file offset panics in the worker that copies it.
#[cfg(test)]
const PANICKING_RUN: u64 = u64::MAX - 0xfff;

/// One pool thread: take the next job, copy it with its lane, report on its lane.
fn replay_pool_worker(shared: &PoolShared) {
    let source = prefetch::Source::Copy(&shared.snapshot[..]);
    while let Some((lane, job)) = shared.next_job() {
        lane.room.notify_one();
        if lane.stop.load(Ordering::Acquire) {
            continue;
        }
        // A job that panics is reported refused, so its handler is not left waiting for an
        // outcome and the pool keeps its thread.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            copy_replay_job(&lane, &source, job)
        }))
        .unwrap_or_else(|_| {
            warn!(
                target: "uffd",
                vm_id = %lane.vm_id,
                "a replay job panicked; its runs fault on demand"
            );
            ReplayOutcome::Refused { populated: 0 }
        });
        if matches!(outcome, ReplayOutcome::VmGone) {
            lane.stop.store(true, Ordering::Release);
        }
        let _ = lane.results.send(outcome);
    }
}

/// Copy one job's runs into its lane's clone under that clone's gate, each copy after a check
/// of the generation the job was planned under.
fn copy_replay_job(lane: &Lane, source: &prefetch::Source<'_>, job: ReplayJob) -> ReplayOutcome {
    let mut populated = 0usize;
    for (index, run) in job.runs.iter().enumerate() {
        #[cfg(test)]
        if run.file_offset == PANICKING_RUN {
            panic!("the test's panicking run");
        }
        let segment = run.segment();
        let mut done = 0usize;
        let mut refused_since: Option<std::time::Instant> = None;
        while done < run.len {
            // The clone's replay ended: no further copy, refused retries included.
            if lane.stop.load(Ordering::Acquire) {
                return ReplayOutcome::Refused { populated };
            }
            // Held from the check through the copy: the handler reads no event meanwhile,
            // so a REMOVE cannot be read between the two ([`ReplayGate`]).
            let copying = lane.gate.copying();
            // Planned before a REMOVE the handler has since read: the rest of the job
            // may hold pages the guest gave back. The handler re-plans it.
            if job.generation != lane.gate.generation() {
                drop(copying);
                return stale_from(&job, index, done, populated);
            }
            let copied = prefetch::populate_chunk_counted(
                &lane.uffd,
                source,
                &segment,
                done,
                lane.page_size,
                &lane.vm_id,
            );
            drop(copying);
            match copied {
                Ok(progress) => {
                    done += progress.advanced;
                    populated += progress.populated;
                    refused_since = None;
                }
                Err(prefetch::Stop::VmGone) => return ReplayOutcome::VmGone,
                Err(prefetch::Stop::Refused) => {
                    // A zero-progress EAGAIN: a REMOVE is queued and unread. Once the
                    // handler reads it, either the generation moves and this job is stale,
                    // or the job was planned after the read and the refusal clears when the
                    // balloon's thread finishes a moment later. So the copy is retried, a
                    // millisecond apart, until it lands or the generation moves; a refusal
                    // nothing clears within MAX_PARKED_WAIT leaves the rest of the job to
                    // demand paging.
                    let refused_at = *refused_since.get_or_insert_with(std::time::Instant::now);
                    if refused_at.elapsed() >= MAX_PARKED_WAIT {
                        return ReplayOutcome::Refused { populated };
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }
    ReplayOutcome::Done { populated }
}

/// The stale outcome for a job whose run `index` was copied up to `done` bytes: the rest of
/// that run and every run after it go back to the handler.
fn stale_from(job: &ReplayJob, index: usize, done: usize, populated: usize) -> ReplayOutcome {
    let mut rest = Vec::with_capacity(job.runs.len() - index);
    let current = job.runs[index];
    if done < current.len {
        rest.push(ReplayRun {
            host_addr: current.host_addr.saturating_add(done),
            file_offset: current.file_offset.saturating_add(done as u64),
            len: current.len - done,
        });
    }
    rest.extend_from_slice(&job.runs[index + 1..]);
    ReplayOutcome::Stale {
        populated,
        rest: ReplayJob {
            runs: rest,
            generation: job.generation,
        },
    }
}

/// What the replay workers did, once joined.
#[derive(Debug, Default, Clone, Copy)]
struct ReplayWorkersTally {
    dispatched: u64,
    runs: u64,
    populated: u64,
    refused: u64,
    requeued: u64,
    vm_gone: bool,
}

/// How a working-set replay ended.
#[derive(Debug, PartialEq, Eq)]
enum Replay {
    /// The clone exited while replay ran.
    Exited,
    /// Replay went through every planned segment. The kernel refused a populate in
    /// `refused_segments` of them, and what was left of each faults on demand.
    /// `filled_holes_mapped` is the pages replay mapped at candidate holes of a MINOR clone's
    /// backing memfd because an earlier clone had filled them.
    Finished {
        refused_segments: u64,
        filled_holes_mapped: u64,
    },
}

fn replay_should_finish_lane(ran: &Result<ReplayedSegments>) -> bool {
    matches!(ran, Ok(r) if !r.exited)
}

async fn replay_working_set(
    ctx: &VmContext<'_>,
    async_uffd: &AsyncFd<Uffd>,
    recorded: std::sync::Arc<Vec<PageSet>>,
    state: &mut VmState,
) -> Result<Replay> {
    // The copies of plain runs go to the server's replay pool when it has one, on a lane of
    // this clone's. A lane that cannot be opened is logged and the handler copies alone, as
    // every other replay failure degrades to demand paging. The lane is finished, which waits
    // for an outcome of every job queued on it, whatever the loop returns, and dropped, which
    // takes whatever is still queued on it out of the pool.
    let mut workers = match ctx.replay_pool() {
        Some(pool) => match pool.lane(async_uffd.get_ref(), ctx.vm_id, ctx.page_size, ctx.gate) {
            Ok(workers) => Some(workers),
            Err(error) => {
                warn!(target: "uffd", vm_id = %ctx.vm_id, error = %format!("{error:#}"), "could not open a lane on the replay pool; the handler copies alone");
                None
            }
        },
        None => None,
    };
    let replay_threads = workers.as_ref().map_or(1, |workers| workers.pool.threads());
    state.replaying = true;
    /// Tells the warm-up that this replay ended, on every path out.
    struct ReplayRunning(Option<Arc<crate::uffd::warmup::ReplayProgressHandle>>);
    impl Drop for ReplayRunning {
        fn drop(&mut self) {
            if let Some(progress) = &self.0 {
                progress.end();
            }
        }
    }
    let running = ReplayRunning(state.replay_progress.clone());
    if let Some(progress) = &running.0 {
        progress.begin();
    }
    let ran = replay_segments(ctx, async_uffd, recorded, state, &mut workers).await;
    if matches!(&ran, Ok(r) if r.exited) {
        state
            .service_ended
            .get_or_insert_with(std::time::Instant::now);
    }
    // A replay error enters the fail-closed path, which kills the VMM, and an exited clone
    // already stopped faulting: in both cases drop the lane without flushing or waiting for
    // outcomes. The live path finishes it.
    let tally = match workers.take() {
        Some(workers) if replay_should_finish_lane(&ran) => {
            workers.finish(ctx, async_uffd, state).await?
        }
        Some(workers) => {
            drop(workers);
            ReplayWorkersTally::default()
        }
        None => ReplayWorkersTally::default(),
    };
    state.replaying = false;
    drop(running);
    let mut ran = ran?;
    if tally.vm_gone {
        state
            .service_ended
            .get_or_insert_with(std::time::Instant::now);
        return Ok(Replay::Exited);
    }
    ran.refused += tally.refused;
    ran.bytes += tally.populated;
    info!(
        target: "uffd",
        vm_id = %ctx.vm_id,
        prefetched_pages = ran.bytes / ctx.page_size as u64,
        prefetched_mib = ran.bytes / (1024 * 1024),
        segments = ran.segments,
        refused_segments = ran.refused,
        replay_threads,
        worker_jobs = tally.dispatched,
        worker_runs = tally.runs,
        worker_populated_mib = tally.populated / (1024 * 1024),
        worker_jobs_replanned = tally.requeued,
        filled_holes_mapped = ran.filled_holes_mapped,
        hole_skipped_mib = ran.hole_skipped / (1024 * 1024),
        hole_zero_filled_pages = ran.hole_zero_filled,
        hole_written_private_pages = ran.hole_written_private,
        hole_map_at_start = ran.hole_map_at_start,
        replay_limited = ran.limited,
        hole_queries_failed = ran.hole_queries_failed,
        yields = ran.yields,
        prefetch_ms = ran.started.elapsed().as_millis(),
        demand_faults_during_replay = state.fault_count,
        working_set_key = %state
            .recording_sink
            .as_ref()
            .map_or(&WorkingSetKey::UNKEYED, |sink| sink.store.workload()),
        "replayed recorded working set"
    );
    Ok(if ran.exited {
        Replay::Exited
    } else {
        Replay::Finished {
            refused_segments: ran.refused,
            filled_holes_mapped: ran.filled_holes_mapped,
        }
    })
}

/// What one pass over the plan did, for [`replay_working_set`] to log once the workers are
/// finished.
struct ReplayedSegments {
    exited: bool,
    started: std::time::Instant,
    bytes: u64,
    segments: u64,
    refused: u64,
    filled_holes_mapped: u64,
    hole_skipped: u64,
    hole_zero_filled: u64,
    /// Of `hole_zero_filled`, the holes the write set names, given private zeros.
    hole_written_private: u64,
    hole_queries_failed: u64,
    yields: u64,
    hole_map_at_start: &'static str,
    /// Replay stopped at the clone's [`ReplayLimit`].
    limited: bool,
}

/// A cursor over the plain runs of `[file_offset, file_offset + len)`: the pages the guest has
/// given back are left out, and each run is at most [`ReplayWorkers::COPY_BYTES`], or one page
/// where the page is larger ([`Self::piece_cap`]). It plans
/// one run per call and holds five words, whatever the range: a dense 128 GiB set would be
/// 2 M runs of 64 KiB, and a planned list of them 48 MiB in the fault server. It asks for the
/// given-back pages at each call rather than borrowing them, so the caller can read events,
/// which may record a REMOVE, between two runs; a run planned after that read is planned
/// against the pages it gave back.
struct PlainRuns {
    at: usize,
    host: usize,
    left: usize,
    /// The plain stretch the cursor is inside, and how far into it the next run starts.
    stretch: usize,
    stretch_at: usize,
}

impl PlainRuns {
    fn new(host_addr: usize, file_offset: u64, len: usize) -> Self {
        Self {
            at: usize::try_from(file_offset).unwrap_or(usize::MAX),
            host: host_addr,
            left: len,
            stretch: 0,
            stretch_at: 0,
        }
    }

    /// The most a piece holds: [`ReplayWorkers::COPY_BYTES`], or one page on pages larger than
    /// that, because `UFFDIO_COPY` refuses a destination or a length that is not a whole
    /// number of the registered page (EINVAL), and a refused piece is retried for
    /// MAX_PARKED_WAIT and then left to demand paging.
    fn piece_cap(page_size: usize) -> usize {
        ReplayWorkers::COPY_BYTES.max(page_size)
    }

    fn next(&mut self, removed: &RemovedPages, page_size: usize) -> Option<ReplayRun> {
        loop {
            if self.stretch_at < self.stretch {
                let piece = (self.stretch - self.stretch_at).min(Self::piece_cap(page_size));
                let run = ReplayRun {
                    host_addr: self.host.saturating_add(self.stretch_at),
                    file_offset: self.at.saturating_add(self.stretch_at) as u64,
                    len: piece,
                };
                self.stretch_at += piece;
                return Some(run);
            }
            // The stretch is done: move past it and look at the next one.
            self.at = self.at.saturating_add(self.stretch);
            self.host = self.host.saturating_add(self.stretch);
            self.left -= self.stretch;
            self.stretch = 0;
            self.stretch_at = 0;
            if self.left == 0 {
                return None;
            }
            let (given_back, run) = removed.run_at(self.at, self.left, page_size);
            let run = run.clamp(page_size.min(self.left), self.left);
            if given_back {
                self.at = self.at.saturating_add(run);
                self.host = self.host.saturating_add(run);
                self.left -= run;
            } else {
                self.stretch = run;
            }
        }
    }
}

/// Test only: every run the cursor yields for a range.
#[cfg(test)]
fn plain_runs_collected(
    ctx: &VmContext<'_>,
    removed: &RemovedPages,
    host_addr: usize,
    file_offset: u64,
    len: usize,
) -> Vec<ReplayRun> {
    let mut plain = PlainRuns::new(host_addr, file_offset, len);
    let mut runs = Vec::new();
    while let Some(run) = plain.next(removed, ctx.page_size) {
        runs.push(run);
    }
    runs
}

/// `job` planned again: every run split against the given-back pages, under the current
/// generation.
fn split_job_against_removed(
    ctx: &VmContext<'_>,
    removed: &RemovedPages,
    job: ReplayJob,
) -> ReplayJob {
    let mut runs = Vec::with_capacity(job.runs.len());
    for run in job.runs {
        let mut plain = PlainRuns::new(run.host_addr, run.file_offset, run.len);
        while let Some(piece) = plain.next(removed, ctx.page_size) {
            runs.push(piece);
        }
    }
    ReplayJob {
        runs,
        generation: ctx.gate.generation(),
    }
}

/// [`drain_events`] when the userfaultfd is readable, nothing otherwise: the replay loop asks
/// before every chunk it plans, and with workers copying, a drain that finds nothing would
/// still stop them at the gate for the length of a read. One `poll` syscall answers instead.
fn drain_if_readable(
    uffd: &Uffd,
    ctx: &VmContext<'_>,
    state: &mut VmState,
) -> Result<DrainOutcome> {
    let mut readiness = libc::pollfd {
        fd: uffd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if !finish_worker_returns(uffd, ctx, state)? {
        return Ok(DrainOutcome::VmExited);
    }
    // SAFETY: one initialised pollfd on a userfaultfd this handler owns; a zero timeout.
    let ready = unsafe { libc::poll(&mut readiness, 1, 0) };
    if ready < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            return Ok(DrainOutcome::QueueDrained);
        }
        return Err(error).context("polling the userfaultfd before a replay chunk");
    }
    if ready == 0 {
        return Ok(DrainOutcome::QueueDrained);
    }
    drain_events(uffd, ctx, state)
}

/// The replay loop: plan the recorded set (split by first-touch tier), step over what must not
/// be copied, hand plain runs to `workers` when there are any, copy the rest here, and drain
/// demand faults before every populate call.
async fn replay_segments(
    ctx: &VmContext<'_>,
    async_uffd: &AsyncFd<Uffd>,
    recorded: std::sync::Arc<Vec<PageSet>>,
    state: &mut VmState,
    workers: &mut Option<ReplayWorkers>,
) -> Result<ReplayedSegments> {
    let regions = ctx.regions();
    let source = match ctx.source {
        PageSource::Copy { mmap, .. } => prefetch::Source::Copy(&mmap[..]),
        PageSource::Minor { .. } => prefetch::Source::Minor,
    };
    let holes = ctx.source.memfd_holes();
    // A COPY clone's recorded holes are known only once the server has published its map of
    // the memory file. Before that a recorded hole is replayed from the file, which reads it
    // as zeros.
    let hole_map_at_start = match ctx.source {
        PageSource::Copy { holes, .. } => holes.state(),
        PageSource::Minor { .. } => "none",
    };
    let mut resident = ResidentWindow::default();
    let started = std::time::Instant::now();
    let mut bytes = 0u64;
    let mut filled_holes_mapped = 0u64;
    let mut hole_skipped = 0u64;
    let mut hole_zero_filled = 0u64;
    let mut hole_written_private = 0u64;
    let mut hole_queries_failed = 0u64;
    let mut refused = 0u64;
    let mut segments = 0u64;
    let mut yields = 0u64;

    let mut pacer = ReplayPacer::default();
    let mut passed = 0u64;
    let mut limited = false;
    'segments: for segment in
        prefetch::plan_ordered(recorded, &regions, ctx.page_size, ctx.mem_size as u64)
    {
        let mut segment = segment;
        // The limit bounds the bytes replayed, so a segment that would cross it is cut at
        // the last whole page inside it: one contiguous recorded run can be the whole set.
        if let Some(limit) = state.replay_limit.bytes() {
            let room = limit.saturating_sub(passed);
            let room = usize::try_from(room).unwrap_or(usize::MAX);
            let room = room - room % ctx.page_size;
            if room < segment.len {
                limited = true;
                if room == 0 {
                    break;
                }
                segment.len = room;
            }
        }
        segments += 1;
        let segment_start = passed;
        // The warm-up paces itself to this (#1066), here and after every chunk below, so a
        // long segment moves the warm-up's window while it is copied.
        if let Some(progress) = &state.replay_progress {
            progress.passed(segment_start);
        }
        passed += segment.len as u64;
        let mut done = 0usize;
        'chunk: while done < segment.len {
            state.hand_over_free_memory(ctx, async_uffd.get_ref());
            for step in
                replay_steps_after_drain(drain_if_readable(async_uffd.get_ref(), ctx, state)?)
            {
                match step {
                    ReplayStep::VmExited => {
                        return Ok(ReplayedSegments {
                            exited: true,
                            started,
                            bytes,
                            segments,
                            refused,
                            filled_holes_mapped,
                            hole_skipped,
                            hole_zero_filled,
                            hole_written_private,
                            hole_queries_failed,
                            yields,
                            hole_map_at_start,
                            limited,
                        })
                    }
                    ReplayStep::RetryPending => {
                        if !retry_parked_faults(ctx, async_uffd.get_ref(), state)? {
                            return Ok(ReplayedSegments {
                                exited: true,
                                started,
                                bytes,
                                segments,
                                refused,
                                filled_holes_mapped,
                                hole_skipped,
                                hole_zero_filled,
                                hole_written_private,
                                hole_queries_failed,
                                yields,
                                hole_map_at_start,
                                limited,
                            });
                        }
                    }
                    ReplayStep::Populate => {}
                    ReplayStep::DrainAgain => {
                        tokio::task::yield_now().await;
                        continue 'chunk;
                    }
                }
            }
            if replay_after_retry(!state.parked_faults.is_empty())
                == ReplayAfterRetry::WaitForPending
            {
                state.parked_faults.retry_pause().wait().await;
                continue 'chunk;
            }
            // Faults are answered during the hand-over, and nothing is replayed
            // ([`HandOver::is_finished`]).
            if state.hand_over.running() {
                // A fault ends the wait at once. Every pass drains the queue, so the readiness
                // is only the wake-up.
                let fault = tokio::time::timeout(Duration::from_millis(1), async_uffd.readable());
                if let Ok(ready) = fault.await {
                    ready
                        .context("waiting for the userfaultfd during the hand-over")?
                        .clear_ready();
                }
                continue 'chunk;
            }

            // A recorded page the balloon has given back since is the guest's free memory.
            // Replay steps over it, and the guest's own touch is answered with zeros. A COPY
            // clone's recorded page that is a hole in the memory file reads as zeros, and an
            // earlier clone touched it, so replay fills it with zeros without reading the file.
            let Some(at) = usize::try_from(segment.file_offset)
                .ok()
                .and_then(|offset| offset.checked_add(done))
            else {
                continue 'segments;
            };
            let (zero, mut run) = skip_run_at(ctx, &state.removed, at, segment.len - done);
            // The kernel answers this hole, and nothing may be installed there.
            let mut handed_over = false;
            if zero == Some(ZeroReason::Hole) {
                (handed_over, run) = ctx.gate.handed_over_run(at, run);
            }
            // A recorded page that is a hole in a MINOR clone's backing memfd has no page for
            // `UFFDIO_CONTINUE` to map. The kernel refuses it, which would give up the rest of
            // the segment, and the guest's own touch fills the hole. Replay steps over it. A
            // hole an earlier clone has filled is a page now, and replay maps and counts it.
            let (hole, filled, mut run) = match (zero, holes) {
                (None, Some(holes)) => match holes.run_at(&mut resident, at, run, ctx.page_size) {
                    MemfdRun::Pages(run) => (false, false, run),
                    MemfdRun::Filled(run) => (false, true, run),
                    MemfdRun::Holes(run) => (true, false, run),
                    MemfdRun::Unknown(run) => {
                        hole_queries_failed += 1;
                        (true, false, run)
                    }
                },
                _ => (false, false, run),
            };
            // A run of holes the generation's write set names ([`WrittenPages`]) gets private
            // zeros, because the clone writes it soon. Any other run of holes is filled as a
            // read fault on one is ([`VmContext::zero_fill`]): with the kernel's shared zero
            // page, so the clone holds no memory for zeros it only reads, or with private zeros
            // for an NV2 clone and on hugetlb memory. The set splits the run at its edges.
            // Without a granule to copy from, the run is left to demand faults.
            let mut written = false;
            let zeros = match zero {
                Some(ZeroReason::Hole) => {
                    if let PageSource::Copy {
                        written: Some(set), ..
                    } = ctx.source
                    {
                        (written, run) = set.run_at(at, run, ctx.page_size);
                    }
                    match ctx.zero_fill(written, state.zero_page_refused) {
                        ZeroFill::SharedZeroPage => Some(prefetch::Source::ZeroPage),
                        ZeroFill::PrivateCopy => zero_granule().ok().map(prefetch::Source::Copy),
                    }
                }
                _ => None,
            };
            if (zero.is_some() && zeros.is_none()) || hole || handed_over {
                done += run;
                if hole {
                    hole_skipped += run as u64;
                }
                // A step over counts towards the batch like a refused populate, so a
                // stretch of runs stepped over yields once per batch too.
                if pacer.populated(0) {
                    yields += 1;
                    tokio::task::yield_now().await;
                }
                continue 'chunk;
            }
            // A run of holes is filled at where it sits in the clone, from the start of the
            // zero granule when it is copied. Anything else is copied from where it sits in the
            // snapshot.
            let (from, wanted, done_in_wanted) = match zeros {
                Some(zeros) => {
                    let Some(host_addr) = segment.host_addr.checked_add(done) else {
                        continue 'segments;
                    };
                    let run_of_zeros = prefetch::Segment {
                        host_addr,
                        file_offset: 0,
                        len: run,
                    };
                    (zeros, run_of_zeros, 0)
                }
                None => {
                    let wanted = prefetch::Segment {
                        len: done + run,
                        ..segment
                    };
                    (source, wanted, done)
                }
            };
            // A plain run of the snapshot goes to the replay workers when the clone has them,
            // after any stale job of theirs is re-planned; the handler copies zeros, holes and
            // everything else itself. A dispatched run counts as advanced here and as populated
            // when its workers report. It is handed over a chunk at a time, as the handler
            // copies, so the position the warm-up paces to moves inside a long run too.
            let dispatched = workers.is_some() && zeros.is_none();
            let outcome = match (workers.as_mut(), zeros.is_none()) {
                (Some(pool), true) => {
                    pool.collect();
                    pool.replan_stale(ctx, async_uffd, state).await?;
                    let handed = (wanted.len - done_in_wanted).min(prefetch::CHUNK_BYTES);
                    pool.dispatch_run(
                        ctx,
                        async_uffd,
                        state,
                        wanted.host_addr.saturating_add(done_in_wanted),
                        wanted.file_offset.saturating_add(done_in_wanted as u64),
                        handed,
                    )
                    .await?;
                    if pool.vm_gone {
                        return Ok(ReplayedSegments {
                            exited: true,
                            started,
                            bytes,
                            segments,
                            refused,
                            filled_holes_mapped,
                            hole_skipped,
                            hole_zero_filled,
                            hole_written_private,
                            hole_queries_failed,
                            yields,
                            hole_map_at_start,
                            limited,
                        });
                    }
                    Ok(prefetch::Progress {
                        advanced: handed,
                        populated: 0,
                    })
                }
                _ => prefetch::populate_chunk_counted(
                    async_uffd.get_ref(),
                    &from,
                    &wanted,
                    done_in_wanted,
                    ctx.page_size,
                    ctx.vm_id,
                ),
            };
            match outcome {
                Ok(prefetch::Progress {
                    advanced: progress,
                    populated,
                }) => {
                    done += progress;
                    if let Some(position) = &state.replay_progress {
                        position.passed(segment_start + done as u64);
                    }
                    // A dispatched run is counted when its worker reports it populated.
                    if !dispatched {
                        bytes += progress as u64;
                    }
                    if filled {
                        filled_holes_mapped += (populated / ctx.page_size) as u64;
                    }
                    if zeros.is_some() {
                        hole_zero_filled += (populated / ctx.page_size) as u64;
                        if written {
                            hole_written_private += (populated / ctx.page_size) as u64;
                        }
                    }
                    if pacer.populated(progress) {
                        yields += 1;
                        tokio::task::yield_now().await;
                    }
                }
                Err(prefetch::Stop::VmGone) => {
                    return Ok(ReplayedSegments {
                        exited: true,
                        started,
                        bytes,
                        segments,
                        refused,
                        filled_holes_mapped,
                        hole_skipped,
                        hole_zero_filled,
                        hole_written_private,
                        hole_queries_failed,
                        yields,
                        hole_map_at_start,
                        limited,
                    })
                }
                Err(prefetch::Stop::Refused) => {
                    refused += 1;
                    if pacer.populated(0) {
                        yields += 1;
                        tokio::task::yield_now().await;
                    }
                    continue 'segments;
                }
            }
        }
    }

    Ok(ReplayedSegments {
        exited: false,
        started,
        bytes,
        segments,
        refused,
        filled_holes_mapped,
        hole_skipped,
        hole_zero_filled,
        hole_written_private,
        hole_queries_failed,
        yields,
        hole_map_at_start,
        limited,
    })
}

/// How often a clone's fault service reports its progress (#1148).
const FAULT_PROGRESS_EVERY: Duration = Duration::from_secs(10);

/// Whether `fd` has an event to read now, by `poll` with no wait: what the handler
/// would read if its readiness had been signalled.
fn readable_now(fd: RawFd) -> bool {
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd, a zero timeout.
    let ready = unsafe { libc::poll(&mut pollfd, 1, 0) };
    ready > 0 && pollfd.revents & libc::POLLIN != 0
}

/// One progress report: the faults served so far and since the last report, and
/// whether faults are waiting that the handler has not read. The handler reads the
/// queue whenever it is readable (it is checked before this report), so a queue that
/// is readable here while no fault was served since the last report is a missed
/// wakeup in this server, and a flat count with an empty queue means the guest is not
/// faulting.
fn report_fault_progress(ctx: &VmContext<'_>, state: &VmState, uffd: RawFd, last_count: u64) {
    let since = state.fault_count - last_count;
    let queued = readable_now(uffd);
    if queued && since == 0 {
        warn!(
            target: "uffd",
            vm_id = ctx.vm_id,
            fault_count = state.fault_count,
            elapsed_secs = state.started.elapsed().as_secs(),
            "the clone has faults queued that this server has not read for {FAULT_PROGRESS_EVERY:?}"
        );
    } else {
        debug!(
            target: "uffd",
            vm_id = ctx.vm_id,
            fault_count = state.fault_count,
            faults_since_last = since,
            queued,
            parked = state.parked_faults.by_page.len(),
            "fault service progress"
        );
    }
}

async fn serve_faults(
    ctx: &VmContext<'_>,
    async_uffd: &AsyncFd<Uffd>,
    async_peer_pidfd: &AsyncFd<PidfdRef<'_>>,
    peer_pid: u32,
    state: &mut VmState,
) -> Result<()> {
    let mut progress = tokio::time::interval_at(
        tokio::time::Instant::now() + FAULT_PROGRESS_EVERY,
        FAULT_PROGRESS_EVERY,
    );
    progress.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_count = state.fault_count;
    loop {
        let pause = (!state.parked_faults.is_empty()).then(|| state.parked_faults.retry_pause());
        let retry_due = async move {
            match pause {
                Some(pause) => pause.wait().await,
                None => std::future::pending::<()>().await,
            }
        };

        let mut yield_after_batch = false;
        tokio::select! {
            biased;

            peer_exit = wait_for_peer_vmm_exit(async_peer_pidfd, ctx.vm_id, peer_pid) => {
                peer_exit?;
                log_clone_finished(ctx, state, "clone process exited");
                return Ok(());
            }

            readable = async_uffd.readable() => {
                let mut guard = readable.context("waiting for UFFD readability")?;
                match drain_events(guard.get_inner(), ctx, state)? {
                    DrainOutcome::VmExited => {
                        log_clone_finished(ctx, state, "clone exited during fault service");
                        return Ok(());
                    }
                    DrainOutcome::QueueDrained => guard.clear_ready(),
                    DrainOutcome::BatchFull => yield_after_batch = true,
                }
            }

            Some(reply) = worker_returned(state) => {
                if !handle_worker_returns(async_uffd.get_ref(), ctx, state, vec![reply])?
                    || !finish_worker_returns(async_uffd.get_ref(), ctx, state)?
                {
                    log_clone_finished(ctx, state, "clone exited while a fault worker answered");
                    return Ok(());
                }
            }

            _ = retry_due => {}

            _ = progress.tick() => {
                if let Some(persistence) = state
                    .recording_sink
                    .as_ref()
                    .and_then(|sink| sink.persistence.as_ref())
                {
                    persistence.retry_if_unpublished(ctx.vm_id);
                }
                report_fault_progress(ctx, state, async_uffd.get_ref().as_raw_fd(), last_count);
                last_count = state.fault_count;
            }
        }

        state.hand_over_free_memory(ctx, async_uffd.get_ref());
        state.finish_recording(ctx.vm_id, std::time::Instant::now(), false);
        if !retry_parked_faults(ctx, async_uffd.get_ref(), state)? {
            log_clone_finished(ctx, state, "clone exited during a parked-fault retry");
            return Ok(());
        }
        if yield_after_batch {
            tokio::task::yield_now().await;
        }
    }
}

fn log_clone_finished(ctx: &VmContext<'_>, state: &mut VmState, reason: &str) {
    state
        .service_ended
        .get_or_insert_with(std::time::Instant::now);
    let retired = state.retire_fault_workers();
    let elapsed = state.started.elapsed();
    let rate = if elapsed.as_secs_f64() > 0.0 {
        state.fault_count as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };
    if let Some((granule, _)) = ctx.fault_around() {
        let stats = &state.fault_around;
        info!(
            target: "uffd",
            vm_id = %ctx.vm_id,
            fault_around_bytes = granule,
            granules = stats.granules,
            extra_pages = stats.extra_bytes / ctx.page_size as u64,
            extra_mib = stats.extra_bytes / (1024 * 1024),
            refused_granules = stats.refused,
            uncached_skipped_mib = stats.uncached_bytes / (1024 * 1024),
            faults_during_replay = stats.during_replay,
            "fault-around populated pages beyond the demanded ones"
        );
    }
    if let Some(workers) = retired.filter(|w| w.handed > 0) {
        info!(
            target: "uffd",
            vm_id = %ctx.vm_id,
            fault_workers = workers.count,
            handed = workers.handed,
            answered = workers.answered,
            holes = workers.holes,
            stale = workers.stale,
            "faults answered by the fault workers"
        );
    }
    if let Some(tracker) = ctx.tracker() {
        info!(
            target: "uffd",
            vm_id = %ctx.vm_id,
            written_runs = tracker.runs().len(),
            protect_faults = tracker.protect_faults(),
            "tracked the clone's writes"
        );
    }
    if state.given_back.events > 0 {
        let stats = &state.given_back;
        info!(
            target: "uffd",
            vm_id = %ctx.vm_id,
            remove_events = stats.events,
            given_back_mib = stats.bytes / (1024 * 1024),
            zero_filled_pages = stats.zero_filled,
            distinct_given_back_pages = state.removed.marked,
            "the balloon gave pages back; faults on them were answered with zeros"
        );
    }
    let routing = &state.routing;
    info!(
        target: "uffd",
        vm_id = %ctx.vm_id,
        handler_cached = routing.handler_cached.iter().sum::<u64>(),
        handed_to_workers = routing.handed.iter().sum::<u64>(),
        faults_by_read_size = ?routing.faults,
        handler_cached_by_read_size = ?routing.handler_cached,
        handed_by_read_size = ?routing.handed,
        "fault routing"
    );
    info!(
        target: "uffd",
        vm_id = %ctx.vm_id,
        fault_count = state.fault_count,
        hole_zero_filled = state.hole_zero_filled,
        holes_before_hand_over = state.routing.holes_before_hand_over,
        elapsed_secs = format!("{:.1}", elapsed.as_secs_f64()),
        pages_per_sec = format!("{:.0}", rate),
        reason,
        "VM exited"
    );
}

/// One attempt at resolving the fault at `page`, with the ioctl [`VmContext::resolution`]
/// picks. A fault's first attempt and every retry of a parked one go through here.
///
/// `zero` says the fault is answered with zeros ([`zero_answer`]): the balloon gave the
/// granule back, or it is a hole in the memory file. The snapshot is not read, and the page
/// is filled as [`VmContext::zero_fill`] picked: the kernel's zero page ([`zero_page`]) or a
/// private granule of zeros through [`copy_page`]. Either way a refusal parks the fault and
/// an `EEXIST` wakes its faulter. A `UFFDIO_ZEROPAGE` refused with EINVAL is answered with a
/// copy of zeros instead, and sets `zero_page_refused`, so the clone's later zero answers are
/// copies from the start.
/// Resolve one demand fault, a `write` or a read, at `page` (file offset `offset_in_file`) as
/// [`VmContext::resolution`] says. For a probe clone whose writes are tracked
/// ([`WriteTracker`]), a read installs the page write-protected, and a write that this call
/// resolves marks the page written. A write that finds the page present marks nothing: the
/// page is write-protected, and the write faults again.
fn resolve_fault(
    uffd: &Uffd,
    ctx: &VmContext<'_>,
    page: usize,
    offset_in_file: usize,
    write: bool,
    zero: Option<ZeroFill>,
    zero_page_refused: &mut bool,
) -> Result<FaultOutcome> {
    let tracker = ctx.tracker();
    let protect = tracker.is_some() && !write;
    let outcome = resolve_fault_with(
        uffd,
        ctx,
        page,
        offset_in_file,
        protect,
        zero,
        zero_page_refused,
    )?;
    let outcome = ctx
        .gate
        .checked(outcome, offset_in_file, uffd, page, ctx.page_size)?;
    if let (Some(tracker), true, FaultOutcome::Resolved) = (tracker, write, &outcome) {
        tracker.mark(offset_in_file, ctx.page_size);
    }
    Ok(outcome)
}

fn resolve_fault_with(
    uffd: &Uffd,
    ctx: &VmContext<'_>,
    page: usize,
    offset_in_file: usize,
    protect: bool,
    zero: Option<ZeroFill>,
    zero_page_refused: &mut bool,
) -> Result<FaultOutcome> {
    let copy_zeros = || {
        copy_page(
            uffd,
            ctx.vm_id,
            ctx.gate,
            zero_granule()?,
            page,
            0,
            ctx.page_size,
            protect,
        )
        .with_context(|| format!("zero fill for file offset {offset_in_file}"))
    };
    match ctx.resolution(zero) {
        Resolution::Continue => continue_page(uffd, ctx.vm_id, page, ctx.page_size),
        Resolution::CopySnapshot(mmap) => copy_page(
            uffd,
            ctx.vm_id,
            ctx.gate,
            mmap,
            page,
            offset_in_file,
            ctx.page_size,
            protect,
        ),
        Resolution::ZeroPage => {
            let answered = zero_page(uffd, ctx.vm_id, page, ctx.page_size)
                .with_context(|| format!("zero page for file offset {offset_in_file}"))?;
            if let Some(outcome) = answered {
                return Ok(outcome);
            }
            warn!(
                target: "uffd",
                vm_id = %ctx.vm_id,
                fault_addr = format!("0x{page:x}"),
                page_size = ctx.page_size,
                "UFFDIO_ZEROPAGE refused with EINVAL; this clone's zero answers are copies of \
                 zeros from now on"
            );
            *zero_page_refused = true;
            copy_zeros()
        }
        Resolution::CopyZeros => copy_zeros(),
    }
}

/// Copy-mode fault-around (`--uffd-fault-around`): populate the rest of the granule around a
/// demand fault that has just been resolved. Returns `false` when the clone's address space
/// is gone.
///
/// The caller runs this after the faulting vCPU has been woken and its trace interval
/// closed, so that fault's latency is what it is without the option. Nothing is recorded
/// here either: the working set stays the pages the guest asked for.
///
/// This is speculation, under the rule replay follows: it can never fail a clone. The pages
/// go through the ioctl loop replay uses, [`prefetch::populate_chunk_counted`]. A page that
/// is already present is stepped over. A refusal, which includes the zero-progress EAGAIN
/// the kernel returns while `mmap_changing` is raised, abandons the granule to demand
/// paging.
///
/// A vCPU that faults inside the granule meanwhile is not stranded. `UFFDIO_COPY` wakes
/// every sleeper in the range it installs, which also takes that vCPU's event off the queue.
/// An event that is still read afterwards goes through [`copy_page`] like any other, and its
/// EEXIST arm wakes the faulter. Fault-around consumes no event and skips none.
///
/// A fault that was parked and resolved by a later retry gets no fault-around. Parking needs
/// a balloon REMOVE in flight, and the pages around it still fault on demand.
///
/// A page of the granule that the balloon gave back is stepped over. It is the guest's free
/// memory, and the guest's own touch of it is answered with zeros. So is a hole in the memory
/// file, whose zeros the guest's own touch gets without the snapshot being read.
fn populate_around_fault(
    uffd: &Uffd,
    ctx: &VmContext<'_>,
    stats: &mut FaultAroundStats,
    removed: &RemovedPages,
    mapping: &GuestRegionUffdMapping,
    fault_page: usize,
    offset_in_file: usize,
) -> bool {
    let Some((granule, mmap)) = ctx.fault_around() else {
        return true;
    };
    let source = prefetch::Source::Copy(mmap);
    let mut populated = 0usize;
    let mut vm_alive = true;
    'granule: for segment in
        granule_segments(mapping, granule, ctx.page_size, fault_page, offset_in_file)
            .into_iter()
            .flatten()
    {
        let mut done = 0usize;
        while done < segment.len {
            let Some(at) = usize::try_from(segment.file_offset)
                .ok()
                .and_then(|offset| offset.checked_add(done))
            else {
                break 'granule;
            };
            let (zero, run) = skip_run_at(ctx, removed, at, segment.len - done);
            if zero.is_some() {
                done += run;
                continue;
            }
            // A source page that is not in the host page cache is left to demand paging:
            // copying it would wait on the disk inside the task that serves every fault
            // (#978).
            let (cached, run) = source_residency_run(mmap, at, run);
            if !cached {
                stats.uncached_bytes += run as u64;
                done += run;
                continue;
            }
            let wanted = prefetch::Segment {
                len: done + run,
                ..segment
            };
            match prefetch::populate_chunk_counted(
                uffd,
                &source,
                &wanted,
                done,
                ctx.page_size,
                ctx.vm_id,
            ) {
                Ok(progress) => {
                    done += progress.advanced;
                    populated += progress.populated;
                }
                Err(prefetch::Stop::VmGone) => {
                    vm_alive = false;
                    break 'granule;
                }
                Err(prefetch::Stop::Refused) => {
                    stats.refused += 1;
                    break 'granule;
                }
            }
        }
    }
    if populated > 0 {
        stats.granules += 1;
        stats.extra_bytes += populated as u64;
    }
    vm_alive
}

/// Whether every host page of `[offset, offset + len)` of a copy-mode snapshot is in the host
/// page cache, so copying it out waits on no read. One `mincore` call: measured at 0.26 to
/// 0.43 us a page, against 0.9 us for `preadv2(RWF_NOWAIT)` of the page, which also copies it
/// out. Not cached, a range `mincore` does not answer for, a file it does not answer for
/// (`residency`), and minor mode all say no.
fn source_cached(source: &PageSource, offset: usize, len: usize) -> bool {
    match source {
        PageSource::Copy {
            mmap,
            residency: true,
            ..
        } => {
            let (cached, run) = source_residency_run(mmap, offset, len);
            cached && run >= len
        }
        PageSource::Copy {
            residency: false, ..
        }
        | PageSource::Minor { .. } => false,
    }
}

/// Whether the memory file's bytes from `offset` are in the host page cache, and how many
/// bytes from there, up to `max_len`, get the same answer, in whole host pages. `offset` is
/// host-page aligned and `max_len` is a positive multiple of the host page size.
///
/// `mincore` reads the page cache without touching it, so asking does not read the file. A
/// range `mincore` does not answer for, or one outside the mapping, counts as not cached:
/// fault-around is speculation, and stepping over a page only leaves it to demand paging.
/// A page that is in the cache but still being read counts as cached; a copy from it waits
/// only for a read already in flight.
fn source_residency_run(mmap: &[u8], offset: usize, max_len: usize) -> (bool, usize) {
    const PAGES_PER_CALL: usize = 512;
    let not_cached = (false, max_len);
    let host_page = host_page_size() as usize;
    if max_len == 0
        || !offset.is_multiple_of(host_page)
        || offset
            .checked_add(max_len)
            .is_none_or(|end| end > mmap.len())
    {
        return not_cached;
    }
    let mut first: Option<bool> = None;
    let mut run = 0usize;
    let mut vec = [0u8; PAGES_PER_CALL];
    while run < max_len {
        let len = (max_len - run).min(PAGES_PER_CALL * host_page);
        let pages = len.div_ceil(host_page);
        // SAFETY: `[offset + run, offset + run + len)` lies inside `mmap` (checked above),
        // its start is page aligned, and `vec` holds one byte for each of its `pages` pages.
        let rc = unsafe {
            libc::mincore(
                mmap.as_ptr().add(offset + run) as *mut libc::c_void,
                len,
                vec.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return match first {
                Some(cached) => (cached, run),
                None => not_cached,
            };
        }
        for &byte in &vec[..pages] {
            let cached = byte & 1 != 0;
            match first {
                None => first = Some(cached),
                Some(want) if want != cached => return (want, run),
                Some(_) => {}
            }
            run += host_page;
        }
    }
    (first.unwrap_or(false), max_len)
}

/// The rest of the granule around a demanded page: the pages after it, then the pages before
/// it. A sequential reader wants the pages after first. An empty piece is `None`.
///
/// The granule is `granule` bytes aligned in snapshot file offsets, clipped to the region
/// that took the fault. File offsets are the space guest locality lives in: a region's file
/// offset and its guest physical base are both 2 MiB aligned, and its host virtual base need
/// not be.
///
/// The arithmetic is checked. Geometry that does not add up yields no pieces, which is
/// demand paging, and never a panic inside the fault handler.
fn granule_segments(
    mapping: &GuestRegionUffdMapping,
    granule: usize,
    page_size: usize,
    fault_page: usize,
    offset_in_file: usize,
) -> [Option<prefetch::Segment>; 2] {
    let pieces = || {
        let region_start = usize::try_from(mapping.offset).ok()?;
        let region_end = region_start.checked_add(mapping.size)?;
        let granule_start = offset_in_file & !granule.checked_sub(1)?;
        let start = granule_start.max(region_start);
        let end = granule_start.checked_add(granule)?.min(region_end);
        let page_end = offset_in_file.checked_add(page_size)?;
        let after = match end.checked_sub(page_end) {
            Some(len) if len > 0 => Some(prefetch::Segment {
                host_addr: fault_page.checked_add(page_size)?,
                file_offset: u64::try_from(page_end).ok()?,
                len,
            }),
            _ => None,
        };
        let before = match offset_in_file.checked_sub(start) {
            Some(len) if len > 0 => Some(prefetch::Segment {
                host_addr: fault_page.checked_sub(len)?,
                file_offset: u64::try_from(start).ok()?,
                len,
            }),
            _ => None,
        };
        Some([after, before])
    };
    pieces().unwrap_or([None, None])
}

/// Retry every parked fault once. `Ok(false)` means the clone is gone.
///
/// A fault still refused [`MAX_PARKED_WAIT`] after it was parked, with no REMOVE event read
/// in that time, fails the handler, and the fail-closed path kills the VMM. The alternative
/// is dropping the fault, which leaves its vCPU asleep for good.
fn retry_parked_faults(ctx: &VmContext<'_>, uffd: &Uffd, state: &mut VmState) -> Result<bool> {
    let mut resolved = Vec::new();
    for (&page, parked) in &state.parked_faults.by_page {
        // Asked at every retry: the REMOVE that covers this page may have been read after
        // the fault was parked. A fill that lands before that REMOVE's zap is dropped by
        // it. The granule stays in the set, so the page's next fault gets zeros again.
        let zero = zero_answer(ctx, &state.removed, parked.file_offset);
        let before_hand_over = state.hand_over.unfinished();
        let fill = zero.map(|_| ctx.zero_fill(parked.write, state.zero_page_refused));
        match resolve_fault(
            uffd,
            ctx,
            page,
            parked.file_offset,
            parked.write,
            fill,
            &mut state.zero_page_refused,
        )? {
            outcome @ (FaultOutcome::Resolved
            | FaultOutcome::AlreadyPresent
            | FaultOutcome::Unregistered) => {
                let installed = matches!(outcome, FaultOutcome::Resolved);
                resolved.push((page, zero, installed, before_hand_over))
            }
            FaultOutcome::VmGone => return Ok(false),
            FaultOutcome::Retry => {
                let stalled = state
                    .parked_faults
                    .refused_without_progress(parked, std::time::Instant::now());
                if stalled < MAX_PARKED_WAIT {
                    continue;
                }
                // Named after the attempt: a zero page refused with EINVAL in it was answered
                // with a copy of zeros, and the copy is what is still refused.
                let retried = zero.map(|_| ctx.zero_fill(parked.write, state.zero_page_refused));
                return Err(anyhow!(
                    "{} at 0x{page:x} still EAGAIN after {:?}, with no REMOVE event read for \
                     {stalled:?}; refusing to drop a fault that would permanently hang a vCPU \
                     for vm {}",
                    ctx.resolution(retried).ioctl(),
                    parked.parked_at.elapsed(),
                    ctx.vm_id
                ));
            }
        }
    }
    for (page, zero, installed, before_hand_over) in resolved {
        let Some(parked) = state.parked_faults.by_page.remove(&page) else {
            continue;
        };
        state.count_zero_fill(zero, installed, before_hand_over);
        // Logged for every fault that does resolve, so a deadline that fires has a healthy
        // distribution to be compared with.
        debug!(
            target: "uffd",
            vm_id = %ctx.vm_id,
            fault_addr = format!("0x{:x}", page),
            parked_us = parked.parked_at.elapsed().as_micros() as u64,
            "parked fault resolved"
        );
        // This retry is what released the vCPU, so it is what ends the interval.
        state.close_parked_trace(&parked);
    }
    Ok(true)
}

/// How long [`retry_parked_faults_while_the_flag_drops`] keeps retrying when no new event
/// arrives. The thread inside `madvise` normally queues its next REMOVE within a few
/// microseconds of the read, which ends the spin first; this bounds what a thread that is slow
/// to wake costs the rest of the batch. After it the handler's loops retry as before.
const PARKED_SPIN_AFTER_REMOVE: Duration = Duration::from_micros(50);

/// Retry the parked faults in a tight loop right after a read that returned a REMOVE, until
/// none is parked, the next event is queued, or [`PARKED_SPIN_AFTER_REMOVE`] has passed.
/// `Ok(false)` when the clone's address space is gone.
///
/// The read wakes the thread inside `madvise`, which lowers `mmap_changing`, zaps, returns,
/// and raises the flag again with its next `madvise`. Traced against back-to-back single-page
/// `madvise` calls (#2489): that thread left `madvise` 1.0 us after the handler's read
/// returned and entered the next one 0.6 us later, so the flag is down for about a
/// microsecond, which ends under 2 us after the read. A retry made only after the batch has
/// been handled, as the loops make it, lands in that window only when the handler gets there
/// sooner. An optimised handler retried 1.2 us after the read and got through. An
/// unoptimised build retried 3.1 us after it, after the flag was up again, every time: the
/// retry is made right after the read that wakes the thread, so the two stay in step, and a
/// fault stayed parked for 5 to 38 s while the balloon ran, freed when something else on one
/// of the two CPUs shifted the step. Retrying from here, before the batch's events are
/// handled, makes the first retry cost only the REMOVEs' recording, and the retries after it
/// cover the window whatever comes after the read. It does not help a build whose path from
/// the read to here is itself longer than the window: the unoptimised build took 2.6 us to
/// reach its first retry from here, and its balloon tests still fail. The optimised build is
/// what ships and what `make test-unit` runs.
///
/// The next event being queued ends the spin: if it is the thread's next REMOVE the flag is up
/// again and only reading it lowers it, and any other event is the guest's and is not kept
/// waiting.
///
/// `drain_events` spins only while a fault parked before the drain began is still parked: one
/// that has had the retry the handler's loops make after a drain, and missed. A fault parked
/// in this drain gets that retry first, as before.
fn retry_parked_faults_while_the_flag_drops(
    uffd: &Uffd,
    ctx: &VmContext<'_>,
    state: &mut VmState,
) -> Result<bool> {
    let until = std::time::Instant::now() + PARKED_SPIN_AFTER_REMOVE;
    loop {
        if !retry_parked_faults(ctx, uffd, state)? {
            return Ok(false);
        }
        if state.parked_faults.is_empty() || std::time::Instant::now() >= until {
            return Ok(true);
        }
        if readable_now(uffd.as_raw_fd()) {
            return Ok(true);
        }
    }
}

/// How a drain_events pass ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DrainOutcome {
    /// The clone's address space disappeared during an ioctl (ESRCH).
    VmExited,
    /// The event queue is empty; readiness may be cleared and the handler may park.
    QueueDrained,
    /// MAX_EVENTS_PER_BATCH events were handled and more remain queued. The caller must
    /// leave readiness SET (edge-triggered epoll raises no new edge for queued events) and
    /// yield before draining the rest.
    BatchFull,
}

/// Record a REMOVE the handler read: the balloon gave `[start, end)` back. Called with the
/// [`ReplayGate`] held, for every REMOVE of a read before any fault of that read is answered:
/// the kernel lets `madvise` zap the range once the event is read, so a fault of the same
/// read answered first could install the snapshot's bytes in memory the guest gave back.
fn record_remove(ctx: &VmContext<'_>, state: &mut VmState, start: usize, end: usize) {
    let vm_id = ctx.vm_id;
    let source = ctx.source;
    state.parked_faults.a_remove_was_read();
    // The balloon gave these pages back.
    // Validate bounds: end must be >= start and range must be reasonable
    let (start_addr, end_addr) = (start, end);
    if end_addr < start_addr {
        warn!(
            target: "uffd",
            vm_id = %vm_id,
            start = format!("0x{:x}", start_addr),
            end = format!("0x{:x}", end_addr),
            "Remove event with invalid range (end < start), ignoring"
        );
        return;
    }
    let len = end_addr.saturating_sub(start_addr);
    if len == 0 {
        return; // Nothing was removed
    }

    if matches!(source, PageSource::Minor { .. }) {
        // This branch is expected to be DEAD in MINOR mode. Remove events are
        // generated only by madvise(MADV_DONTNEED/MADV_REMOVE) on a registered
        // range (fs/userfaultfd.c userfaultfd_remove), but a MINOR clone's
        // guest memory is a file-backed MAP_PRIVATE mapping, and for those
        // Firecracker's balloon path (vstate/memory.rs discard_range) does NOT
        // madvise — it mmap()s fresh anonymous MAP_PRIVATE|MAP_FIXED memory
        // over the range. That replaces the VMA: the range reads back as
        // zeros (correct balloon semantics), the MINOR registration for it is
        // torn down with the old VMA, and no uffd event is generated at all,
        // so this server is simply never involved in that range again.
        //
        // If a Remove event nevertheless arrives (a future Firecracker
        // switching that path back to madvise), no action is needed or
        // possible: UFFDIO_ZEROPAGE is EINVAL on hugetlb VMAs and would
        // defeat page sharing on shmem, and after MADV_DONTNEED on a private
        // file mapping the next touch minor-faults again and gets served the
        // pristine snapshot page — an acceptable post-discard state, since
        // balloon-discarded contents are undefined for the guest. Warn so
        // drift from the expected Firecracker behaviour is visible.
        warn!(
            target: "uffd",
            vm_id = %vm_id,
            start = format!("0x{:x}", start_addr),
            len,
            "unexpected Remove event in MINOR mode (Firecracker balloon \
             discard should replace the VMA, not madvise) - ignoring; \
             still-registered pages will minor-fault normally"
        );
        return;
    }

    // The range is remembered, and nothing is installed here. The kernel
    // drops these pages only after this event has been read, and it refuses
    // every populate ioctl until the thread inside `madvise` has run again
    // (`mmap_changing`), so a page installed now is refused or dropped a
    // moment later. The guest's next touch of a page in the range is a
    // fault on a remembered granule, answered with zeros.
    let bytes = remember_removed(ctx, &mut state.removed, start_addr, end_addr);
    ctx.gate.removed();
    state.given_back.events += 1;
    state.given_back.bytes += bytes as u64;
    debug!(
        target: "uffd",
        vm_id = %vm_id,
        start = format!("0x{:x}", start_addr),
        len,
        remembered = bytes,
        "balloon gave a range back"
    );
}

/// Drain up to MAX_EVENTS_PER_BATCH ready events from the uffd.
///
/// A read error is a service failure, not proof of process exit: the pidfd is the sole
/// authoritative exit signal. Propagating it enters the fail-closed kill path.
fn drain_events(uffd: &Uffd, ctx: &VmContext<'_>, state: &mut VmState) -> Result<DrainOutcome> {
    let drain_started = std::time::Instant::now();
    let vm_id = ctx.vm_id;
    let mappings = ctx.mappings;
    let source = ctx.source;
    let page_size = ctx.page_size;
    let page_mask = ctx.page_mask;
    if !finish_worker_returns(uffd, ctx, state)? {
        return Ok(DrainOutcome::VmExited);
    }
    {
        let mut handled = 0usize;
        // Events are read up to READ_BATCH at a time, one syscall for all of them.
        let mut batch: std::collections::VecDeque<Event> = Default::default();
        // Held across the read, and across the recording of every REMOVE the read returned:
        // no replay or fault worker is between its check and its copy while a REMOVE is read
        // ([`ReplayGate`]).
        let mut gate: Option<ReadingGuard<'_>> = None;
        // How many events the read that returned the current batch held.
        let mut read_len = 0usize;
        // Read available events (non-blocking), bounded by the batch size
        loop {
            if handled >= MAX_EVENTS_PER_BATCH {
                return Ok(DrainOutcome::BatchFull);
            }
            if batch.is_empty() {
                // The previous batch's hold goes first: taking the gate while still holding it,
                // and then dropping the old hold, would clear the flag under the new one.
                drop(gate.take());
                gate = Some(ctx.gate.reading());
                let room = (MAX_EVENTS_PER_BATCH - handled).min(state.read_batch.max(1));
                let mut buf = userfaultfd::EventBuffer::new(room);
                let read = uffd.read_events(&mut buf).and_then(|events| {
                    events.collect::<std::result::Result<std::collections::VecDeque<Event>, _>>()
                });
                batch = match read {
                    Ok(events) => events,
                    Err(error) => {
                        return Err(anyhow!(
                            "reading userfaultfd events for vm {} failed after {} faults and {:?}: {:?}",
                            vm_id,
                            state.fault_count,
                            state.started.elapsed(),
                            error
                        ));
                    }
                };
                if batch.is_empty() {
                    break; // No more events ready
                }
                read_len = batch.len();
                let mut read_a_remove = false;
                for event in &batch {
                    if let Event::Remove { start, end } = event {
                        record_remove(ctx, state, *start as usize, *end as usize);
                        read_a_remove = true;
                    }
                }
                gate.take();
                if read_a_remove
                    && state.parked_faults.parked_before(drain_started)
                    && !retry_parked_faults_while_the_flag_drops(uffd, ctx, state)?
                {
                    return Ok(DrainOutcome::VmExited);
                }
                #[cfg(test)]
                tests::slow_handler::after_a_read();
            }
            let Some(event) = batch.pop_front() else {
                break;
            };
            handled += 1;

            match event {
                Event::Pagefault { addr, kind, rw, .. } => {
                    state.fault_count += 1;
                    let read_bucket = FaultRouting::bucket(read_len);
                    state.routing.faults[read_bucket] += 1;
                    let write = matches!(rw, ReadWrite::Write);

                    // Find which memory region this address belongs to
                    let fault_page = (addr as usize) & page_mask;

                    let mapping = mappings
                        .iter()
                        .find(|m| m.contains(fault_page as u64))
                        .ok_or_else(|| {
                            anyhow::anyhow!("page fault at unmapped address: 0x{:x}", fault_page)
                        })?;

                    let base_host = mapping.base_host_virt_addr as usize;
                    if fault_page < base_host {
                        return Err(anyhow!(
                            "page fault address 0x{:x} precedes mapping base 0x{:x}",
                            fault_page,
                            base_host
                        ));
                    }

                    let offset_in_region = fault_page - base_host;
                    let mapping_offset = usize::try_from(mapping.offset)
                        .map_err(|_| anyhow!("mapping offset exceeds host address space"))?;
                    let offset_in_file = mapping_offset
                        .checked_add(offset_in_region)
                        .ok_or_else(|| anyhow!("mapping offset overflow"))?;

                    // A probe clone's first write to a page a read installed write-protected
                    // ([`WriteTracker`]). The page was recorded at its missing fault.
                    if kind == FaultKind::WriteProtected {
                        let Some(tracker) = ctx.tracker() else {
                            return Err(anyhow!(
                                "write-protect fault at 0x{fault_page:x} for vm {vm_id}, which \
                                 registered no write-protection"
                            ));
                        };
                        tracker.mark(offset_in_file, page_size);
                        tracker.protect_faults.fetch_add(1, Ordering::Relaxed);
                        if !unprotect_page(uffd, vm_id, fault_page, page_size)? {
                            return Ok(DrainOutcome::VmExited);
                        }
                        continue;
                    }

                    // A granule the balloon gave back holds nothing the guest still wants, and
                    // a hole in the memory file reads as zeros. Either way the fault is
                    // answered with zeros and the snapshot is not read.
                    let zero = zero_answer(ctx, &state.removed, offset_in_file);
                    let before_hand_over = state.hand_over.unfinished();

                    // Record demand, never replay: the set converges on what the guest
                    // actually requested rather than recursively recording its prediction.
                    // Recording stops at the clone's window deadline; serving does not.
                    // A fault on a given-back granule when it is first read is not recorded:
                    // a later clone has no use for the snapshot's bytes there. A fault on a
                    // hole that stays registered is recorded like any other, and replay fills
                    // it with zeros. A touch of one the kernel answers raises no event, so
                    // nothing records it. A fault parked before its REMOVE was read has been
                    // recorded already.
                    if zero != Some(ZeroReason::GivenBack) {
                        if let Some((recorder, stamp)) =
                            state.fault_recorder(std::time::Instant::now())
                        {
                            recorder.insert_range_at(
                                offset_in_file as u64,
                                page_size as u64,
                                stamp,
                            );
                        }
                    }

                    // Stamped before the resolve so each trace record brackets exactly the
                    // ioctl that releases the faulting vCPU. Zero when tracing is off.
                    let trace_t0 = state.trace.as_ref().map(FaultTrace::now_ns).unwrap_or(0);

                    match source {
                        PageSource::Minor { .. } => {
                            // MINOR mode: the page is already in the page cache of the shared
                            // memfd that this clone mapped MAP_PRIVATE. UFFDIO_CONTINUE just
                            // installs a (read-only) PTE onto that folio — no copy, no file
                            // offset arithmetic, because the clone mapped the backing file at
                            // exactly the offsets the snapshot uses.
                            // Only UFFDIO_REGISTER_MODE_MINOR is registered, so the kernel can
                            // only ever deliver minor faults here. Holes in the backing memfd
                            // (all-zero snapshot pages, deliberately not written) are resolved
                            // by the kernel itself without any event, and the folio it
                            // allocates lands in the memfd's page cache so later clones DO
                            // fault MINOR onto it. Anything else means the registration mode
                            // and this handler have drifted apart.
                            if kind != FaultKind::Minor {
                                return Err(anyhow!(
                                    "unexpected {:?} fault at 0x{:x} in MINOR mode — Firecracker \
                                     registered a mode this handler cannot resolve",
                                    kind,
                                    fault_page
                                ));
                            }
                        }
                        PageSource::Copy { .. } => {}
                    }

                    let fill = zero.map(|_| ctx.zero_fill(write, state.zero_page_refused));

                    // A fault whose answer is the snapshot's bytes goes to a fault worker
                    // when its source page is not in the host page cache, so a source read
                    // held up by the disk holds up one worker and not every fault behind it
                    // (#1050). One whose source is cached, from a read of at most
                    // HANDLER_COPY_MAX_READ events, is copied here: handing it over cost more
                    // than the copy. With every fault handed over, a burst of 2000 one-vCPU
                    // clones at 512 ran at 56 to 66 clones/s; with no workers it ran at 151
                    // to 164. From a larger read it goes to a worker too, so many vCPUs'
                    // faults are copied in parallel. A fault answered with zeros for a hole
                    // goes to a worker as before, and one on a page the balloon gave back
                    // stays here.
                    let answer = match (zero, fill) {
                        (None, _) => Some(WorkerAnswer::Snapshot),
                        (Some(ZeroReason::Hole), Some(fill)) => Some(WorkerAnswer::Hole(fill)),
                        _ => None,
                    };
                    // While replay runs every fault stays here (#1694). Replay copies from
                    // this task between drains, so a fault answered here goes ahead of it;
                    // handed to a worker it waited behind the replay workers' copies and
                    // reads. Measured: a restore under page cache pressure reached healthy in
                    // 7.5 to 8.0 s against 91.8 s, and an allocation during replay took 8.4 to
                    // 8.5 s against 9.8 to 10.0 s. Once replay is over the workers take them.
                    let answer = answer.filter(|_| !state.replaying);
                    let cached_here = answer == Some(WorkerAnswer::Snapshot)
                        && state.fault_workers.is_some()
                        && read_len <= HANDLER_COPY_MAX_READ
                        && source_cached(source, offset_in_file, page_size);
                    let answer = answer.filter(|_| !cached_here);
                    if cached_here {
                        state.routing.handler_cached[read_bucket] += 1;
                    }
                    if let (Some(answer), Some(workers)) = (answer, state.fault_workers.as_mut()) {
                        let job = FaultJob {
                            page: fault_page,
                            offset: offset_in_file,
                            write,
                            trace_t0,
                            answer,
                            before_hand_over,
                            generation: ctx.gate.generation(),
                        };
                        if workers.submit(job) {
                            state.routing.handed[read_bucket] += 1;
                            continue;
                        }
                    }

                    match resolve_fault(
                        uffd,
                        ctx,
                        fault_page,
                        offset_in_file,
                        write,
                        fill,
                        &mut state.zero_page_refused,
                    )? {
                        outcome @ (FaultOutcome::Resolved
                        | FaultOutcome::AlreadyPresent
                        | FaultOutcome::Unregistered) => {
                            if let Some(t) = state.trace.as_mut() {
                                let t1 = t.now_ns();
                                t.record(offset_in_file as u64, trace_t0, t1);
                            }
                            let installed = matches!(outcome, FaultOutcome::Resolved);
                            state.count_zero_fill(zero, installed, before_hand_over);
                            // The vCPU is awake and its trace interval is closed. The rest
                            // of its granule is speculation and costs that fault nothing.
                            //
                            // Speculation stands down in three cases. A parked fault is on a
                            // deadline that ends in a killed clone, and it is retried only
                            // once this batch is over, so nothing optional may lengthen
                            // the batch while one is parked. And a copy that found its
                            // page present lost a race to another populator, which owns
                            // that range: populating it as well would be up to one EEXIST
                            // ioctl for every page of the granule, for nothing. And a
                            // fault on a given-back page gets none: that is free memory the
                            // guest is using again, so the snapshot's bytes around it are not
                            // wanted. A fault on a hole gets fault-around like any other: a
                            // page of zeros among data says nothing about its neighbours, and
                            // fault-around steps over the holes of the granule.
                            //
                            // And while working-set replay runs, there is no speculation at
                            // all: the recorded set is the better prediction, and fault-around
                            // would compete with it for this one task (#978).
                            let speculate = matches!(outcome, FaultOutcome::Resolved)
                                && state.parked_faults.is_empty()
                                && zero != Some(ZeroReason::GivenBack);
                            if speculate && state.replaying && ctx.fault_around().is_some() {
                                state.fault_around.during_replay += 1;
                            }
                            let speculate = speculate && !state.replaying;
                            if speculate
                                && !populate_around_fault(
                                    uffd,
                                    ctx,
                                    &mut state.fault_around,
                                    &state.removed,
                                    mapping,
                                    fault_page,
                                    offset_in_file,
                                )
                            {
                                return Ok(DrainOutcome::VmExited);
                            }
                        }
                        FaultOutcome::VmGone => return Ok(DrainOutcome::VmExited),
                        FaultOutcome::Retry => {
                            // mmap_changing is set and the event that raised it is
                            // somewhere in THIS queue. Don't spin here, park the
                            // fault; the caller retries it right after the drain.
                            // The trace interval stays OPEN across the park: the
                            // vCPU is still blocked, and the retry is what frees it.
                            debug!(
                                target: "uffd",
                                vm_id = %vm_id,
                                fault_addr = format!("0x{:x}", fault_page),
                                "fault resolution EAGAIN (mmap_changing) - parked for retry"
                            );
                            let trace_t0 = state.trace.is_some().then_some(trace_t0);
                            state
                                .parked_faults
                                .park(fault_page, offset_in_file, write, trace_t0);
                        }
                    }
                }
                Event::Remove { .. } => {
                    // Recorded when the read returned it, before any fault of the read.
                }
                Event::Fork { .. } | Event::Remap { .. } | Event::Unmap { .. } => {
                    // Ignore these events
                }
            }
        }
    }
    Ok(DrainOutcome::QueueDrained)
}
/// Memory region mapping from Firecracker.
///
/// Firecracker sends these in the UFFD handshake JSON. The `page_size` field
/// indicates the page granularity for this region:
/// - 4096 (4KB): standard pages
/// - 2097152 (2MB): hugepage-backed memory (`huge_pages: "2M"`)
/// - 16384 (16KB): ARM64 with CONFIG_ARM64_16K_PAGES (future)
///
/// The `page_size` field is required — our Firecracker fork always sends it.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct GuestRegionUffdMapping {
    pub(crate) base_host_virt_addr: u64,
    pub(crate) size: usize,
    pub(crate) offset: u64,
    /// Page size for this region (from Firecracker handshake).
    /// Standard: 4096, hugepages: 2097152.
    pub(crate) page_size: usize,
}

impl GuestRegionUffdMapping {
    /// The region as the populate plans take it.
    pub(super) fn region(&self) -> prefetch::Region {
        prefetch::Region {
            base_host_virt_addr: self.base_host_virt_addr,
            file_offset: self.offset,
            size: self.size,
        }
    }

    /// Check if address is within this mapping (overflow-safe)
    pub(super) fn contains(&self, addr: u64) -> bool {
        if addr < self.base_host_virt_addr {
            return false;
        }
        // Use checked arithmetic to prevent overflow
        match self.base_host_virt_addr.checked_add(self.size as u64) {
            Some(end) => addr < end,
            None => true, // If overflow, assume addr is within (max range)
        }
    }

    /// Validate that this mapping has sensible values
    fn validate(&self) -> Result<()> {
        if self.size == 0 {
            anyhow::bail!(
                "mapping has zero size at base 0x{:x}",
                self.base_host_virt_addr
            );
        }
        // The fault path allocates one zero page and constructs one ioctl range at this
        // granularity. Accept only the page sizes fcvm can actually materialise.
        if !self.page_size.is_power_of_two() || !(4096..=HUGE_PAGE_2M).contains(&self.page_size) {
            anyhow::bail!(
                "invalid page_size {}: expected a power of two from 4096 through {}",
                self.page_size,
                HUGE_PAGE_2M,
            );
        }

        let size = u64::try_from(self.size).context("mapping size does not fit in u64")?;
        // Check both address domains before using either as an ioctl or file range.
        self.base_host_virt_addr.checked_add(size).ok_or_else(|| {
            anyhow!(
                "mapping range overflow: base 0x{:x}, size {}",
                self.base_host_virt_addr,
                self.size
            )
        })?;
        self.offset.checked_add(size).ok_or_else(|| {
            anyhow!(
                "mapping file range overflow: offset {}, size {}",
                self.offset,
                self.size
            )
        })?;

        let page_size = self.page_size as u64;
        if !self.base_host_virt_addr.is_multiple_of(page_size)
            || size % page_size != 0
            || !self.offset.is_multiple_of(page_size)
        {
            anyhow::bail!(
                "mapping is not page-aligned: base 0x{:x}, size {}, offset {}, page_size {}",
                self.base_host_virt_addr,
                self.size,
                self.offset,
                self.page_size
            );
        }
        Ok(())
    }
}

fn validate_mappings(mappings: &[GuestRegionUffdMapping], mem_size: usize) -> Result<()> {
    if mappings.is_empty() {
        anyhow::bail!("received empty memory mappings from Firecracker");
    }
    let expected_page_size = mappings[0].page_size;
    let mem_size = u64::try_from(mem_size).context("memory image size does not fit in u64")?;
    let mut host_ranges = Vec::with_capacity(mappings.len());
    let mut file_ranges = Vec::with_capacity(mappings.len());
    for (index, mapping) in mappings.iter().enumerate() {
        mapping
            .validate()
            .with_context(|| format!("invalid mapping at index {index}"))?;
        if mapping.page_size != expected_page_size {
            anyhow::bail!(
                "mapping at index {index} uses page_size {}, expected {}",
                mapping.page_size,
                expected_page_size
            );
        }
        let size = u64::try_from(mapping.size).context("mapping size does not fit in u64")?;
        let file_end = mapping
            .offset
            .checked_add(size)
            .context("mapping file range overflow")?;
        if file_end > mem_size {
            anyhow::bail!(
                "mapping at index {index} ends at {file_end}, beyond memory image size {mem_size}"
            );
        }
        let host_end = mapping
            .base_host_virt_addr
            .checked_add(size)
            .context("mapping host range overflow")?;
        host_ranges.push((mapping.base_host_virt_addr, host_end, index));
        file_ranges.push((mapping.offset, file_end, index));
    }

    host_ranges.sort_unstable();
    for adjacent in host_ranges.windows(2) {
        let (left_start, left_end, left_index) = adjacent[0];
        let (right_start, right_end, right_index) = adjacent[1];
        if right_start < left_end {
            anyhow::bail!(
                "host ranges overlap: mapping {left_index} [{left_start:#x}, {left_end:#x}) and \
                 mapping {right_index} [{right_start:#x}, {right_end:#x})"
            );
        }
    }

    file_ranges.sort_unstable();
    for adjacent in file_ranges.windows(2) {
        let (left_start, left_end, left_index) = adjacent[0];
        let (right_start, right_end, right_index) = adjacent[1];
        if right_start < left_end {
            anyhow::bail!(
                "snapshot ranges overlap: mapping {left_index} [{left_start}, {left_end}) and \
                 mapping {right_index} [{right_start}, {right_end})"
            );
        }
    }
    Ok(())
}

/// One message of a clone's handshake and the descriptor that came with it, close-on-exec.
///
/// The descriptor is the clone's userfaultfd. Received without the flag (`recv_with_fd`)
/// it stayed open across the exec of every process this one started afterwards.
fn receive_handshake(
    stream: &std::os::unix::net::UnixStream,
    buffer: &mut [u8],
) -> std::io::Result<(usize, Option<std::os::fd::OwnedFd>)> {
    let (read, mut descriptors) = crate::network::netns_agent::receive_packet(stream, buffer)?;
    // The handshake carries one descriptor; any other is closed here.
    descriptors.truncate(1);
    Ok((read, descriptors.pop()))
}

/// Say in the VM's runtime directory `dir` where its memory is in its VMM, for `snapshot
/// prefault-list`. A VM without the file runs as well, so a failure is logged. Only the owner may
/// read it, whatever the umask: addresses in a process are not for others.
pub(super) fn write_map(dir: &Path, vmm: &PeerVmm, regions: &[GuestRegionUffdMapping]) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(crate::storage::prefault_list::map_file(vmm.pid));
    let written = serde_json::to_vec(regions)
        .map_err(anyhow::Error::from)
        .and_then(|json| {
            let new = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path);
            Ok(new?.write_all(&json)?)
        });
    if let Err(error) = written {
        warn!(target: "uffd", path = %path.display(), %error, "could not say where the VM's memory is");
    }
}

/// Complete the handshake with a newly connected Firecracker.
///
/// MINOR mode is a two-message exchange (fcvm speaks first):
/// 1. fcvm sends the shared backing memfd over `SCM_RIGHTS`,
/// 2. Firecracker maps it `MAP_PRIVATE`, registers a userfaultfd in
///    `UFFDIO_REGISTER_MODE_MINOR`, and replies with the mappings JSON + that uffd.
///
/// `backing` is that memfd. COPY mode has none and skips step 1 — Firecracker allocates anonymous memory itself and sends only
/// the mappings + uffd.
pub(super) async fn handshake(
    stream: tokio::net::UnixStream,
    backing: Option<&File>,
    mem_size: usize,
) -> Result<(Uffd, Vec<GuestRegionUffdMapping>)> {
    let std_stream = stream.into_std().context("converting to std stream")?;
    // Keep non-blocking — AsyncFd handles readiness
    // SAFETY: the `AsyncFd` owns the stream, which closes only on drop, and the handshake
    // never replaces it through `get_mut`.
    let async_stream = unsafe { AsyncFd::register(std_stream) }
        .map_err(std::io::Error::from)
        .context("creating AsyncFd for handshake socket")?;

    if let Some(backing) = backing {
        send_backing_fd(&async_stream, backing).await?;
    }

    // 4096 bytes for JSON message buffer (unrelated to page size)
    let mut message_buf = vec![0u8; 4096];

    // Wait for data to arrive, then recv with fd passing
    let (bytes_read, uffd_fd_opt) = loop {
        let mut guard = async_stream.readable().await?;
        match receive_handshake(guard.get_inner(), &mut message_buf) {
            Ok(result) => break result,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                guard.clear_ready();
                continue;
            }
            Err(e) => return Err(e).context("receiving UFFD from Firecracker"),
        }
    };

    let uffd_file = uffd_fd_opt.ok_or_else(|| anyhow!("no UFFD file descriptor received"))?;

    message_buf.resize(bytes_read, 0);

    // Parse JSON message containing memory region mappings
    let message = String::from_utf8(message_buf).context("parsing message as UTF-8")?;
    let mappings: Vec<GuestRegionUffdMapping> =
        serde_json::from_str(&message).context("parsing memory mappings JSON")?;

    validate_mappings(&mappings, mem_size)?;

    // Convert File to Uffd
    let uffd = unsafe { Uffd::from_raw_fd(uffd_file.into_raw_fd()) };

    Ok((uffd, mappings))
}

/// Send the shared backing memfd to a connecting Firecracker over `SCM_RIGHTS`.
async fn send_backing_fd(
    async_stream: &AsyncFd<std::os::unix::net::UnixStream>,
    backing: &File,
) -> Result<()> {
    // Payload is ignored by the receiver; SCM_RIGHTS needs at least one data byte.
    const HELLO: &[u8] = b"FCVM_UFFD_MINOR_BACKING";
    loop {
        let mut guard = async_stream.writable().await?;
        match guard.get_inner().send_with_fd(HELLO, backing.as_raw_fd()) {
            Ok(_) => return Ok(()),
            Err(e) if e.errno() == libc::EWOULDBLOCK || e.errno() == libc::EAGAIN => {
                guard.clear_ready();
                continue;
            }
            Err(e) => return Err(e).context("sending backing memfd to Firecracker"),
        }
    }
}

/// Create, populate, **seal**, and reopen read-only the shared memfd that MINOR-mode
/// clones map `MAP_PRIVATE`.
///
/// The returned fd is what every clone receives over `SCM_RIGHTS`, so it must not be able
/// to modify the golden snapshot: kernel CoW only covers *mapped* writes, and an unsealed
/// fd could `pwrite(2)`/`ftruncate(2)` the backing file — or be reopened `O_RDWR` via
/// `/proc/self/fd` — corrupting the snapshot for every other clone. Two independent locks
/// close that door:
///
/// * the inode is sealed `F_SEAL_SEAL|F_SEAL_SHRINK|F_SEAL_GROW|F_SEAL_WRITE` once
///   populated (verified to work for `MFD_HUGETLB` on this kernel), which makes every
///   write path fail no matter how the fd is reopened: `write(2)` EPERM (hugetlbfs has no
///   write support at all and fails EINVAL even unsealed), `ftruncate(2)` EPERM,
///   `mmap(MAP_SHARED, PROT_WRITE)` EPERM;
/// * the fd actually handed out is an `O_RDONLY` reopen, so plain `pwrite(2)` on it is
///   EBADF before the seals even get a say.
///
/// `MAP_PRIVATE` mappings (any PROT) and `UFFDIO_CONTINUE` are unaffected by both —
/// proven by `test_backing_memfd_is_sealed_and_serves_minor_faults` and the
/// `/tmp/uffdproto/seal_reserve.c` kernel probe.
///
/// The memfd is resident for as long as the server lives (shmem is unswappable on a host
/// with no swap), so it is the fixed cost of the whole scheme — every byte written here is
/// paid once and then shared by every clone. Two rules govern what gets written:
///
/// * **All-zero pages are left as holes (shmem only).** The first clone to read a hole takes
///   an ordinary fault; `shmem_fault` allocates the folio *in the inode's page cache*
///   (`shmem_get_folio_gfp(..., SGP_CACHE, ...)`) regardless of `VM_SHARED`, so every later
///   clone finds it there and faults MINOR onto the same physical page. Sharing is preserved
///   and the resident cost drops to the snapshot's non-zero footprint (measured: 63% of a
///   1 GiB idle alpine/nginx snapshot is zero pages). The returned [`HoleMap`] lists each of
///   them. `UFFDIO_CONTINUE` refuses a page that is not in the memfd, and a clone's touch
///   fills a hole without telling the server, so replay asks the memfd which of them are
///   still holes ([`MemfdHoles`]).
/// * **hugetlb is populated in full.** `hugetlb_no_page()` only calls
///   `hugetlb_add_to_page_cache()` when `vma->vm_flags & VM_MAYSHARE`; on our `MAP_PRIVATE`
///   VMA a hole fault allocates an *anonymous* huge page instead, one per clone. Leaving
///   holes there would silently destroy the sharing this whole path exists for.
fn create_backing_memfd(
    snapshot_id: &str,
    mut mem_file: &File,
    mem_size: usize,
    hugepages: bool,
) -> Result<(File, HoleMap)> {
    use std::io::Read;

    let page_size = if hugepages { HUGE_PAGE_2M } else { 4096 };
    // hugetlbfs rounds allocations to whole huge pages; size the memfd accordingly so the
    // final partial page is still fully backed.
    let backing_size = mem_size.div_ceil(page_size) * page_size;

    if hugepages {
        preflight_hugepages(
            backing_size / HUGE_PAGE_2M,
            "a MINOR-mode snapshot backing (hugetlb backings are populated in full)",
        )?;
    }

    let name = std::ffi::CString::new(format!("fcvm-snap-{snapshot_id}"))
        .context("building memfd name")?;
    let mut flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
    if hugepages {
        flags |= libc::MFD_HUGETLB | libc::MFD_HUGE_2MB;
    }
    // SAFETY: `name` is a valid NUL-terminated string that outlives the call.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), flags) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        anyhow::bail!(
            "memfd_create(hugetlb={hugepages}) failed: {err} — MINOR-mode restore needs a \
             shmem or hugetlbfs backing file"
        );
    }
    // SAFETY: `fd` is a fresh, owned file descriptor.
    let backing = unsafe { File::from_raw_fd(fd) };
    backing
        .set_len(backing_size as u64)
        .context("sizing backing memfd")?;

    // Populate: mmap the memfd MAP_SHARED and stream the snapshot file into it.
    let mut dest = unsafe {
        memmap2::MmapOptions::new()
            .len(backing_size)
            .map_mut(&backing)
            .context("mmapping backing memfd for population")?
    };

    let start = std::time::Instant::now();
    // Read through a scratch buffer so an all-zero page can be SKIPPED: touching `dest`
    // is what allocates a folio, so not touching it leaves a hole.
    let chunk_len = (8 * 1024 * 1024usize).next_multiple_of(page_size);
    let mut scratch = vec![0u8; chunk_len];
    let zero_page = vec![0u8; page_size];
    let mut offset = 0usize;
    let mut resident_pages = 0usize;
    let mut hole_pages = 0usize;
    let mut holes = HoleMap::new(mem_size);
    while offset < mem_size {
        let end = (offset + chunk_len).min(mem_size);
        let len = end - offset;
        mem_file
            .read_exact(&mut scratch[..len])
            .with_context(|| format!("reading snapshot memory at offset {offset}"))?;
        let mut p = 0usize;
        while p < len {
            let plen = page_size.min(len - p);
            let src = &scratch[p..p + plen];
            if !hugepages && plen == page_size && src == &zero_page[..] {
                holes.insert(offset + p, plen);
                hole_pages += 1;
            } else {
                dest[offset + p..offset + p + plen].copy_from_slice(src);
                resident_pages += 1;
            }
            p += plen;
        }
        offset = end;
    }
    // Tail beyond the snapshot file (hugetlb rounding) stays zero — `set_len` guarantees it.
    // Must be unmapped BEFORE sealing: F_SEAL_WRITE refuses while writable shared
    // mappings exist.
    drop(dest);

    let backing_ro = seal_read_only(backing)?;

    // The snapshot file's page cache is dead weight now: every clone reads the memfd.
    // SAFETY: fadvise on a valid fd with a whole-file range.
    unsafe {
        libc::posix_fadvise(mem_file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }

    info!(
        target: "uffd",
        snapshot = %snapshot_id,
        mem_size_mb = mem_size / (1024 * 1024),
        backing_mb = backing_size / (1024 * 1024),
        resident_mb = resident_pages * page_size / (1024 * 1024),
        hole_mb = hole_pages * page_size / (1024 * 1024),
        hugepages,
        populate_ms = start.elapsed().as_millis(),
        "populated, sealed and reopened read-only the shared backing memfd for MINOR-mode restore"
    );

    Ok((backing_ro, holes))
}

/// Seal a memfd so that nothing can change it any more, and reopen it read-only. The caller has
/// dropped every writable mapping of it.
pub(super) fn seal_read_only(backing: File) -> Result<File> {
    // Seal the inode so nothing — not this fd, not any /proc/self/fd reopen of it in a
    // clone — can ever modify the populated snapshot again.
    let seals = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
    // SAFETY: fcntl(F_ADD_SEALS) on an owned memfd created with MFD_ALLOW_SEALING; the
    // only writable mapping was just dropped.
    if unsafe { libc::fcntl(backing.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(std::io::Error::last_os_error()).context("sealing backing memfd (F_ADD_SEALS)");
    }
    // SAFETY: fcntl(F_GET_SEALS) on an owned fd.
    let got = unsafe { libc::fcntl(backing.as_raw_fd(), libc::F_GET_SEALS) };
    anyhow::ensure!(
        got >= 0 && (got & seals) == seals,
        "backing memfd seals did not stick (want {seals:#x}, got {got:#x}) — refusing to hand \
         a writable snapshot fd to clones"
    );

    // Hand out an O_RDONLY reopen of the sealed inode, not the O_RDWR original.
    let backing_ro = File::open(format!("/proc/self/fd/{}", backing.as_raw_fd()))
        .context("reopening sealed backing memfd read-only")?;
    drop(backing);
    Ok(backing_ro)
}

/// Refuse an allocation the host hugepage pool cannot hold.
///
/// hugetlb pages are neither swappable nor reclaimable, so exhaustion is not "slow" — it
/// is `ENOMEM`/`SIGBUS`. Checking `Free - Rsvd` up front turns that into an explanatory
/// error at the point of the decision instead of a dead process later.
fn preflight_hugepages(needed_pages: usize, what: &str) -> Result<()> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").context("reading /proc/meminfo")?;
    let field = |name: &str| -> Option<usize> {
        meminfo.lines().find_map(|l| {
            let rest = l.strip_prefix(name)?;
            rest.split_whitespace().next()?.parse().ok()
        })
    };
    let free = field("HugePages_Free:").unwrap_or(0);
    let rsvd = field("HugePages_Rsvd:").unwrap_or(0);
    let usable = free.saturating_sub(rsvd);
    if usable < needed_pages {
        anyhow::bail!(
            "hugepage pool too small for {what}: need {needed_pages} x 2MiB ({} MiB) but only \
             {usable} are usable (HugePages_Free={free}, HugePages_Rsvd={rsvd}). \
             Raise vm.nr_hugepages.",
            needed_pages * 2
        );
    }
    Ok(())
}

/// Admission check for spawning one hugepage-backed UFFD clone.
///
/// Every hugepage clone can consume up to the FULL guest size in private huge pages: in
/// MINOR mode each guest write CoWs a 2 MiB page out of the shared backing (and the
/// kernel *reserves* the full range at restore — see `guest_memory_from_uffd_minor` in
/// the Firecracker fork — so an unservable clone fails its mmap with ENOMEM instead of
/// taking a SIGBUS mid-run); in COPY mode every faulted page is a fresh private huge
/// page. This check exists to fail with an explanation *before* spawning Firecracker.
/// It is advisory (another clone can win the race for the same pages); the authoritative,
/// race-free gate for MINOR clones is the kernel's hugetlb reservation at restore time.
pub fn preflight_clone_hugepages(memory_mib: usize) -> Result<()> {
    let needed_pages = (memory_mib * 1024 * 1024).div_ceil(HUGE_PAGE_2M);
    preflight_hugepages(
        needed_pages,
        "a hugepage-backed clone (worst case every guest page is privately copied-on-write; \
         MINOR-mode restore reserves the full guest size up front so a running guest can \
         never SIGBUS)",
    )
}

#[cfg(test)]
mod tests {
    /// A guest that reboots gets another Firecracker in the same directory, whose memory is elsewhere.
    #[tokio::test]
    async fn the_map_of_a_vms_memory_names_the_process_it_is_of() {
        use crate::storage::prefault_list::map_file;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (ours, _theirs) = tokio::net::UnixStream::pair().unwrap();
        let peer = PeerVmm::from_stream(&ours).unwrap();
        write_map(dir.path(), &peer, &[]);
        let this = std::process::id();
        let map = std::fs::metadata(dir.path().join(map_file(this))).unwrap();
        assert_eq!(map.permissions().mode() & 0o777, 0o600);
        assert!(!dir.path().join(map_file(this + 1)).exists());
    }

    /// #1007: the fail-closed path records the failure for the clone before it signals the
    /// VMM, so a clone that reaps a VMM this server killed always finds the record.
    #[test]
    fn the_fail_closed_kill_is_recorded_before_it_is_sent() {
        let source = include_str!("server.rs");
        let code = &source[..source.find("#[cfg(test)]\nmod tests {").unwrap()];
        let start = code
            .find("async fn serve_clone_fail_closed(")
            .expect("no serve_clone_fail_closed");
        let body = &code[start..start + code[start..].find("\n}\n").unwrap()];
        let recorded = body
            .find("peer.record_failure(&reason).await")
            .expect("the fail-closed path does not record its failure");
        let killed = body
            .find("peer.kill_now(&reason)")
            .expect("the fail-closed path does not kill the VMM");
        assert!(
            recorded < killed,
            "the VMM is killed before the failure is recorded"
        );
        // A failed fault service kills in its own finalization, ahead of the caller's.
        let start = code
            .find("async fn handle_vm_page_faults(")
            .expect("no handle_vm_page_faults");
        let body = &code[start..start + code[start..].find("\n}\n").unwrap()];
        let recorded = body
            .find("peer.record_failure(")
            .expect("a failed fault service kills the VMM without recording why");
        assert!(
            recorded < body.find("peer.kill_now(").expect("no kill"),
            "a failed fault service kills the VMM before it records why"
        );
        assert!(
            body.contains("served.and_then(|()| gate.pool_had_a_page(page_size))"),
            "a VMM that a marker ended reads as a clone that finished"
        );
        // The record's timeout bounds it only if the blocking write runs off this task: a
        // write the filesystem never answers would otherwise hold the kill forever.
        let start = code
            .find("async fn record_failure(")
            .expect("no record_failure");
        let body = &code[start..start + code[start..].find("\n    }\n").unwrap()];
        assert!(
            body.contains("spawn_blocking(move || super::failure::write_failure("),
            "record_failure writes the failure file on the async task: {body}"
        );
        assert!(
            !body.contains("\n            super::failure::write_failure("),
            "record_failure still writes the failure file inline"
        );
        assert!(
            !body.contains("state_dir") && !body.contains("StateManager"),
            "record_failure looks a clone up when it writes: {body}"
        );
    }

    /// #3137: a VMM that a poison marker ended has exited, and been reaped, by the time the
    /// server records why. Its clone gets the reason. Once that clone is gone, a late record
    /// must not land on the other VM of the same fcvm process.
    #[tokio::test]
    async fn a_late_failure_is_recorded_for_its_own_clone_or_for_none() {
        use super::super::failure::read_failure;
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let manager = crate::state::StateManager::new(state_dir.clone());
        manager.init().await.unwrap();
        // This process stands for the clones' fcvm: it is the parent of each VMM.
        let clone = |name: &str| {
            let runtime_dir = dir.path().join(name);
            std::fs::create_dir(&runtime_dir).unwrap();
            let mut state = crate::state::VmState::new(name.into(), "alpine".into(), 1, 128);
            state.pid = Some(std::process::id());
            state.config.vm_runtime_dir = Some(runtime_dir.clone());
            (state, runtime_dir)
        };
        let (first, first_dir) = clone("vm-first");
        manager.save_state(&first).await.unwrap();

        let exited_after_its_lookup = || async {
            let mut vmm = spawn_victim();
            let peer = PeerVmm::from_pid(vmm.id()).unwrap();
            peer.bind_clone(state_dir.clone()).await.unwrap();
            vmm.kill().unwrap();
            vmm.wait().unwrap();
            assert!(!PeerVmm::still_runs(&peer.pidfd));
            peer
        };
        let in_time = exited_after_its_lookup().await;
        let late = exited_after_its_lookup().await;
        in_time.record_failure("the pool is used up").await;
        assert_eq!(
            read_failure(&first_dir).as_deref(),
            Some("the pool is used up")
        );
        // The caller's record after the kill does not write a second one.
        in_time.record_failure("later").await;
        assert_eq!(
            read_failure(&first_dir).as_deref(),
            Some("the pool is used up")
        );

        // The first clone is gone, and its fcvm process has another VM.
        manager.delete_state("vm-first").await.unwrap();
        std::fs::remove_dir_all(&first_dir).unwrap();
        let (second, second_dir) = clone("vm-second");
        manager.save_state(&second).await.unwrap();
        late.record_failure("the first clone's failure").await;
        assert_eq!(read_failure(&second_dir), None);
        assert!(!first_dir.exists());

        // A lookup that ends after its VMM did finds the second VM too, and binds nothing.
        let mut vmm = spawn_victim();
        let peer = PeerVmm::from_pid(vmm.id()).unwrap();
        vmm.kill().unwrap();
        // Not reaped, so `/proc` still names its parent.
        eventually("the VMM has exited", || has_exited(vmm.id())).await;
        peer.bind_clone(state_dir.clone()).await.unwrap();
        peer.record_failure("the first clone's failure").await;
        assert_eq!(read_failure(&second_dir), None);
        vmm.wait().unwrap();
    }

    /// The server does not wait for the lookup it starts at admission, so a clone whose
    /// handshake or first fault fails at once is recorded while the lookup still runs. The
    /// record waits for it: the lookup is held here behind the runtime's two blocking threads,
    /// two because it reads its files on one of them while it occupies the other.
    #[test]
    fn a_failure_during_the_clones_lookup_is_still_recorded() {
        use super::super::failure::read_failure;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let runtime_dir = dir.path().join("vm-early");
        std::fs::create_dir(&runtime_dir).unwrap();
        runtime.block_on(async {
            let manager = crate::state::StateManager::new(state_dir.clone());
            manager.init().await.unwrap();
            let mut state = crate::state::VmState::new("vm-early".into(), "alpine".into(), 1, 128);
            state.pid = Some(std::process::id());
            state.config.vm_runtime_dir = Some(runtime_dir.clone());
            manager.save_state(&state).await.unwrap();

            let mut vmm = spawn_victim();
            let peer = PeerVmm::from_pid(vmm.id()).unwrap();
            let release = Arc::new(std::sync::Barrier::new(3));
            for _ in 0..2 {
                let held = Arc::clone(&release);
                tokio::task::spawn_blocking(move || held.wait());
            }
            peer.bind_clone(state_dir);
            let mut record = Box::pin(peer.record_failure("the first fault failed"));
            // One poll: the record has run as far as it gets while the lookup is held.
            tokio::select! {
                biased;
                _ = &mut record => {}
                _ = std::future::ready(()) => {}
            }
            release.wait();
            record.await;
            vmm.kill().unwrap();
            vmm.wait().unwrap();
        });
        assert_eq!(
            read_failure(&runtime_dir).as_deref(),
            Some("the first fault failed")
        );
    }

    /// The userfaultfd a clone's VMM sends arrives close-on-exec, so no process this one
    /// starts later holds it.
    #[test]
    fn the_handshake_descriptor_is_close_on_exec() {
        let (tx, rx) = std::os::unix::net::UnixStream::pair().unwrap();
        let file = File::open("/dev/null").unwrap();
        tx.send_with_fd(&b"[]"[..], file.as_raw_fd()).unwrap();
        let mut buffer = [0u8; 16];
        let (read, descriptor) = receive_handshake(&rx, &mut buffer).unwrap();
        assert_eq!(&buffer[..read], b"[]");
        let descriptor = descriptor.expect("the message's descriptor");
        // SAFETY: fcntl with F_GETFD takes no pointers.
        let flags = unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_GETFD) };
        // -1 has every bit set, so a failed call would read as the flag being there.
        assert!(
            flags >= 0,
            "F_GETFD failed: {}",
            std::io::Error::last_os_error()
        );
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    }

    use super::*;
    use nix::fcntl::{Flock, FlockArg};

    /// A handler slower between a read and its next step than an optimised build is, for the
    /// test thread that sets it: every read of events is followed by a busy wait. An
    /// unoptimised build took 3.1 us from a read to its retry (#2489).
    pub(super) mod slow_handler {
        use std::cell::Cell;
        use std::time::{Duration, Instant};

        thread_local! {
            static AFTER_A_READ: Cell<Duration> = const { Cell::new(Duration::ZERO) };
        }

        pub(in crate::uffd::server) fn after_a_read() {
            let wait = AFTER_A_READ.get();
            if !wait.is_zero() {
                let started = Instant::now();
                while started.elapsed() < wait {
                    std::hint::spin_loop();
                }
            }
        }

        /// Slow this thread's handler down until the guard is dropped.
        pub(in crate::uffd::server) fn by(wait: Duration) -> impl Drop {
            struct Restore;
            impl Drop for Restore {
                fn drop(&mut self) {
                    AFTER_A_READ.set(Duration::ZERO);
                }
            }
            AFTER_A_READ.set(wait);
            Restore
        }
    }

    /// The progress report's queue check sees an event waiting and an empty queue.
    #[test]
    fn a_waiting_event_is_seen_without_reading_it() {
        let (read, write) = nix::unistd::pipe().unwrap();
        assert!(
            !readable_now(read.as_raw_fd()),
            "an empty pipe reads as queued"
        );
        nix::unistd::write(&write, b"x").unwrap();
        assert!(
            readable_now(read.as_raw_fd()),
            "a queued byte reads as empty"
        );
        assert!(readable_now(read.as_raw_fd()), "looking consumed the byte");
    }

    /// The fault trace is only useful if `faultanalyze.py` can read it, and that reader is
    /// hardcoded to `struct.unpack_from("<QQQ", data, i * 24)`. Encoding drift here would not
    /// fail anything — it would silently reinterpret offsets as timestamps and yield a
    /// confident wrong answer, so the layout is pinned against the exact reader.
    #[test]
    fn fault_trace_writes_the_little_endian_triples_faultanalyze_reads() {
        const RECORD_BYTES: usize = 24;
        let dir = tempfile::tempdir().expect("create trace directory");
        let path = dir.path().join("trace.faults");

        let mut trace = FaultTrace {
            path: path.clone(),
            origin: std::time::Instant::now(),
            records: Vec::new(),
        };
        // Recorded in demand order (by the second field), as the handler reads faults, so
        // the file keeps it; the_fault_trace_is_written_in_demand_order covers the sort.
        trace.record(u64::MAX, 0, u64::MAX);
        trace.record(0x1000, 10, 20);
        drop(trace);

        let raw = std::fs::read(&path).expect("trace file written on drop");
        assert_eq!(raw.len(), 2 * RECORD_BYTES, "one 24-byte triple per fault");

        // Decode exactly as faultanalyze.py does.
        let decoded: Vec<[u64; 3]> = raw
            .as_chunks::<RECORD_BYTES>()
            .0
            .iter()
            .map(|rec| {
                let field = |i: usize| {
                    u64::from_le_bytes(rec[i * 8..i * 8 + 8].try_into().expect("8-byte field"))
                };
                [field(0), field(1), field(2)]
            })
            .collect();
        assert_eq!(decoded, vec![[u64::MAX, 0, u64::MAX], [0x1000, 10, 20]]);
    }

    /// A fault parked on EAGAIN is still blocking its vCPU, so its trace interval must
    /// end at the retry that resolved it. Closing it around the FAILED ioctl reports the
    /// EAGAIN as the resolution cost, and faultanalyze.py reads these intervals as exact
    /// ioctl service time, so every fault parked behind `mmap_changing` would understate it.
    #[test]
    fn a_parked_fault_is_timed_to_its_retry_not_to_the_eagain() {
        const PAGE: usize = 0x4000;
        const OFFSET: u64 = 0x8000;
        const PARKED: std::time::Duration = std::time::Duration::from_millis(20);

        let dir = tempfile::tempdir().expect("create trace directory");
        let path = dir.path().join("parked.faults");
        let origin = std::time::Instant::now();
        let mut state = VmState {
            hand_over: HandOverState::Not,
            fault_count: 0,
            routing: FaultRouting::default(),
            fault_around: FaultAroundStats::default(),
            parked_faults: ParkedFaults::default(),
            removed: RemovedPages::default(),
            given_back: GivenBackStats::default(),
            hole_zero_filled: 0,
            zero_page_refused: false,
            replaying: false,
            read_batch: READ_BATCH,
            fault_workers: None,
            replay_progress: None,
            replay_limit: ReplayLimit::NONE,
            recorded: None,
            recording_sink: None,
            record_until: None,
            service_ended: None,
            started: origin,
            trace: Some(FaultTrace {
                path: path.clone(),
                origin,
                records: Vec::new(),
            }),
        };

        let t0 = state.trace.as_ref().expect("trace").now_ns();
        state
            .parked_faults
            .park(PAGE, OFFSET as usize, false, Some(t0));
        assert_eq!(
            state.trace.as_ref().expect("trace").records.len(),
            0,
            "parking must not close the interval; the vCPU is still blocked"
        );

        // The vCPU stays blocked for as long as the fault is parked.
        std::thread::sleep(PARKED);

        let parked = state
            .parked_faults
            .by_page
            .remove(&PAGE)
            .expect("the fault is parked");
        state.close_parked_trace(&parked);

        let recorded = state.trace.as_ref().expect("trace").records.clone();
        assert_eq!(recorded.len(), 1, "one interval per resolved fault");
        let [offset, start, end] = recorded[0];
        assert_eq!(offset, OFFSET);
        assert_eq!(start, t0, "the interval still starts at the first attempt");
        let held_ms = (end - start) / 1_000_000;
        assert!(
            held_ms >= 15,
            "the interval must span the park: {held_ms}ms recorded for a fault held \
             {PARKED:?}, so the retry that freed the vCPU was not what closed it"
        );
    }

    /// A full demand batch means events remain queued. Speculative replay must not issue an
    /// ioctl until those faults have had another bounded drain turn.
    #[test]
    fn replay_batch_full_drains_demand_before_prefetching() {
        let steps = replay_steps_after_drain(DrainOutcome::BatchFull);
        assert!(
            steps.contains(&ReplayStep::DrainAgain) && !steps.contains(&ReplayStep::Populate),
            "BatchFull leaves demand faults queued; prefetch must wait for another drain"
        );
    }

    /// A parked MINOR fault must be retried after every bounded drain. Otherwise sustained
    /// BatchFull traffic skips both its retry and the fail-closed deadline indefinitely.
    #[test]
    fn replay_batch_full_retries_parked_continues_before_draining_again() {
        assert_eq!(
            replay_steps_after_drain(DrainOutcome::BatchFull),
            &[ReplayStep::RetryPending, ReplayStep::DrainAgain],
            "BatchFull must retry parked faults before yielding for the next drain"
        );
    }

    #[test]
    fn replay_waits_for_parked_demand_before_speculative_population() {
        assert_eq!(
            replay_after_retry(true),
            ReplayAfterRetry::WaitForPending,
            "an unresolved demand fault must block speculative population"
        );
        assert_eq!(replay_after_retry(false), ReplayAfterRetry::Populate);
    }

    /// Once serving fails, the clone can be frozen on its next fault. Stopping the VMM is
    /// therefore the first finalization action; scheduling hint persistence is cleanup.
    #[test]
    fn failed_fault_service_kills_before_working_set_persistence() {
        assert_eq!(
            fault_finalization_steps(true),
            &[FaultFinalizationStep::Kill, FaultFinalizationStep::Persist,],
            "a failed handler must kill the VMM before scheduling persistence"
        );
    }

    /// A working-set file is only a performance hint. Even while a snapshot operation holds
    /// the generation lease, finishing a clone must release its admission slot and let the
    /// Tokio runtime shut down; persistence may continue on its detached worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn working_set_persistence_does_not_gate_clone_finalization() {
        let fixture = tempfile::tempdir().unwrap();
        let memory_path = fixture.path().join("memory.bin");
        let config_path = fixture.path().join("config.json");
        let generation_lock_path = fixture.path().join("snapshot.lock");
        std::fs::write(&memory_path, vec![0u8; 64 * 4096]).unwrap();
        std::fs::write(&config_path, b"generation-1").unwrap();
        let store = Arc::new(
            WorkingSetStore::open(
                &memory_path,
                64 * 4096,
                &config_path,
                &generation_lock_path,
                &WorkingSetKey::UNKEYED,
            )
            .unwrap(),
        );

        let generation_file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&generation_lock_path)
            .unwrap();
        let generation_guard = Flock::lock(generation_file, FlockArg::LockExclusive).unwrap();

        let mut observed = store.recorder();
        observed.insert_range(0, 4096);
        let persistence = WorkingSetPersistence::new(Arc::clone(&store)).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        // Capacity one is deliberate: on the RED path the receive times out while I/O is
        // parked, then cleanup releases the lease and joins the thread. Its late completion
        // signal must not itself block that cleanup join.
        let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(1);
        let runtime_thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            started_tx.send(()).unwrap();
            runtime.block_on(async move {
                persistence.schedule("vm-parked-persistence", observed);
            });
            drop(runtime);
            finished_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();

        // The worker cannot take its shared generation lease while this exclusive lease is
        // held. Clone finalization and dropping an otherwise idle Tokio runtime must still
        // finish, because neither owns or joins the detached persistence worker.
        let clone_finalization_finished = finished_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        generation_guard.unlock().unwrap();
        runtime_thread.join().unwrap();

        let persistence_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&store) != 1 {
            assert!(
                std::time::Instant::now() < persistence_deadline,
                "detached persistence worker did not drain and exit after the lease was released"
            );
            tokio::task::yield_now().await;
        }
        assert!(
            WorkingSetStore::path_for(&memory_path, &crate::uffd::WorkingSetKey::UNKEYED).exists(),
            "the drained persistence worker must publish the queued union"
        );
        assert!(
            clone_finalization_finished,
            "working-set I/O gated clone finalization, retaining its admission slot and \
             blocking server shutdown"
        );
    }

    #[test]
    fn prefetch_setting_accepts_only_explicit_on_or_off() {
        assert_eq!(Prefetch::parse("on").unwrap(), Prefetch::On);
        assert_eq!(Prefetch::parse("off").unwrap(), Prefetch::Off);
        assert!(Prefetch::parse("true").is_err());
        assert!(Prefetch::parse("").is_err());
    }

    #[test]
    fn record_window_parses_whole_seconds_only() {
        assert_eq!(parse_record_window("0").unwrap(), Duration::from_secs(0));
        assert_eq!(
            parse_record_window(" 300 ").unwrap(),
            Duration::from_secs(300)
        );
        assert!(parse_record_window("5s").is_err());
        assert!(parse_record_window("-1").is_err());
        assert!(parse_record_window("").is_err());
    }

    /// Issue #858: a clone that outlives its recording window must keep being SERVED but
    /// stop being RECORDED, or the persisted hint grows into the clone's lifetime
    /// footprint (measured: hours of uptime took a 128 GiB guest's hint from 6.5 GiB to
    /// 122 GiB). With the window forced to zero, a resolved fault must record nothing.
    #[test]
    fn a_fault_past_the_recording_window_is_not_recorded() {
        let mem_len = 64 * 4096u64;
        let started = std::time::Instant::now();

        let mut past_window = VmState {
            hand_over: HandOverState::Not,
            fault_count: 0,
            routing: FaultRouting::default(),
            fault_around: FaultAroundStats::default(),
            parked_faults: ParkedFaults::default(),
            removed: RemovedPages::default(),
            given_back: GivenBackStats::default(),
            hole_zero_filled: 0,
            zero_page_refused: false,
            replaying: false,
            read_batch: READ_BATCH,
            fault_workers: None,
            replay_progress: None,
            replay_limit: ReplayLimit::NONE,
            recorded: Some(PageSet::empty(mem_len)),
            recording_sink: None,
            record_until: Some(started), // zero-length window: closed before any fault
            service_ended: None,
            started,
            trace: None,
        };
        let fault_time = started + Duration::from_secs(1);
        if let Some((recorder, stamp)) = past_window.fault_recorder(fault_time) {
            recorder.insert_range_at(0, 4096, stamp);
        }
        assert!(
            past_window.recorded.as_ref().unwrap().is_empty(),
            "a fault resolved past the recording window must not be recorded"
        );

        // Positive control: the same fault inside the window IS recorded, so the gate
        // above cannot pass by never recording anything.
        let mut in_window = VmState {
            hand_over: HandOverState::Not,
            fault_count: 0,
            routing: FaultRouting::default(),
            fault_around: FaultAroundStats::default(),
            parked_faults: ParkedFaults::default(),
            removed: RemovedPages::default(),
            given_back: GivenBackStats::default(),
            hole_zero_filled: 0,
            zero_page_refused: false,
            replaying: false,
            read_batch: READ_BATCH,
            fault_workers: None,
            replay_progress: None,
            replay_limit: ReplayLimit::NONE,
            recorded: Some(PageSet::empty(mem_len)),
            recording_sink: None,
            record_until: started.checked_add(DEFAULT_PREFETCH_RECORD_WINDOW),
            service_ended: None,
            started,
            trace: None,
        };
        if let Some((recorder, stamp)) = in_window.fault_recorder(fault_time) {
            recorder.insert_range_at(0, 4096, stamp);
        }
        assert_eq!(
            in_window.recorded.as_ref().unwrap().len(),
            1,
            "a fault inside the window must still be recorded"
        );
    }

    /// Issue #858, store level: a clone whose faults all land past its recording window
    /// must contribute zero learned pages to the snapshot's working set, while a clone
    /// faulting inside the window still teaches the store.
    #[test]
    fn observations_past_the_window_contribute_no_learned_pages() {
        let fixture = tempfile::tempdir().unwrap();
        let memory_path = fixture.path().join("memory.bin");
        let config_path = fixture.path().join("config.json");
        let generation_lock_path = fixture.path().join("snapshot.lock");
        let mem_len = 64 * 4096u64;
        std::fs::write(&memory_path, vec![0u8; mem_len as usize]).unwrap();
        std::fs::write(&config_path, b"generation-1").unwrap();
        let store = Arc::new(
            WorkingSetStore::open(
                &memory_path,
                mem_len,
                &config_path,
                &generation_lock_path,
                &WorkingSetKey::UNKEYED,
            )
            .unwrap(),
        );

        let persistence = WorkingSetPersistence::new(Arc::clone(&store)).unwrap();
        let started = std::time::Instant::now();
        let fault_time = started + Duration::from_secs(1);
        let clone_state = |window: Duration| VmState {
            hand_over: HandOverState::Not,
            fault_count: 0,
            routing: FaultRouting::default(),
            fault_around: FaultAroundStats::default(),
            parked_faults: ParkedFaults::default(),
            removed: RemovedPages::default(),
            given_back: GivenBackStats::default(),
            hole_zero_filled: 0,
            zero_page_refused: false,
            replaying: false,
            read_batch: READ_BATCH,
            fault_workers: None,
            replay_progress: None,
            replay_limit: ReplayLimit::NONE,
            recorded: Some(store.recorder()),
            recording_sink: Some(RecordingSink {
                store: Arc::clone(&store),
                persistence: Some(persistence.clone()),
            }),
            record_until: started.checked_add(window),
            service_ended: None,
            started,
            trace: None,
        };

        // Every fault of this clone lands after its (zero-length) window.
        let mut late = clone_state(Duration::ZERO);
        for offset in [0u64, 4096, 8192] {
            if let Some((recorder, stamp)) = late.fault_recorder(fault_time) {
                recorder.insert_range_at(offset, 4096, stamp);
            }
        }
        late.finish_recording("vm-late", fault_time, true);
        assert!(
            store.to_prefetch().is_empty(),
            "faults past the window must not become learned pages in the store"
        );

        // The same faults inside the window are learned, proving the merge path works.
        let mut timely = clone_state(DEFAULT_PREFETCH_RECORD_WINDOW);
        for offset in [0u64, 4096, 8192] {
            if let Some((recorder, stamp)) = timely.fault_recorder(fault_time) {
                recorder.insert_range_at(offset, 4096, stamp);
            }
        }
        timely.finish_recording("vm-timely", fault_time, true);
        assert_eq!(
            store.to_prefetch().len(),
            3,
            "faults inside the window must still be learned"
        );
    }

    /// A recording whose publication a busy sidecar skipped at its window's close is
    /// published when its clone exits, even with no progress tick in between.
    #[test]
    fn a_skipped_publication_is_retried_when_the_clone_exits() {
        let dir = tempfile::tempdir().unwrap();
        let memory_path = dir.path().join("memory.bin");
        let config_path = dir.path().join("config.json");
        let generation_lock_path = dir.path().join("generation.lock");
        let mem_len = 16 * 4096u64;
        std::fs::write(&memory_path, vec![0u8; mem_len as usize]).unwrap();
        std::fs::write(&config_path, b"generation-1").unwrap();
        let store = Arc::new(
            WorkingSetStore::open(
                &memory_path,
                mem_len,
                &config_path,
                &generation_lock_path,
                &WorkingSetKey::UNKEYED,
            )
            .unwrap(),
        );
        let persistence = WorkingSetPersistence::new(Arc::clone(&store)).unwrap();
        let started = std::time::Instant::now();
        let window = Duration::from_secs(1);
        let mut clone = VmState {
            hand_over: HandOverState::Not,
            fault_count: 0,
            routing: FaultRouting::default(),
            fault_around: FaultAroundStats::default(),
            parked_faults: ParkedFaults::default(),
            removed: RemovedPages::default(),
            given_back: GivenBackStats::default(),
            hole_zero_filled: 0,
            zero_page_refused: false,
            replaying: false,
            read_batch: READ_BATCH,
            fault_workers: None,
            replay_progress: None,
            replay_limit: ReplayLimit::NONE,
            recorded: store.admit_recorder(),
            recording_sink: Some(RecordingSink {
                store: Arc::clone(&store),
                persistence: Some(persistence.clone()),
            }),
            record_until: started.checked_add(window),
            service_ended: None,
            started,
            trace: None,
        };
        let (recorder, stamp) = clone.fault_recorder(started).unwrap();
        recorder.insert_range_at(0, 4096, stamp);
        // The window closes while another holder has the sidecar lock: the publication is
        // skipped.
        let held = Flock::lock(
            std::fs::File::options()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(store.sidecar_lock_path())
                .unwrap(),
            FlockArg::LockExclusive,
        )
        .map_err(|(_, e)| e)
        .unwrap();
        clone.finish_recording("vm-busy", started + window, false);
        assert!(persistence.drain(Duration::from_secs(10)));
        assert!(!store.sidecar_path().exists());
        drop(held);
        // The clone exits before the next progress tick.
        clone.finish_recording("vm-busy", started + window * 2, true);
        assert!(persistence.drain(Duration::from_secs(10)));
        assert!(
            store.sidecar_path().exists(),
            "the recording stayed only in memory"
        );
    }

    /// A recording is merged when its window closes, while the clone keeps running, and
    /// counts as complete: a serve whose first clones run for hours still publishes their
    /// sets (#955).
    #[test]
    fn a_recording_is_merged_when_its_window_closes() {
        let dir = tempfile::tempdir().unwrap();
        let memory_path = dir.path().join("memory.bin");
        let config_path = dir.path().join("config.json");
        let generation_lock_path = dir.path().join("generation.lock");
        let mem_len = 16 * 4096u64;
        std::fs::write(&memory_path, vec![0u8; mem_len as usize]).unwrap();
        std::fs::write(&config_path, b"generation-1").unwrap();
        let store = Arc::new(
            WorkingSetStore::open(
                &memory_path,
                mem_len,
                &config_path,
                &generation_lock_path,
                &WorkingSetKey::UNKEYED,
            )
            .unwrap(),
        );
        let started = std::time::Instant::now();
        let window = Duration::from_secs(1);
        let mut clone = VmState {
            hand_over: HandOverState::Not,
            fault_count: 0,
            routing: FaultRouting::default(),
            fault_around: FaultAroundStats::default(),
            parked_faults: ParkedFaults::default(),
            removed: RemovedPages::default(),
            given_back: GivenBackStats::default(),
            hole_zero_filled: 0,
            zero_page_refused: false,
            replaying: false,
            read_batch: READ_BATCH,
            fault_workers: None,
            replay_progress: None,
            replay_limit: ReplayLimit::NONE,
            recorded: store.admit_recorder(),
            recording_sink: Some(RecordingSink {
                store: Arc::clone(&store),
                persistence: None,
            }),
            record_until: started.checked_add(window),
            service_ended: None,
            started,
            trace: None,
        };
        let (recorder, stamp) = clone.fault_recorder(started).unwrap();
        recorder.insert_range_at(0, 4096, stamp);
        clone.finish_recording("vm-open", started + window / 2, false);
        assert!(
            store.to_prefetch().is_empty(),
            "merged before its window closed"
        );
        clone.finish_recording("vm-open", started + window, false);
        assert_eq!(
            store.to_prefetch().len(),
            1,
            "not merged when its window closed"
        );
        assert!(clone.recorded.is_none());
        // It counted: three more complete recordings freeze the set.
        for _ in 1..crate::uffd::working_set::RECORDING_CLONES {
            let mut more = store.admit_recorder().unwrap();
            more.insert_range(4096, 4096);
            store.finish_recording(&more, [true; crate::uffd::working_set::TIERS]);
        }
        assert!(store.admit_recorder().is_none());
    }

    /// Four 1 s clones exiting before their 300 s window closes still freeze tiers 0 and 1
    /// through `VmState::finish_recording`, while a later long clone can still record tier 3
    /// without adding to tier 0.
    #[test]
    fn a_short_clone_at_exit_freezes_only_the_tiers_its_fault_service_covered() {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path().join("memory.bin");
        let config = dir.path().join("config.json");
        let lock = dir.path().join("snap.lock");
        let mem_len = 64 * 4096;
        std::fs::write(&mem, vec![0u8; mem_len as usize]).unwrap();
        std::fs::write(&config, "{}").unwrap();
        let store = Arc::new(
            WorkingSetStore::open(
                &mem,
                mem_len,
                &config,
                &lock,
                &crate::uffd::WorkingSetKey::UNKEYED,
            )
            .unwrap(),
        );
        let started = std::time::Instant::now();
        let window = Duration::from_secs(300);
        let make_clone = || {
            let working_set = CloneWorkingSet {
                store: Some(Arc::clone(&store)),
                persistence: None,
                record_window: window,
                replay_limit: ReplayLimit::NONE,
                progress: None,
            };
            VmState::for_clone("vm-short", working_set, started).0
        };

        for g in 0..crate::uffd::working_set::RECORDING_CLONES {
            let mut clone = make_clone();
            let (recorder, stamp) = clone
                .fault_recorder(started + Duration::from_millis(100))
                .unwrap();
            recorder.insert_range_at(g * 4096, 4096, stamp);
            clone.finish_recording("vm-short", started + Duration::from_secs(1), true);
        }

        let mut fifth = make_clone();
        let (recorder, stamp) = fifth
            .fault_recorder(started + Duration::from_millis(100))
            .unwrap();
        recorder.insert_range_at(20 * 4096, 4096, stamp);
        let (recorder, late_stamp) = fifth
            .fault_recorder(started + Duration::from_secs(3))
            .unwrap();
        recorder.insert_range_at(21 * 4096, 4096, late_stamp);
        fifth.finish_recording("vm-long", started + window, false);

        let offsets: Vec<u64> = store
            .to_prefetch()
            .runs()
            .map(|r| r.offset / 4096)
            .collect();
        assert!(
            !offsets.contains(&20),
            "fifth clone added a tier-0 page after four 1 s clones: {offsets:?}"
        );
        assert!(
            offsets.contains(&21),
            "long clone's unfrozen tier-3 page was dropped: {offsets:?}"
        );
    }

    /// `--uffd-prefetch-record-window 0` records nothing: it must not admit a recorder or
    /// freeze a populated working set.
    #[test]
    fn zero_record_window_does_not_admit_or_freeze_a_populated_set() {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path().join("memory.bin");
        let config = dir.path().join("config.json");
        let lock = dir.path().join("snap.lock");
        let mem_len = 64 * 4096;
        std::fs::write(&mem, vec![0u8; mem_len as usize]).unwrap();
        std::fs::write(&config, "{}").unwrap();
        let store = Arc::new(
            WorkingSetStore::open(
                &mem,
                mem_len,
                &config,
                &lock,
                &crate::uffd::WorkingSetKey::UNKEYED,
            )
            .unwrap(),
        );
        // Seed the store with 1 recording so it is populated but not frozen.
        let mut seed = store.admit_recorder().unwrap();
        seed.insert_range_at(0, 4096, 1);
        store.finish_recording(&seed, [true; crate::uffd::working_set::TIERS]);

        let started = std::time::Instant::now();
        for _ in 0..crate::uffd::working_set::RECORDING_CLONES {
            let working_set = CloneWorkingSet {
                store: Some(Arc::clone(&store)),
                persistence: None,
                record_window: Duration::ZERO,
                replay_limit: ReplayLimit::NONE,
                progress: None,
            };
            let (mut clone, _) = VmState::for_clone("vm-zero", working_set, started);
            assert!(
                clone.recorded.is_none(),
                "zero record window admitted a recorder"
            );
            clone.finish_recording("vm-zero", started, true);
        }
        assert!(
            store.admit_recorder().is_some(),
            "zero-window clones froze a populated working set"
        );
    }

    /// Exit-time coverage uses when fault service ended (before worker retirement), not when
    /// cleanup finished: a clone exiting at 450 ms whose worker cleanup finishes at 550 ms
    /// must not credit the 500 ms tier.
    #[test]
    fn exit_coverage_uses_service_end_before_worker_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path().join("memory.bin");
        let config = dir.path().join("config.json");
        let lock = dir.path().join("snap.lock");
        let mem_len = 64 * 4096;
        std::fs::write(&mem, vec![0u8; mem_len as usize]).unwrap();
        std::fs::write(&config, "{}").unwrap();
        let store = Arc::new(
            WorkingSetStore::open(
                &mem,
                mem_len,
                &config,
                &lock,
                &crate::uffd::WorkingSetKey::UNKEYED,
            )
            .unwrap(),
        );
        let started = std::time::Instant::now();
        let window = Duration::from_secs(300);
        let make_clone = || {
            let working_set = CloneWorkingSet {
                store: Some(Arc::clone(&store)),
                persistence: None,
                record_window: window,
                replay_limit: ReplayLimit::NONE,
                progress: None,
            };
            VmState::for_clone("vm-early", working_set, started).0
        };

        for g in 0..crate::uffd::working_set::RECORDING_CLONES {
            let mut clone = make_clone();
            let (recorder, stamp) = clone
                .fault_recorder(started + Duration::from_millis(100))
                .unwrap();
            recorder.insert_range_at(g * 4096, 4096, stamp);
            clone.service_ended = Some(started + Duration::from_millis(450));
            // Cleanup finishes 100 ms later (past the 500 ms tier-0 boundary).
            clone.finish_recording("vm-early", started + Duration::from_millis(550), true);
        }

        let mut fifth = make_clone();
        let (recorder, stamp) = fifth
            .fault_recorder(started + Duration::from_millis(100))
            .unwrap();
        recorder.insert_range_at(20 * 4096, 4096, stamp);
        fifth.finish_recording("vm-fifth", started + Duration::from_secs(1), true);
        let offsets: Vec<u64> = store
            .to_prefetch()
            .runs()
            .map(|r| r.offset / 4096)
            .collect();
        assert!(
            offsets.contains(&20),
            "450 ms exits with 100 ms worker-retirement delay froze tier 0: {offsets:?}"
        );
        // Pin the production wiring: `log_clone_finished` stamps `service_ended` before joining
        // the fault workers.
        let source = include_str!("server.rs");
        let finished = &source[source.find("fn log_clone_finished(").unwrap()..];
        let finished = &finished[..finished.find("\n}\n").unwrap()];
        let stamp_pos = finished
            .find(".service_ended")
            .expect("log_clone_finished must record service_ended");
        let retire_pos = finished
            .find("state.retire_fault_workers()")
            .expect("log_clone_finished must retire fault workers");
        assert!(
            stamp_pos < retire_pos,
            "service_ended must be captured before retire_fault_workers()"
        );
    }

    /// When `replay_segments` observes `VmGone` (`exited: true`), `replay_working_set` must
    /// stamp `service_ended` immediately and drop the replay lane without calling
    /// `workers.finish(...)`, so lane-cleanup waits cannot inflate exit-time tier coverage.
    #[test]
    fn replay_exit_skips_lane_finish_and_records_service_end() {
        let exited = ReplayedSegments {
            exited: true,
            started: std::time::Instant::now(),
            bytes: 0,
            segments: 0,
            refused: 0,
            filled_holes_mapped: 0,
            hole_skipped: 0,
            hole_zero_filled: 0,
            hole_written_private: 0,
            hole_queries_failed: 0,
            yields: 0,
            hole_map_at_start: "ready",
            limited: false,
        };
        assert!(
            !replay_should_finish_lane(&Ok(exited)),
            "exited replay must not flush or wait on replay workers"
        );
        let alive = ReplayedSegments {
            exited: false,
            started: std::time::Instant::now(),
            bytes: 0,
            segments: 0,
            refused: 0,
            filled_holes_mapped: 0,
            hole_skipped: 0,
            hole_zero_filled: 0,
            hole_written_private: 0,
            hole_queries_failed: 0,
            yields: 0,
            hole_map_at_start: "ready",
            limited: false,
        };
        assert!(
            replay_should_finish_lane(&Ok(alive)),
            "live replay must still finish its replay lane"
        );
        assert!(
            !replay_should_finish_lane(&Err(anyhow::anyhow!("replay error"))),
            "errored replay must drop its replay lane"
        );

        let source = include_str!("server.rs");
        let replay_fn = &source[source.find("async fn replay_working_set(").unwrap()..];
        let replay_fn = &replay_fn[..replay_fn.find("\n}\n").unwrap()];
        let stamp_pos = replay_fn
            .find(".service_ended")
            .expect("replay_working_set must record service_ended on replay exit");
        let take_pos = replay_fn
            .find("workers.take()")
            .expect("replay_working_set must take replay workers");
        assert!(
            stamp_pos < take_pos,
            "service_ended must be stamped before taking/dropping replay workers"
        );
        assert!(
            replay_fn.contains("replay_should_finish_lane(&ran)"),
            "replay_working_set must guard workers.finish with replay_should_finish_lane(&ran)"
        );
    }

    /// Deterministic PRNG fuzzing of `VmState` clone recording windows, zero-window disables,
    /// early exits, worker-retirement delays, and window-close completions.
    #[test]
    fn fuzz_vm_state_recording_windows_deterministically() {
        let mut seed = 0x5EED_2574_CAFE_BABEu64;
        let mut next_u64 = || {
            seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let dir = tempfile::tempdir().unwrap();
        let mem = dir.path().join("memory.bin");
        let config = dir.path().join("config.json");
        let lock = dir.path().join("snap.lock");
        let mem_len = 64 * 4096;
        std::fs::write(&mem, vec![0u8; mem_len as usize]).unwrap();
        std::fs::write(&config, "{}").unwrap();
        let store = Arc::new(
            WorkingSetStore::open(
                &mem,
                mem_len,
                &config,
                &lock,
                &crate::uffd::WorkingSetKey::UNKEYED,
            )
            .unwrap(),
        );
        // Seed one page so empty covering clones would freeze tiers if wrongly admitted.
        let mut seed_rec = store.admit_recorder().unwrap();
        seed_rec.insert_range_at(0, 4096, 1);
        store.finish_recording(&seed_rec, [false; crate::uffd::working_set::TIERS]);

        let started = std::time::Instant::now();
        // Phase 1: 200 randomized clones that either have record_window=0 or exit before 500 ms
        // (even with large worker-retirement cleanup delays). None may freeze tier 0.
        for i in 0..200u64 {
            let zero_window = (next_u64() % 2) == 0;
            let record_window = if zero_window {
                Duration::ZERO
            } else {
                Duration::from_millis(500 + (next_u64() % 5000))
            };
            let working_set = CloneWorkingSet {
                store: Some(Arc::clone(&store)),
                persistence: None,
                record_window,
                replay_limit: ReplayLimit::NONE,
                progress: None,
            };
            let (mut clone, _) = VmState::for_clone("vm-fuzz", working_set, started);
            if zero_window {
                assert!(
                    clone.recorded.is_none(),
                    "step {i}: zero record window admitted a recorder"
                );
            } else {
                assert!(
                    clone.recorded.is_some(),
                    "step {i}: short-exit clones wrongly froze the store"
                );
                let fault_ms = next_u64() % 450;
                if let Some((rec, stamp)) =
                    clone.fault_recorder(started + Duration::from_millis(fault_ms))
                {
                    let g = 1 + (next_u64() % 20);
                    rec.insert_range_at(g * 4096, 4096, stamp);
                }
            }
            let service_end_ms = next_u64() % 499;
            let cleanup_delay_ms = next_u64() % 10_000;
            clone.service_ended = Some(started + Duration::from_millis(service_end_ms));
            clone.finish_recording(
                "vm-fuzz",
                started + Duration::from_millis(service_end_ms + cleanup_delay_ms),
                true,
            );
        }
        // Tier 0 must still accept new pages after 200 zero-window and sub-500ms clones.
        let mut probe = VmState::for_clone(
            "vm-probe",
            CloneWorkingSet {
                store: Some(Arc::clone(&store)),
                persistence: None,
                record_window: Duration::from_secs(60),
                replay_limit: ReplayLimit::NONE,
                progress: None,
            },
            started,
        )
        .0;
        let (rec, stamp) = probe
            .fault_recorder(started + Duration::from_millis(100))
            .expect("store must still admit after zero-window and sub-500ms exits");
        rec.insert_range_at(42 * 4096, 4096, stamp);
        probe.service_ended = Some(started + Duration::from_millis(100));
        probe.finish_recording("vm-probe", started + Duration::from_millis(100), true);
        assert!(
            store
                .to_prefetch()
                .runs()
                .any(|r| r.offset <= 42 * 4096 && 42 * 4096 < r.offset + r.len),
            "tier 0 was frozen by zero-window or sub-500ms clones"
        );
    }

    /// Every clone's recorder comes through the bound: handing each clone a plain recorder
    /// lets every clone's window into the set again (#955).
    #[test]
    fn clones_get_their_recorder_through_the_bound() {
        let source = include_str!("server.rs");
        let handler = &source[source.find("async fn handle_vm_page_faults(").unwrap()..];
        let handler = &handler[..handler.find("\n}\n").unwrap()];
        assert!(handler.contains("VmState::for_clone(&vm_id, working_set,"));
        assert!(!handler.contains("WorkingSetStore::recorder"));
        // The handler's state is built by `VmState::for_clone`, which admits the recorder.
        let for_clone = &source[source.find("    fn for_clone(").unwrap()..];
        let for_clone = &for_clone[..for_clone.find("\n    }\n").unwrap()];
        assert!(for_clone.contains(".and_then(WorkingSetStore::admit_recorder)"));
        assert!(!for_clone.contains("WorkingSetStore::recorder"));
        // And the serve loop closes a recording's window while the clone runs.
        let serve = &source[source.find("async fn serve_faults(").unwrap()..];
        let serve = &serve[..serve.find("\n}\n").unwrap()];
        assert!(
            serve.contains("state.finish_recording(ctx.vm_id, std::time::Instant::now(), false);")
        );
        // And its progress tick retries a publication a busy sidecar skipped.
        assert!(serve.contains("persistence.retry_if_unpublished(ctx.vm_id);"));
        // And a stopping server retries once more after the last handler has gone.
        let code = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
        assert!(
            code.contains("persistence.drain_and_retry(\"shutdown\", WORKING_SET_DRAIN_TIMEOUT)")
        );
    }

    #[test]
    fn test_mapping_contains_basic() {
        let mapping = GuestRegionUffdMapping {
            base_host_virt_addr: 0x1000,
            size: 0x1000, // 4KB
            offset: 0,
            page_size: 4096,
        };

        // Before mapping
        assert!(!mapping.contains(0x0FFF));
        // Start of mapping
        assert!(mapping.contains(0x1000));
        // Middle of mapping
        assert!(mapping.contains(0x1500));
        // Last byte of mapping
        assert!(mapping.contains(0x1FFF));
        // Just after mapping
        assert!(!mapping.contains(0x2000));
        // Way after mapping
        assert!(!mapping.contains(0x3000));
    }

    #[test]
    fn test_mapping_contains_large_address() {
        // Test with addresses near u64::MAX to verify overflow handling
        let mapping = GuestRegionUffdMapping {
            base_host_virt_addr: u64::MAX - 0x1000,
            size: 0x800,
            offset: 0,
            page_size: 4096,
        };

        // Should contain addresses within range
        assert!(mapping.contains(u64::MAX - 0x1000));
        assert!(mapping.contains(u64::MAX - 0x900));

        // Should not contain addresses before range
        assert!(!mapping.contains(u64::MAX - 0x1001));
    }

    #[test]
    fn test_mapping_contains_overflow() {
        // Test case where base + size would overflow u64
        let mapping = GuestRegionUffdMapping {
            base_host_virt_addr: u64::MAX - 100,
            size: 200, // This would overflow
            offset: 0,
            page_size: 4096,
        };

        // With overflow, contains() returns true for addresses >= base
        assert!(mapping.contains(u64::MAX - 100));
        assert!(mapping.contains(u64::MAX));
        // Still false for addresses before base
        assert!(!mapping.contains(u64::MAX - 101));
    }

    #[test]
    fn test_mapping_validate_success() {
        let mapping = GuestRegionUffdMapping {
            base_host_virt_addr: 0x1000,
            size: 0x1000,
            offset: 0,
            page_size: 4096,
        };
        assert!(mapping.validate().is_ok());
    }

    #[test]
    fn test_mapping_validate_zero_size() {
        let mapping = GuestRegionUffdMapping {
            base_host_virt_addr: 0x1000,
            size: 0, // Invalid
            offset: 0,
            page_size: 4096,
        };
        let result = mapping.validate();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("zero size"));
    }

    #[test]
    fn test_mapping_validate_overflow() {
        let mapping = GuestRegionUffdMapping {
            base_host_virt_addr: u64::MAX - 100,
            size: 200, // Would overflow
            offset: 0,
            page_size: 4096,
        };
        let result = mapping.validate();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("overflow"));
    }

    #[test]
    fn test_mapping_validate_invalid_page_size() {
        let mapping = GuestRegionUffdMapping {
            base_host_virt_addr: 0x1000,
            size: 0x1000,
            offset: 0,
            page_size: 0,
        };
        let result = mapping.validate();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("invalid page_size"));

        let mapping = GuestRegionUffdMapping {
            base_host_virt_addr: 0x1000,
            size: 0x1000,
            offset: 0,
            page_size: 123, // Not a power of two
        };
        let result = mapping.validate();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("invalid page_size"));
    }

    #[test]
    fn mappings_reject_page_sizes_larger_than_fcvm_can_serve() {
        let oversized = GuestRegionUffdMapping {
            base_host_virt_addr: 0,
            size: HUGE_PAGE_2M * 2,
            offset: 0,
            page_size: HUGE_PAGE_2M * 2,
        };
        assert!(
            validate_mappings(&[oversized], HUGE_PAGE_2M * 2).is_err(),
            "an accepted page size becomes an allocation and address mask in the fault path"
        );
    }

    #[test]
    fn mappings_reject_unaligned_regions() {
        let unaligned = GuestRegionUffdMapping {
            base_host_virt_addr: 1,
            size: 4096,
            offset: 0,
            page_size: 4096,
        };
        assert!(
            validate_mappings(&[unaligned], 4096).is_err(),
            "an unaligned registration cannot be served with page-aligned UFFD ioctls"
        );
    }

    #[test]
    fn mappings_reject_mixed_page_sizes() {
        let mixed = [
            GuestRegionUffdMapping {
                base_host_virt_addr: 0x20_0000,
                size: 0x20_0000,
                offset: 0,
                page_size: 4096,
            },
            GuestRegionUffdMapping {
                base_host_virt_addr: 0x40_0000,
                size: 0x20_0000,
                offset: 0x20_0000,
                page_size: HUGE_PAGE_2M,
            },
        ];
        assert!(
            validate_mappings(&mixed, 0x40_0000).is_err(),
            "the handler uses one global page mask, so every region must use the same size"
        );
    }

    #[test]
    fn mappings_reject_ranges_past_memory_image() {
        let past_image = GuestRegionUffdMapping {
            base_host_virt_addr: 0x1000,
            size: 4096,
            offset: 4096,
            page_size: 4096,
        };
        assert!(
            validate_mappings(&[past_image], 4096).is_err(),
            "a mapping beyond the served memory image must fail the handshake"
        );
    }

    #[test]
    fn mappings_reject_overlapping_host_ranges() {
        let overlapping = [
            GuestRegionUffdMapping {
                base_host_virt_addr: 0x1000,
                size: 4096,
                offset: 0,
                page_size: 4096,
            },
            GuestRegionUffdMapping {
                base_host_virt_addr: 0x1000,
                size: 4096,
                offset: 4096,
                page_size: 4096,
            },
        ];
        assert!(
            validate_mappings(&overlapping, 8192).is_err(),
            "one host fault must resolve to exactly one snapshot offset"
        );
    }

    #[test]
    fn mappings_reject_overlapping_file_ranges() {
        let overlapping = [
            GuestRegionUffdMapping {
                base_host_virt_addr: 0x1000,
                size: 4096,
                offset: 0,
                page_size: 4096,
            },
            GuestRegionUffdMapping {
                base_host_virt_addr: 0x2000,
                size: 4096,
                offset: 0,
                page_size: 4096,
            },
        ];
        assert!(
            validate_mappings(&overlapping, 4096).is_err(),
            "one snapshot range must not be placed at conflicting host addresses"
        );
    }

    #[test]
    fn test_mapping_json_with_page_size() {
        // Firecracker sends page_size in UFFD handshake
        let json = r#"[
            {"base_host_virt_addr": 140000000, "size": 536870912, "offset": 0, "page_size": 2097152}
        ]"#;
        let mappings: Vec<GuestRegionUffdMapping> = serde_json::from_str(json).unwrap();
        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].base_host_virt_addr, 140000000);
        assert_eq!(mappings[0].size, 536870912); // 512MB
        assert_eq!(mappings[0].offset, 0);
        assert_eq!(mappings[0].page_size, 2097152); // 2MB hugepages
    }

    #[test]
    fn test_mapping_json_with_4k_page_size() {
        let json = r#"[
            {"base_host_virt_addr": 140000000, "size": 536870912, "offset": 0, "page_size": 4096}
        ]"#;
        let mappings: Vec<GuestRegionUffdMapping> = serde_json::from_str(json).unwrap();
        assert_eq!(mappings[0].page_size, 4096);
    }

    #[test]
    fn test_mapping_json_with_16k_page_size() {
        // Future-proofing: ARM64 CONFIG_ARM64_16K_PAGES
        let json = r#"[
            {"base_host_virt_addr": 140000000, "size": 536870912, "offset": 0, "page_size": 16384}
        ]"#;
        let mappings: Vec<GuestRegionUffdMapping> = serde_json::from_str(json).unwrap();
        assert_eq!(mappings[0].page_size, 16384);
    }

    #[test]
    fn test_mapping_json_multiple_regions() {
        let json = r#"[
            {"base_host_virt_addr": 140000000, "size": 268435456, "offset": 0, "page_size": 4096},
            {"base_host_virt_addr": 408435456, "size": 268435456, "offset": 268435456, "page_size": 4096}
        ]"#;
        let mappings: Vec<GuestRegionUffdMapping> = serde_json::from_str(json).unwrap();
        assert_eq!(mappings.len(), 2);

        // First region
        assert_eq!(mappings[0].size, 268435456); // 256MB
        assert_eq!(mappings[0].offset, 0);

        // Second region
        assert_eq!(mappings[1].offset, 268435456); // Starts after first
    }

    #[test]
    fn test_mapping_contains_with_hugepage_alignment() {
        // 2MB-aligned mapping
        let mapping = GuestRegionUffdMapping {
            base_host_virt_addr: 0x200000, // 2MB aligned
            size: 0x200000,                // 2MB
            offset: 0,
            page_size: 2097152,
        };
        assert!(mapping.contains(0x200000));
        assert!(mapping.contains(0x300000));
        assert!(!mapping.contains(0x400000));
    }

    // =========================================================================
    // Page cache warm-up wiring. The mechanism is tested in `warmup.rs`; these drive the
    // server's own entry points.
    // =========================================================================

    /// A snapshot as `snapshot serve` sees it: an image on a disk whose pages can be evicted,
    /// its generation config and lock, and a working set an earlier clone recorded.
    struct RecordedSnapshot {
        dir: tempfile::TempDir,
        /// Not inside `dir`, which can sit under a long build path: the socket path has to
        /// fit `sun_path`.
        sockets: tempfile::TempDir,
        image: std::path::PathBuf,
        len: u64,
        recorded: Vec<(u64, u64)>,
    }

    impl RecordedSnapshot {
        fn new() -> Self {
            use crate::uffd::warmup::testing::{disk_dir, write_incompressible, MIB};

            let len = 8 * MIB;
            // Whole numbers of 4, 16 and 64 KiB host pages, which `mincore` needs.
            let recorded = vec![(MIB, 256 * 1024), (5 * MIB, 64 * 1024)];
            let dir = tempfile::tempdir_in(disk_dir()).unwrap();
            let image = dir.path().join("memory.bin");
            write_incompressible(&mut File::create(&image).unwrap(), len).unwrap();
            std::fs::write(dir.path().join("config.json"), b"generation-1").unwrap();
            let snapshot = Self {
                dir,
                sockets: tempfile::tempdir().unwrap(),
                image,
                len,
                recorded,
            };

            let store = WorkingSetStore::open(
                &snapshot.image,
                len,
                &snapshot.config(),
                &snapshot.lock(),
                &WorkingSetKey::UNKEYED,
            )
            .unwrap();
            let mut set = store.recorder();
            for &(offset, len) in &snapshot.recorded {
                set.insert_range(offset, len);
            }
            store.merge_and_persist(&set).unwrap();
            snapshot
        }

        fn config(&self) -> std::path::PathBuf {
            self.dir.path().join("config.json")
        }

        fn lock(&self) -> std::path::PathBuf {
            self.dir.path().join("snapshot.lock")
        }

        async fn serve(&self, backing: UffdBacking, prefetch: Prefetch) -> UffdServer {
            UffdServer::new(
                "warm".to_string(),
                &self.image,
                &self.config(),
                &self.lock(),
                SocketAt::Shared(self.sockets.path()),
                ServeShape {
                    backing,
                    prefetch,
                    record_window: DEFAULT_PREFETCH_RECORD_WINDOW,
                    fault_around: FaultAround::OFF,
                    replay_threads: ReplayThreads::ONE,
                    replay_limit: ReplayLimit::NONE,
                    working_set_key: WorkingSetKey::UNKEYED,
                    nv2: false,
                    track_writes: None,
                },
            )
            .await
            .unwrap()
        }

        /// Map the image, evict it, and prove the recorded runs start out cold.
        fn cold(&self) -> (File, memmap2::Mmap) {
            let file = File::open(&self.image).unwrap();
            let mmap = crate::uffd::warmup::testing::cold_mapping(&file, self.len, &self.recorded);
            (file, mmap)
        }
    }

    /// A copy-mode server that loads a recorded set starts reading it from `new()`, before
    /// it has bound its socket or admitted a clone. That is with free memory to spare, which
    /// a test's warmer has whatever the host has (`warmup::testing::Budget`); short of it, a
    /// warm-up waits for a replay.
    #[tokio::test]
    async fn a_copy_mode_server_warms_its_recorded_set_when_it_starts() {
        use crate::uffd::warmup::testing::wait_until_resident;

        let snapshot = RecordedSnapshot::new();
        let (_image, mmap) = snapshot.cold();

        let server = snapshot.serve(UffdBacking::Copy, Prefetch::On).await;

        assert!(server.warmer.is_some());
        assert_eq!(wait_until_resident(&mmap, &snapshot.recorded), Ok(()));
    }

    /// A server holds its memory file in use from `new()` until it is dropped, so the pass
    /// another snapshot's server runs leaves the file alone for exactly that long (#1067).
    #[tokio::test]
    async fn a_server_holds_its_memory_file_in_use_until_it_is_dropped() {
        let snapshot = RecordedSnapshot::new();
        let pass = File::open(&snapshot.image).unwrap();
        pass.try_lock()
            .map_err(std::io::Error::from)
            .expect("control: nothing holds the file before a server starts");
        pass.unlock().unwrap();

        let server = snapshot.serve(UffdBacking::Copy, Prefetch::Off).await;
        assert_eq!(
            pass.try_lock()
                .map_err(std::io::Error::from)
                .err()
                .map(|error| error.kind()),
            Some(std::io::ErrorKind::WouldBlock),
            "a pass could take a running server's memory file to drop it"
        );

        drop(server);
        pass.try_lock()
            .map_err(std::io::Error::from)
            .expect("a dropped server still holds its memory file in use");
    }

    /// A minor-mode server reads its memory file into a memfd and keeps no use of the file
    /// after that, and it holds the mark until it is dropped all the same.
    #[tokio::test]
    async fn a_minor_server_holds_its_memory_file_in_use_until_it_is_dropped() {
        let snapshot = RecordedSnapshot::new();
        let pass = File::open(&snapshot.image).unwrap();

        let server = snapshot
            .serve(UffdBacking::Minor { hugepages: false }, Prefetch::Off)
            .await;
        assert_eq!(
            pass.try_lock()
                .map_err(std::io::Error::from)
                .err()
                .map(|error| error.kind()),
            Some(std::io::ErrorKind::WouldBlock),
            "a pass could take a running minor server's memory file to drop it"
        );

        drop(server);
        pass.try_lock()
            .map_err(std::io::Error::from)
            .expect("a dropped server still holds its memory file in use");
    }

    /// The mark is on the descriptor the server keeps for its whole life (#1068). It was on
    /// a duplicate made after the mark, and a server that could not make one served with no
    /// mark. No test can make one `try_clone` fail, so the shape is pinned by the source:
    /// `new` marks `mem_file`, makes no duplicate, and keeps `mem_file` itself.
    #[test]
    fn a_server_marks_the_descriptor_it_keeps() {
        let source = include_str!("server.rs");
        let start = source
            .find("    pub async fn new(\n        snapshot_id: String,")
            .expect("no UffdServer::new");
        let end = start
            + source[start..]
                .find("        let server = Self {")
                .expect("new builds no server");
        let new = &source[start..end + 2000];
        let field = source
            .find("    _in_use: ")
            .map(|at| &source[at..at + source[at..].find('\n').unwrap()])
            .expect("the server has no `_in_use` field");
        assert_eq!(field, "    _in_use: Arc<File>,");
        assert!(
            new.contains("mark_in_use(&mem_file)"),
            "new marks no memory file"
        );
        assert!(
            !source[start..end].contains("try_clone()"),
            "new marks a descriptor and then duplicates one"
        );
        assert!(
            new.contains("            _in_use: mem_file,"),
            "the server does not keep the descriptor it marked"
        );
    }

    /// `--uffd-prefetch off` stays inert: with a recorded set sitting beside the image, the
    /// server builds no warmer and reads nothing.
    #[tokio::test]
    async fn prefetch_off_starts_no_warm_up() {
        use crate::uffd::warmup::testing::resident_after_settling;

        let snapshot = RecordedSnapshot::new();
        let (_image, mmap) = snapshot.cold();

        let server = snapshot.serve(UffdBacking::Copy, Prefetch::Off).await;

        assert!(
            server.warmer.is_none(),
            "prefetch off must not build a warmer"
        );
        for &range in &snapshot.recorded {
            assert_eq!(
                resident_after_settling(&mmap, range),
                0,
                "prefetch off read {range:#x?} of the image"
            );
        }
    }

    /// Minor mode reads the whole image into its memfd at startup, so it gets no warmer even
    /// though it loads the recorded set for replay.
    #[tokio::test]
    async fn minor_mode_starts_no_warm_up() {
        let snapshot = RecordedSnapshot::new();

        let server = snapshot
            .serve(UffdBacking::Minor { hugepages: false }, Prefetch::On)
            .await;

        assert!(
            server.working_set.is_some(),
            "the recorded set was loaded, so only the mode keeps the warm-up off"
        );
        assert!(
            server.warmer.is_none(),
            "minor mode must not build a warmer"
        );
    }

    /// The address of the Unix socket at `path`.
    fn unix_addr(path: &Path) -> libc::sockaddr_un {
        use std::os::unix::ffi::OsStrExt;

        // SAFETY: an all-zero sockaddr_un is a valid value.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_os_str().as_bytes();
        assert!(bytes.len() < addr.sun_path.len(), "socket path too long");
        for (dst, src) in addr.sun_path.iter_mut().zip(bytes) {
            *dst = *src as libc::c_char;
        }
        addr
    }

    /// The server binds its socket and then listens on it, two syscalls, and a connect that
    /// lands between them is refused. The stand-in has to wait that window out, or a test
    /// that starts it right after spawning the server fails for no fault of the server's.
    #[test]
    fn the_stand_in_vmm_waits_out_a_socket_that_is_bound_but_not_yet_listening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late.sock");
        let addr = unix_addr(&path);
        let addr_len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        // SAFETY: plain socket calls on a descriptor this test owns.
        let listener = unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
            let rc = libc::bind(fd, std::ptr::addr_of!(addr).cast(), addr_len);
            assert_eq!(rc, 0, "bind: {}", std::io::Error::last_os_error());
            // A bounded accept, so a stand-in that never connects fails the test instead of
            // hanging it.
            let wait = libc::timeval {
                tv_sec: 10,
                tv_usec: 0,
            };
            let rc = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                std::ptr::addr_of!(wait).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            );
            assert_eq!(rc, 0, "SO_RCVTIMEO: {}", std::io::Error::last_os_error());
            fd
        };
        let accepting = std::thread::spawn(move || {
            // Bound, and for this long not listening.
            std::thread::sleep(Duration::from_millis(300));
            // SAFETY: as above.
            unsafe {
                assert_eq!(libc::listen(listener, 1), 0);
                let conn = libc::accept(listener, std::ptr::null_mut(), std::ptr::null_mut());
                let error = std::io::Error::last_os_error();
                libc::close(listener);
                if conn < 0 {
                    return Err(error);
                }
                libc::close(conn);
                Ok(())
            }
        });

        let mut vmm = connect_stand_in_vmm(&path);
        let accepted = accepting.join().unwrap();
        vmm.kill().ok();
        vmm.wait().ok();

        assert!(
            accepted.is_ok(),
            "the stand-in never connected: {accepted:?}"
        );
    }

    /// A test that panics or returns early must not leave its stand-in behind: `sleep 600`
    /// would hold the inherited connection and the test runner's descriptors for ten
    /// minutes.
    #[test]
    fn a_dropped_stand_in_vmm_is_killed_and_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peer.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();

        let vmm = connect_stand_in_vmm(&path);
        let pid = vmm.id() as libc::pid_t;
        drop(vmm);

        // SAFETY: signal 0 only asks whether the process exists.
        let gone = unsafe { libc::kill(pid, 0) } != 0;
        if !gone {
            // About to fail: do not leave the process behind on the way out.
            // SAFETY: `pid` is this test's own child.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
        }
        assert!(gone, "the stand-in (pid {pid}) outlived its handle");
    }

    /// Cancelling the server stops its warmer. The server is still alive when this looks,
    /// so it is the cancel arm that stopped it and not the drop.
    #[tokio::test]
    async fn cancelling_the_server_stops_its_warmer() {
        let snapshot = RecordedSnapshot::new();
        let server = snapshot.serve(UffdBacking::Copy, Prefetch::On).await;
        assert!(!server.warmer.as_ref().expect("copy mode").is_stopped());

        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        server.run(cancel).await.unwrap();

        assert!(
            server.warmer.as_ref().expect("copy mode").is_stopped(),
            "the cancel arm must stop the warmer"
        );
    }

    /// A stand-in VMM: a child that connects to `socket` between fork and exec and then
    /// becomes `sleep`, which inherits the connection. The server pins that process, so its
    /// fail-closed kill lands on the child and never on the test.
    ///
    /// The server binds its socket and starts listening in two syscalls, and the child can
    /// get here before either. `ENOENT` means not bound yet and `ECONNREFUSED` means bound
    /// but not listening yet. Both clear within milliseconds, so the child retries them for
    /// up to ten seconds, and the caller needs no wait of its own.
    ///
    /// It comes back as a [`Victim`], armed the way [`spawn_victim`] arms its own, so a test
    /// that panics, returns early or is killed outright does not leave `sleep 600` holding
    /// the connection and the test runner's descriptors.
    fn connect_stand_in_vmm(socket: &Path) -> Victim {
        use std::os::unix::process::CommandExt;

        let addr = unix_addr(socket);
        // The shared command already carries the hook that ties the child to this thread.
        // Hooks run in the order they were added, so that one runs before the connect.
        let mut command = crate::test_child::sleep_command(600);
        // SAFETY: between fork and exec this hook only calls socket(2), connect(2), close(2)
        // and nanosleep(2), which are async-signal-safe, on values built before the fork.
        unsafe {
            command.pre_exec(move || {
                let pause = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 5_000_000,
                };
                for _ in 0..2000 {
                    // No SOCK_CLOEXEC: `sleep` has to inherit the connection.
                    let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
                    if fd < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let rc = libc::connect(
                        fd,
                        std::ptr::addr_of!(addr).cast(),
                        std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
                    );
                    if rc == 0 {
                        return Ok(());
                    }
                    let error = std::io::Error::last_os_error();
                    libc::close(fd);
                    match error.raw_os_error() {
                        Some(libc::ENOENT) | Some(libc::ECONNREFUSED) => {
                            libc::nanosleep(&pause, std::ptr::null_mut());
                        }
                        _ => return Err(error),
                    }
                }
                Err(std::io::Error::from_raw_os_error(libc::ETIMEDOUT))
            });
        }
        Victim::new(command.spawn().expect("spawning the stand-in VMM"))
    }

    /// Under a long-lived serve the kernel evicts the image as clones grow. Admitting a
    /// clone starts another warm-up when none is running, so that clone does not replay from
    /// a cold cache.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admitting_a_clone_warms_the_recorded_set_again() {
        use crate::uffd::warmup::testing::{make_cold, wait_until_idle, wait_until_resident};

        let snapshot = RecordedSnapshot::new();
        let (image, mmap) = snapshot.cold();
        let server = snapshot.serve(UffdBacking::Copy, Prefetch::On).await;

        // The warm-up from `new()` runs to its end first, so it cannot be what warms the
        // cache after the eviction below.
        assert_eq!(wait_until_resident(&mmap, &snapshot.recorded), Ok(()));
        wait_until_idle(server.warmer.as_ref().expect("copy mode with prefetch on"));
        make_cold(&image, &mmap, &snapshot.recorded);

        let socket = server.socket_path().to_path_buf();
        let cancel = tokio_util::sync::CancellationToken::new();
        let serving = tokio::spawn({
            let cancel = cancel.clone();
            async move { server.run(cancel).await }
        });
        // No wait for the socket here: the stand-in retries until the server is listening.
        let mut vmm = connect_stand_in_vmm(&socket);
        let warmed = wait_until_resident(&mmap, &snapshot.recorded);

        // The stand-in never sends a handshake. Ending it closes the connection, which ends
        // its handler, so the server has nothing to drain when it is cancelled.
        vmm.kill().ok();
        vmm.wait().ok();
        cancel.cancel();
        serving.await.unwrap().unwrap();

        assert_eq!(warmed, Ok(()));
    }

    // =========================================================================
    // Backing-memfd immutability (the fd every clone receives must not be able
    // to modify the golden snapshot) + MINOR/CONTINUE off the sealed fd.
    // =========================================================================

    /// Write a 3-page snapshot file: page0 = 0xAB, page1 = zeros (hole candidate),
    /// page2 = 0xCD. Returns (path, mem_size).
    fn write_test_snapshot() -> (std::path::PathBuf, usize) {
        use std::io::Write;
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "fcvm-seal-test-{}-{}.mem",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut f = File::create(&path).unwrap();
        f.write_all(&[0xABu8; 4096]).unwrap();
        f.write_all(&[0u8; 4096]).unwrap();
        f.write_all(&[0xCDu8; 4096]).unwrap();
        f.sync_all().unwrap();
        (path, 3 * 4096)
    }

    fn errno_of(res: isize) -> i32 {
        assert!(res < 0, "operation unexpectedly succeeded");
        std::io::Error::last_os_error().raw_os_error().unwrap()
    }

    /// Every write door on a backing fd must be shut. The expected errno differs by which
    /// lock stops the door first: for the O_RDONLY reopen we hand out, the fd mode does
    /// (pwrite EBADF, writable shared mmap EACCES); for a sneaky O_RDWR /proc reopen only
    /// the SEAL is left to do it (EPERM everywhere).
    fn assert_fd_cannot_write(
        fd: std::os::unix::io::RawFd,
        expect_pwrite_errno: i32,
        expect_mmap_errno: i32,
    ) {
        let byte = [0x5Au8];
        // pwrite(2)
        let r = unsafe { libc::pwrite(fd, byte.as_ptr().cast(), 1, 0) };
        assert_eq!(
            errno_of(r as isize),
            expect_pwrite_errno,
            "pwrite must be refused"
        );
        // ftruncate(2): shrink (destroys pages other clones are mapping)
        let r = unsafe { libc::ftruncate(fd, 4096) };
        let e = errno_of(r as isize);
        assert!(
            e == libc::EPERM || e == libc::EINVAL,
            "ftruncate(shrink) must be refused, got errno {e}"
        );
        // ftruncate(2): grow
        let r = unsafe { libc::ftruncate(fd, 1024 * 1024 * 1024) };
        let e = errno_of(r as isize);
        assert!(
            e == libc::EPERM || e == libc::EINVAL,
            "ftruncate(grow) must be refused, got errno {e}"
        );
        // mmap(MAP_SHARED, PROT_WRITE) — the door the MAP_SHARED experiment walked through
        let r = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        assert_eq!(
            r,
            libc::MAP_FAILED,
            "writable shared mapping must be refused"
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error().unwrap(),
            expect_mmap_errno,
            "writable shared mapping must be refused by fd mode (EACCES) or seal (EPERM)"
        );
    }

    /// The fd `create_backing_memfd` returns (== what `send_backing_fd` hands every
    /// clone) cannot pwrite/ftruncate/map-shared-writable the snapshot, even via a
    /// /proc/self/fd O_RDWR reopen, while read paths still see the snapshot bytes.
    #[test]
    fn test_backing_memfd_is_sealed_and_read_only() {
        let (path, mem_size) = write_test_snapshot();
        let mem_file = File::open(&path).unwrap();
        let (backing, _) = create_backing_memfd("seal-test", &mem_file, mem_size, false).unwrap();
        std::fs::remove_file(&path).unwrap();

        // All four seals present.
        let seals = unsafe { libc::fcntl(backing.as_raw_fd(), libc::F_GET_SEALS) };
        let want = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
        assert_eq!(seals & want, want, "expected all seals, got {seals:#x}");

        // The handed-out fd is O_RDONLY: pwrite dies on the fd mode (EBADF).
        assert_fd_cannot_write(backing.as_raw_fd(), libc::EBADF, libc::EACCES);

        // Reopening it O_RDWR through /proc (what a malicious/buggy clone could do)
        // must ALSO be unable to write — that is the seal doing its job.
        let rw = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/proc/self/fd/{}", backing.as_raw_fd()))
            .expect("O_RDWR reopen of a sealed memfd is allowed to open");
        assert_fd_cannot_write(rw.as_raw_fd(), libc::EPERM, libc::EPERM);

        // Read paths still work: MAP_PRIVATE sees the snapshot (and the zero page
        // stayed a hole but reads back as zeros).
        let map = unsafe { MmapOptions::new().map_copy(&backing).unwrap() };
        assert!(map[..4096].iter().all(|&b| b == 0xAB));
        assert!(map[4096..8192].iter().all(|&b| b == 0));
        assert!(map[8192..].iter().all(|&b| b == 0xCD));
    }

    /// Full-fidelity clone view: receive the backing fd over the real `send_backing_fd`
    /// SCM_RIGHTS path, then prove the RECEIVED fd cannot write — and that MAP_PRIVATE +
    /// UFFD MINOR registration + `continue_page` (UFFDIO_CONTINUE incl. the EEXIST race)
    /// all still work off the sealed, read-only fd.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_backing_memfd_is_sealed_and_serves_minor_faults() {
        let (path, mem_size) = write_test_snapshot();
        let mem_file = File::open(&path).unwrap();
        let (backing, _) =
            create_backing_memfd("seal-minor-test", &mem_file, mem_size, false).unwrap();
        std::fs::remove_file(&path).unwrap();

        // --- receive the fd exactly the way a clone's Firecracker does ---
        let (tx, rx) = std::os::unix::net::UnixStream::pair().unwrap();
        tx.set_nonblocking(true).unwrap();
        // SAFETY: the `AsyncFd` owns `tx` and the test never replaces it.
        let tx = unsafe { AsyncFd::register(tx) }.unwrap();
        send_backing_fd(&tx, &backing).await.unwrap();
        let mut hello = [0u8; 64];
        let (_, received) = rx.recv_with_fd(&mut hello).unwrap();
        let received = received.expect("backing fd must arrive with the hello message");

        // The received fd must be unable to modify the snapshot in every way.
        assert_fd_cannot_write(received.as_raw_fd(), libc::EBADF, libc::EACCES);

        // --- MAP_PRIVATE + MINOR + CONTINUE off the received fd ---
        let mut map = unsafe { MmapOptions::new().map_copy(&received).unwrap() };
        let base = map.as_mut_ptr() as usize;
        let uffd = userfaultfd::UffdBuilder::new()
            .close_on_exec(true)
            // Production wraps a non-blocking UFFD in AsyncFd. Linux reports POLLERR
            // unconditionally for a blocking userfaultfd, which makes readiness unable to
            // distinguish a queued demand fault in this mechanism-level test.
            .non_blocking(true)
            .user_mode_only(true)
            .create()
            .expect("creating userfaultfd (via /dev/userfaultfd)");
        uffd.register_with_mode(
            base as *mut std::ffi::c_void,
            mem_size,
            userfaultfd::RegisterMode::MINOR,
        )
        .expect("MINOR registration on a MAP_PRIVATE mapping of the sealed fd");

        // Exercise the production working-set replay helper in MINOR mode. Page zero is
        // backed by nonzero snapshot data and has not been touched, so CONTINUE must install
        // it proactively without first receiving a demand event.
        let segment = prefetch::Segment {
            host_addr: base,
            file_offset: 0,
            len: 4096,
        };
        assert_eq!(
            prefetch::populate_chunk(
                &uffd,
                &prefetch::Source::Minor,
                &segment,
                0,
                4096,
                "sealed-backing-minor-prefetch",
            )
            .expect("MINOR prefetch should continue the page"),
            4096
        );
        let mut readiness = libc::pollfd {
            fd: uffd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&mut readiness, 1, 0) },
            0,
            "prefetch must not leave a synthetic demand event queued"
        );
        assert_eq!(
            readiness.revents & (libc::POLLIN | libc::POLLERR | libc::POLLNVAL),
            0
        );
        assert_eq!(unsafe { std::ptr::read_volatile(base as *const u8) }, 0xAB);
        readiness.revents = 0;
        assert_eq!(
            unsafe { libc::poll(&mut readiness, 1, 0) },
            0,
            "reading a prefetched page must not fault on demand"
        );

        // Touch page 2 from another thread -> MINOR fault -> resolve with continue_page.
        let reader = std::thread::spawn(move || unsafe {
            std::ptr::read_volatile((base + 8192) as *const u8)
        });
        let mut demand_ready = libc::pollfd {
            fd: uffd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&mut demand_ready, 1, 5000) },
            1,
            "page-2 demand fault did not reach userfaultfd"
        );
        assert_ne!(demand_ready.revents & libc::POLLIN, 0);
        assert_eq!(demand_ready.revents & (libc::POLLERR | libc::POLLNVAL), 0);
        let event = uffd
            .read_event()
            .unwrap()
            .expect("ready non-blocking UFFD yields an event");
        let fault_addr = match event {
            Event::Pagefault {
                kind: FaultKind::Minor,
                addr,
                ..
            } => (addr as usize) & !0xFFF,
            other => panic!("expected a MINOR pagefault, got {other:?}"),
        };
        assert_eq!(fault_addr, base + 8192);
        match continue_page(&uffd, "seal-test", fault_addr, 4096).unwrap() {
            FaultOutcome::Resolved => {}
            _ => panic!("continue_page must resolve a pending MINOR fault"),
        }
        assert_eq!(
            reader.join().unwrap(),
            0xCD,
            "fault must be served snapshot content"
        );

        // The EEXIST race (page already mapped) is success, not an error.
        match continue_page(&uffd, "seal-test", fault_addr, 4096).unwrap() {
            FaultOutcome::Resolved => {}
            _ => panic!("EEXIST on an already-mapped page must count as resolved"),
        }

        // Guest-side CoW still works and never reaches the backing file.
        map[8192] = 0x11;
        assert_eq!(map[8192], 0x11);
        let pristine = unsafe { MmapOptions::new().map_copy_read_only(&received).unwrap() };
        assert_eq!(
            pristine[8192], 0xCD,
            "clone write must not reach the snapshot"
        );
    }

    // =========================================================================
    // Holes in a MINOR clone's backing memfd: the all-zero pages the server
    // leaves unwritten, which `UFFDIO_CONTINUE` has no page to map for.
    // =========================================================================

    /// A snapshot image file whose page `i` is filled with the byte `pages[i]`, so 0 makes an
    /// all-zero page. Rewound, because `create_backing_memfd` reads from the file position.
    fn image_file(pages: &[u8]) -> File {
        use std::io::{Seek, Write};
        let mut file = tempfile::tempfile().expect("creating a snapshot image");
        for byte in pages {
            file.write_all(&[*byte; 4096]).expect("writing the image");
        }
        file.rewind().expect("rewinding the image");
        file
    }

    /// Indices of the pages in `[base, base + pages * 4096)` that have a page table entry, read
    /// from `/proc/self/pagemap` (bit 63). `mincore` would not do here: for a file mapping it
    /// answers for the page cache, which holds a memfd page whether or not this mapping has it
    /// mapped.
    fn present_pages(base: usize, pages: usize) -> Vec<usize> {
        use std::os::unix::fs::FileExt;
        let pagemap = File::open("/proc/self/pagemap").expect("opening /proc/self/pagemap");
        let mut entries = vec![0u8; pages * 8];
        pagemap
            .read_exact_at(&mut entries, (base / 4096 * 8) as u64)
            .expect("reading /proc/self/pagemap");
        entries
            .as_chunks::<8>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, entry)| u64::from_le_bytes(**entry) & (1 << 63) != 0)
            .map(|(index, _)| index)
            .collect()
    }

    /// A MINOR-mode clone as Firecracker sets one up: its guest memory is a MAP_PRIVATE
    /// mapping of the backing memfd `create_backing_memfd` built from an image, registered
    /// MINOR on the clone's own userfaultfd.
    struct MinorClone {
        guest: memmap2::MmapMut,
        mem_size: usize,
        source: PageSource,
        mappings: [GuestRegionUffdMapping; 1],
    }

    impl MinorClone {
        const PAGE: usize = 4096;

        /// A clone of an image whose page `i` is filled with the byte `pages[i]`.
        fn new(pages: &[u8]) -> (Self, Uffd) {
            let mem_size = pages.len() * Self::PAGE;
            let (backing, holes) =
                create_backing_memfd("minor-clone", &image_file(pages), mem_size, false)
                    .expect("building the backing memfd");
            // SAFETY: a private mapping of a sealed memfd this test owns.
            let guest = unsafe { MmapOptions::new().map_copy(&backing) }
                .expect("mapping the backing memfd MAP_PRIVATE");
            let base = guest.as_ptr() as usize;
            let uffd = userfaultfd::UffdBuilder::new()
                .close_on_exec(true)
                .non_blocking(true)
                .user_mode_only(true)
                .create()
                .expect("creating userfaultfd (via /dev/userfaultfd)");
            uffd.register_with_mode(
                base as *mut libc::c_void,
                mem_size,
                userfaultfd::RegisterMode::MINOR,
            )
            .expect("MINOR registration on a MAP_PRIVATE mapping of the memfd");
            let holes = MemfdHoles::new(holes, &backing);
            let clone = Self {
                guest,
                mem_size,
                source: PageSource::Minor { backing, holes },
                mappings: [GuestRegionUffdMapping {
                    base_host_virt_addr: base as u64,
                    size: mem_size,
                    offset: 0,
                    page_size: Self::PAGE,
                }],
            };
            (clone, uffd)
        }

        fn page(&self, index: usize) -> usize {
            self.guest.as_ptr() as usize + index * Self::PAGE
        }

        fn ctx(&self) -> VmContext<'_> {
            VmContext {
                vm_id: "minor-clone",
                mappings: &self.mappings,
                source: &self.source,
                page_size: Self::PAGE,
                page_mask: !(Self::PAGE - 1),
                mem_size: self.mem_size,
                gate: test_gate(),
            }
        }

        fn state(&self) -> VmState {
            VmState {
                hand_over: HandOverState::Not,
                fault_count: 0,
                routing: FaultRouting::default(),
                fault_around: FaultAroundStats::default(),
                parked_faults: ParkedFaults::default(),
                removed: RemovedPages::default(),
                given_back: GivenBackStats::default(),
                hole_zero_filled: 0,
                zero_page_refused: false,
                replaying: false,
                read_batch: READ_BATCH,
                fault_workers: None,
                replay_progress: None,
                replay_limit: ReplayLimit::NONE,
                recorded: Some(PageSet::empty(self.mem_size as u64)),
                recording_sink: None,
                record_until: None,
                service_ended: None,
                started: std::time::Instant::now(),
                trace: None,
            }
        }

        fn present_pages(&self) -> Vec<usize> {
            present_pages(self.page(0), self.mem_size / Self::PAGE)
        }

        /// Touch `pages` the way another clone of the same snapshot would: through a private
        /// mapping of the backing memfd that no userfaultfd covers. A touch of a hole fills it
        /// in the memfd, and no event reaches any server.
        fn touch_as_another_clone(&self, pages: &[usize]) {
            let PageSource::Minor { backing, .. } = &self.source else {
                unreachable!("a MinorClone is served in minor mode")
            };
            // SAFETY: a private read-only mapping of a sealed memfd this test owns.
            let other = unsafe { MmapOptions::new().map_copy_read_only(backing) }
                .expect("mapping the memfd for another clone");
            for page in pages {
                // SAFETY: a page inside the mapping made above.
                unsafe { std::ptr::read_volatile(other.as_ptr().add(page * Self::PAGE)) };
            }
        }

        /// The first byte of a page of this clone that [`Self::present_pages`] showed mapped.
        /// A page that is not mapped would fault, and nothing serves this clone's faults.
        fn read_mapped(&self, page: usize) -> u8 {
            assert!(
                self.present_pages().contains(&page),
                "page {page} is not mapped"
            );
            // SAFETY: a mapped page of this clone's live mapping.
            unsafe { std::ptr::read_volatile(self.page(page) as *const u8) }
        }
    }

    /// `create_backing_memfd` returns a map of exactly the pages it left unwritten: every
    /// all-zero page and nothing else. A page with one non-zero byte is data, and so is a
    /// short last page, which is written whatever it holds. The memfd's own holes, as
    /// `SEEK_DATA` reports them, are the same pages.
    #[test]
    fn create_backing_memfd_returns_exactly_the_zero_pages() {
        use std::io::{Seek, Write};
        const PAGE: usize = 4096;
        let mut one_byte = [0u8; PAGE];
        one_byte[PAGE - 1] = 1;
        let mut image = tempfile::tempfile().expect("creating a snapshot image");
        for page in [[0xAB; PAGE], [0; PAGE], one_byte, [0; PAGE], [0; PAGE]] {
            image.write_all(&page).expect("writing the image");
        }
        image
            .write_all(&[0u8; 100])
            .expect("writing a short last page");
        image.rewind().expect("rewinding the image");
        let mem_size = 5 * PAGE + 100;

        let (backing, holes) = create_backing_memfd("hole-map", &image, mem_size, false)
            .expect("building the backing memfd");

        let marked: Vec<usize> = (0..8)
            .filter(|page| holes.covers(page * PAGE, PAGE))
            .collect();
        assert_eq!(marked, vec![1, 3, 4], "the map marks the all-zero pages");
        assert!(holes.covers(3 * PAGE, 2 * PAGE), "two holes in a row");
        assert!(
            !holes.covers(PAGE, 3 * PAGE),
            "a range with a data page in it"
        );

        let memfd_holes: Vec<usize> = (0..6)
            .filter(|page| {
                let offset = (page * PAGE) as libc::off_t;
                // SAFETY: lseek on a valid fd this test owns.
                let data = unsafe { libc::lseek(backing.as_raw_fd(), offset, libc::SEEK_DATA) };
                data != offset
            })
            .collect();
        assert_eq!(memfd_holes, marked, "the map describes the memfd's holes");
    }

    /// Replay of a recorded set that includes a page the backing memfd left as a hole. The
    /// kernel refuses `UFFDIO_CONTINUE` there (there is no page in the memfd to map), and a
    /// refused populate gives up the rest of its segment. Replay steps over the hole and
    /// maps every other recorded page.
    #[tokio::test]
    async fn minor_replay_steps_over_memfd_holes_and_finishes_the_run() {
        const PAGE: usize = MinorClone::PAGE;
        // Page 1 is all zeros, so the backing memfd leaves it unwritten.
        let (clone, uffd) = MinorClone::new(&[0xA1, 0, 0xA3, 0xA4]);
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let ctx = clone.ctx();
        let mut state = clone.state();
        // An earlier clone recorded all four pages, the zero page among them.
        let mut recorded = PageSet::empty(clone.mem_size as u64);
        recorded.insert_range(0, (4 * PAGE) as u64);

        let replayed = replay_working_set(
            &ctx,
            &async_uffd,
            std::sync::Arc::new(recorded.by_first_touch()),
            &mut state,
        )
        .await
        .expect("replay");
        assert_eq!(
            replayed,
            Replay::Finished {
                refused_segments: 0,
                filled_holes_mapped: 0,
            },
            "replay must not ask the kernel for the hole"
        );
        assert_eq!(
            clone.present_pages(),
            vec![0, 2, 3],
            "replay maps every recorded page except the hole"
        );
        // SAFETY: pages of this clone's live mapping that the line above showed mapped.
        let read = |page: usize| unsafe { std::ptr::read_volatile(clone.page(page) as *const u8) };
        assert_eq!((read(0), read(2), read(3)), (0xA1, 0xA3, 0xA4));
        assert_eq!(state.fault_count, 0, "nothing faulted");
    }

    /// A hole the backing memfd started with stops being one when a clone touches it: the
    /// touch fills the hole in the memfd, with no event reaching the server. Replay for a
    /// later clone must map that page like any other recorded page. A replay that still
    /// stepped over it would cost every later clone a round trip for each filled hole.
    #[tokio::test]
    async fn minor_replay_maps_a_memfd_hole_another_clone_filled() {
        const PAGE: usize = MinorClone::PAGE;
        // Pages 1 and 2 are all zeros, so the backing memfd leaves them unwritten.
        let (clone, uffd) = MinorClone::new(&[0xA1, 0, 0, 0xA4]);
        // An earlier clone touched page 1 and not page 2.
        clone.touch_as_another_clone(&[1]);
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let ctx = clone.ctx();
        let mut state = clone.state();
        let mut recorded = PageSet::empty(clone.mem_size as u64);
        recorded.insert_range(0, (4 * PAGE) as u64);

        let replayed = replay_working_set(
            &ctx,
            &async_uffd,
            std::sync::Arc::new(recorded.by_first_touch()),
            &mut state,
        )
        .await
        .expect("replay");
        assert_eq!(
            replayed,
            Replay::Finished {
                refused_segments: 0,
                filled_holes_mapped: 1,
            },
            "replay maps and counts the hole another clone filled, and does not ask the kernel \
             for the hole no clone filled"
        );
        assert_eq!(
            clone.present_pages(),
            vec![0, 1, 3],
            "replay maps the filled hole and steps over the other one"
        );
        assert_eq!(clone.read_mapped(1), 0, "a filled hole reads as zeros");
        assert_eq!(state.fault_count, 0, "nothing faulted");
    }

    /// A MINOR fault on a page the backing memfd started without is recorded like any other.
    /// Such a fault arrives only after another clone's touch filled the hole in the memfd,
    /// and a later clone's replay maps the page while it stays in the memfd's page cache.
    #[test]
    fn a_minor_fault_on_a_filled_memfd_hole_is_recorded() {
        let (clone, uffd) = MinorClone::new(&[0xB1, 0, 0xB3]);
        // Another clone reads page 1. That fills the hole in the memfd, without an event, so
        // this clone's touch of page 1 is a MINOR fault.
        clone.touch_as_another_clone(&[1]);

        let ctx = clone.ctx();
        let mut state = clone.state();
        for (page, want) in [(1, 0), (2, 0xB3)] {
            let vcpu = FaultingReader::spawn(clone.page(page));
            vcpu.wait_until_asleep();
            let outcome = drain_events(&uffd, &ctx, &mut state).expect("serving the fault");
            assert_eq!(outcome, DrainOutcome::QueueDrained);
            let (got, _) = vcpu.finish("the vCPU is still asleep after its fault was served");
            assert_eq!(got, want, "page {page}");
        }
        assert_eq!(state.fault_count, 2, "both touches faulted");
        let mut faulted = PageSet::empty(clone.mem_size as u64);
        faulted.insert_range(MinorClone::PAGE as u64, (2 * MinorClone::PAGE) as u64);
        let recorded = state.recorded.as_ref().expect("the clone records");
        assert_eq!(
            recorded.runs().collect::<Vec<_>>(),
            faulted.runs().collect::<Vec<_>>(),
            "the filled hole is recorded with the data page"
        );
        let page = MinorClone::PAGE as u64 / super::super::working_set::GRANULE;
        assert!(
            recorded.first_touch(page) > 0 && recorded.first_touch(2 * page) > 0,
            "the faults are recorded with their first-touch times"
        );
    }

    /// Replay with a given-back set and holes together. A run that is given back is stepped
    /// over whatever the memfd holds there, a filled hole included. A run that is not given
    /// back is split at the holes no clone has filled, and replay maps the data pages and the
    /// filled holes around them. The server fills the given-back set only for COPY clones, so
    /// this sets it directly to pin the order the replay loop asks in.
    #[tokio::test]
    async fn minor_replay_steps_over_given_back_runs_and_splits_the_rest_at_holes() {
        const PAGE: usize = MinorClone::PAGE;
        // Pages 1, 2, 4, 6 and 7 are holes.
        let (clone, uffd) = MinorClone::new(&[0xC0, 0, 0, 0xC3, 0, 0xC5, 0, 0]);
        // Earlier clones filled pages 2 and 6.
        clone.touch_as_another_clone(&[2, 6]);
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let ctx = clone.ctx();
        let mut state = clone.state();
        // Pages 1 to 3 are given back: a hole, a filled hole and a data page.
        state
            .removed
            .insert_range(PAGE, 3 * PAGE, PAGE, clone.mem_size);
        let mut recorded = PageSet::empty(clone.mem_size as u64);
        recorded.insert_range(0, (8 * PAGE) as u64);

        let replayed = replay_working_set(
            &ctx,
            &async_uffd,
            std::sync::Arc::new(recorded.by_first_touch()),
            &mut state,
        )
        .await
        .expect("replay");
        assert_eq!(
            replayed,
            Replay::Finished {
                refused_segments: 0,
                filled_holes_mapped: 1,
            },
            "replay counts the filled hole it maps, not the one that is given back, and does \
             not ask the kernel for a hole no clone filled"
        );
        assert_eq!(
            clone.present_pages(),
            vec![0, 5, 6],
            "pages 1 to 3 are given back, and pages 4 and 7 are holes"
        );
        assert_eq!(
            (
                clone.read_mapped(0),
                clone.read_mapped(5),
                clone.read_mapped(6)
            ),
            (0xC0, 0xC5, 0)
        );
    }

    // =========================================================================
    // FAIL CLOSED: a clone whose faults cannot be served must end up DEAD, not
    // silently wedged on frozen page faults.
    // =========================================================================

    /// A stand-in VMM that cannot outlive the test that spawned it.
    ///
    /// `std::process::Child` does nothing on drop, so a test that panicked between
    /// [`spawn_victim`] and its assertion left `sleep 600` behind as an orphan. A `Victim` is
    /// a [`TestChild`](crate::test_child::TestChild), which two things end: dropping it kills
    /// and reaps the process, and the kernel ends it if the thread that spawned it goes away
    /// first. The second is why a victim has to be spawned from the thread that runs the
    /// test, not from a helper thread that returns.
    ///
    /// Neither can pass for the production kill these tests assert on. The guard acts only
    /// when it goes out of scope, and [`assert_vmm_was_killed`] takes the victim by value and
    /// reads how it died before letting go of it. The kernel's signal is SIGTERM, so a victim
    /// that died with its spawning thread does not read as killed by SIGKILL.
    type Victim = crate::test_child::TestChild<std::process::Child>;

    /// Spawn a harmless long-lived process to stand in for a clone's VMM.
    ///
    /// The production code path under test is identical either way — `PeerVmm` is just a
    /// pinned handle to "the process on the other end of this connection" — so the only
    /// substitution is WHICH process gets killed. Using a real child (rather than the test
    /// process) is what lets the test assert the kill actually landed.
    fn spawn_victim() -> Victim {
        crate::test_child::spawn_sleep_std(600)
    }

    fn killed_by_sigkill(status: std::process::ExitStatus) -> bool {
        use std::os::unix::process::ExitStatusExt;
        status.signal() == Some(libc::SIGKILL)
    }

    /// Wait (bounded) for the stand-in VMM to die, then assert it died by SIGKILL.
    ///
    /// Bounded on purpose: the regression this guards against leaves the process ALIVE, and
    /// an unbounded wait would turn that into a hung test instead of a failing one. Verified
    /// by disabling the kill — the test then fails here in ~5s instead of blocking forever,
    /// and the stand-in process is reaped rather than leaked.
    async fn assert_vmm_was_killed(mut victim: Victim) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match victim.try_wait().expect("polling the stand-in VMM") {
                Some(status) => {
                    assert!(
                        killed_by_sigkill(status),
                        "an unservable clone's VMM must die by SIGKILL, got {status:?}"
                    );
                    return;
                }
                None if tokio::time::Instant::now() >= deadline => {
                    // The panic drops `victim`, and its guard kills and reaps the process.
                    panic!(
                        "the clone's VMM is STILL RUNNING after its UFFD service failed — \
                         future guest faults would remain frozen, silently wedging the clone"
                    );
                }
                None => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }

    /// A test that fails between spawning its stand-in VMM and asserting on it must not
    /// leave the stand-in running.
    ///
    /// `test_handler_failure_kills_the_clones_vmm` spawns its victim and then creates a
    /// userfaultfd. Where `/dev/userfaultfd` is not accessible that `expect` panics, and the
    /// `sleep 600` it had spawned lived on as an orphan. An orphan keeps every descriptor it
    /// inherited from the test runner, including the build's lock on the cargo target
    /// directory, so the next `make` in that checkout blocked for up to ten minutes.
    ///
    /// The thread below is such a test body. The pidfd names that exact process and reads
    /// gone only once the process has been reaped, so a victim that was killed and left as a
    /// zombie fails this too.
    #[test]
    fn a_victim_does_not_outlive_a_test_that_panics() {
        use crate::test_child::Pinned;

        let (pinned_tx, pinned_rx) = std::sync::mpsc::channel();
        // Named, because this panic is printed on every passing run.
        let failing_test = std::thread::Builder::new()
            .name("panics-on-purpose".to_string())
            .spawn(move || {
                let victim = spawn_victim();
                pinned_tx
                    .send(Pinned::new(victim.id()))
                    .expect("handing the pidfd over");
                panic!("stand-in for an expect that fails before the victim is asserted on");
            })
            .expect("spawning the failing test body");
        assert!(failing_test.join().is_err(), "the test body must panic");
        let pinned = pinned_rx
            .recv()
            .expect("the victim was pinned before the panic");

        // Read the verdict, then clean up BEFORE asserting on it: where the victim does
        // outlive the panic, this test must not leak the orphan it exists to catch.
        let outlived = pinned.is_present();
        if outlived {
            pinned.kill();
            let _ = pinned.reap();
        }
        assert!(
            !outlived,
            "the stand-in VMM (pid {}) was still there after the test that spawned it \
             panicked, and nothing else would have ended it for the rest of its 600 s",
            pinned.pid()
        );
    }

    /// The exit no drop guard covers is the test process being killed outright, which is
    /// what nextest does to a test that outlives its timeout: nothing unwinds, so nothing
    /// is dropped. `forget` stands in for that here. What is left is the kernel, which
    /// must end the victim when the thread that spawned it goes away.
    ///
    /// It must do so with SIGTERM. SIGKILL is what [`assert_vmm_was_killed`] expects from the
    /// production kill, and a victim spawned by mistake from a helper thread that returns
    /// must not satisfy that assertion.
    #[test]
    fn a_victim_whose_guard_never_runs_dies_with_the_thread_that_spawned_it() {
        use crate::test_child::Pinned;

        let (pinned_tx, pinned_rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("forgets-its-victim".to_string())
            .spawn(move || {
                let victim = spawn_victim();
                pinned_tx
                    .send(Pinned::new(victim.id()))
                    .expect("handing the pidfd over");
                std::mem::forget(victim);
            })
            .expect("spawning the thread that forgets its victim")
            .join()
            .expect("the spawning thread returns");
        let pinned = pinned_rx.recv().expect("the victim was pinned");

        let died = pinned.terminated_within(Duration::from_secs(5));
        if !died {
            // Never leave behind the orphan this test exists to catch.
            pinned.kill();
        }
        // Its handle was forgotten, so nothing else reaps it.
        let ended_by = pinned
            .reap()
            .expect("reaping the stand-in VMM through its pidfd");

        assert!(
            died,
            "the stand-in VMM (pid {}) was still running 5 s after the thread that spawned \
             it returned without dropping it; a test process that is killed outright would \
             leave it behind for the rest of its 600 s",
            pinned.pid()
        );
        assert_eq!(
            ended_by,
            Some(libc::SIGTERM),
            "the kernel must end it with the pdeath signal, and that must not be the \
             SIGKILL the production kill is recognised by"
        );
    }

    /// `PeerVmm::from_stream` must name the process that actually opened the connection —
    /// everything downstream (including a SIGKILL) is aimed at that PID.
    #[tokio::test]
    async fn test_peer_vmm_identifies_the_connecting_process() {
        let dir = std::env::temp_dir().join(format!("fcvm-peer-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peer.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();

        let connector = tokio::spawn({
            let path = path.clone();
            async move { UnixStream::connect(&path).await.unwrap() }
        });
        let (server_side, _) = listener.accept().await.unwrap();
        let _client_side = connector.await.unwrap();

        let peer = PeerVmm::from_stream(&server_side).expect("peer must be pinnable");
        assert_eq!(
            peer.pid,
            std::process::id(),
            "the pinned pidfd must refer to the connecting process"
        );
        assert!(
            PeerVmm::still_runs(&peer.pidfd),
            "liveness must be answered by the pidfd"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The peer handle must come from the SOCKET in one step. `SO_PEERCRED` + `pidfd_open`
    /// would leave a window in which the peer exits, its PID is recycled, and the pidfd ends
    /// up pinning a stranger that a later failure would then SIGKILL.
    #[test]
    fn test_peer_pidfd_is_taken_atomically_from_the_socket() {
        require_peer_pidfd_support()
            .expect("SO_PEERPIDFD must be available; the server refuses to start without it");

        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let pidfd = peer_pidfd(a.as_raw_fd()).expect("SO_PEERPIDFD on a connected socket");
        assert_eq!(
            pidfd_pid(&pidfd).unwrap(),
            std::process::id(),
            "the pidfd must name the peer of THIS socket"
        );

        // An unconnected socket has no peer: the failure must surface, never be papered over
        // with a PID guess.
        let lonely = std::os::unix::net::UnixDatagram::unbound().unwrap();
        assert!(
            peer_pidfd(lonely.as_raw_fd()).is_err(),
            "a socket with no peer must not yield a pidfd"
        );
    }

    /// The kill must land on the process we accepted, and must NEVER land on a stranger
    /// that later inherits the same PID — the pidfd is what guarantees that.
    #[test]
    fn test_peer_vmm_kill_targets_only_the_pinned_process() {
        let mut victim = spawn_victim();
        let peer = PeerVmm::from_pid(victim.id()).expect("pinning a live process");
        assert!(PeerVmm::still_runs(&peer.pidfd));

        assert!(
            peer.kill_now("test: fault handler failed"),
            "SIGKILL must be delivered"
        );
        let status = victim.wait().expect("reaping the victim");
        assert!(
            killed_by_sigkill(status),
            "the VMM must die by SIGKILL, got {status:?}"
        );

        // The process is reaped: its PID is now free for the OS to hand to anything. A
        // second kill through the pidfd must report "no such process" instead of signalling
        // whatever holds that number now.
        assert!(!PeerVmm::still_runs(&peer.pidfd));
        assert!(
            !peer.kill_now("test: second attempt after the process was reaped"),
            "a pidfd for a reaped process must refuse to signal, not hit a recycled PID"
        );
    }

    /// An admitted task can unwind outside the ordinary `Result` path. Dropping its pidfd is
    /// not enough: Firecracker retains the UFFD and the guest would remain alive but frozen.
    #[tokio::test]
    async fn admitted_task_panic_kills_the_pinned_vmm() {
        let victim = spawn_victim();
        let peer = PeerVmm::from_pid(victim.id()).unwrap();
        let task = tokio::spawn(async move {
            let _guard = PeerTaskGuard::new(peer, "vm-panicked-task");
            panic!("deterministic admitted-task panic");
        });
        assert!(task.await.unwrap_err().is_panic());
        assert_vmm_was_killed(victim).await;
    }

    /// A clone refused at the cap is killed on the refusals' own task set, which the served
    /// clones' count and `VM exited` lines never see, and gives its record slot back.
    #[tokio::test]
    async fn a_refused_clone_is_killed_apart_from_the_served_clones() {
        let victim = spawn_victim();
        let peer = PeerVmm::from_pid(victim.id()).unwrap();
        let mut refusals = Refusals::new(false);
        refusals.refuse(peer, "vm-refused".into(), "test: at the cap".into(), ());
        assert_eq!(refusals.tasks.len(), 1);
        refusals.drain().await;
        assert_vmm_was_killed(victim).await;
        assert_eq!(refusals.records.available_permits(), REFUSAL_RECORDS);
    }

    /// Whether process `pid` has exited. A killed child that its parent has not reaped yet
    /// has: its state in `/proc/<pid>/stat` is `Z`. For the tests that hold a stand-in VMM's
    /// PID and not its pidfd.
    fn has_exited(pid: u32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return true;
        };
        // The state is the first field after the command, which is in parentheses.
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().next());
        !matches!(state, Some(state) if state != "Z" && state != "X")
    }

    /// Wait, bounded, until `met`. The tests use it to reach a point the code under test
    /// gets to on its own task.
    async fn eventually(what: &str, met: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !met() {
            assert!(tokio::time::Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// The liveness check of the refusal tests and the server's own both tell a killed child
    /// from a running one before anything has reaped it.
    #[tokio::test]
    async fn a_killed_child_has_exited_before_it_is_reaped() {
        let victim = spawn_victim();
        let peer = PeerVmm::from_pid(victim.id()).unwrap();
        assert!(!has_exited(victim.id()));
        assert!(PeerVmm::still_runs(&peer.pidfd));
        assert!(peer.kill_now("test: a zombie"));
        eventually("the killed child is a zombie", || has_exited(victim.id())).await;
        assert!(!PeerVmm::still_runs(&peer.pidfd));
        assert_vmm_was_killed(victim).await;
    }

    /// The server handles SIGTERM and SIGINT, and a signal ends a poll of the pidfd without an
    /// answer. Taken for an exit, it would lose the reason a running VMM is killed for.
    #[test]
    fn a_signal_during_the_check_is_not_an_exit() {
        extern "C" fn ignore(_: libc::c_int) {}
        // SAFETY: an all-zero sigaction is valid. The handler does nothing, and it stays: a
        // signal sent last could still be on its way when the default action came back.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = ignore as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            let set = libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut());
            assert_eq!(set, 0);
        }
        let victim = spawn_victim();
        let peer = PeerVmm::from_pid(victim.id()).unwrap();
        // SAFETY: this thread's own handle.
        let checking = unsafe { libc::pthread_self() };
        let done = std::sync::atomic::AtomicBool::new(false);
        let taken_for_an_exit = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    // SAFETY: the scope keeps the checking thread until this one has ended.
                    unsafe { libc::pthread_kill(checking, libc::SIGUSR2) };
                }
            });
            let exits = (0..100_000)
                .filter(|_| !PeerVmm::still_runs(&peer.pidfd))
                .count();
            done.store(true, Ordering::Relaxed);
            exits
        });
        assert_eq!(taken_for_an_exit, 0, "of 100000 checks of a running VMM");
    }

    /// The log lines written while it is a thread's subscriber's writer.
    #[derive(Clone, Default)]
    struct LogLines(Arc<std::sync::Mutex<Vec<u8>>>);

    impl LogLines {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for LogLines {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogLines {
        type Writer = LogLines;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// What a test's stand-in for `record_failure` saw.
    #[derive(Default)]
    struct Recorded {
        pids: std::sync::Mutex<Vec<u32>>,
        at_once: AtomicUsize,
        most_at_once: AtomicUsize,
        already_dead: AtomicUsize,
    }

    impl Recorded {
        fn pids(&self) -> Vec<u32> {
            let mut pids = self.pids.lock().unwrap().clone();
            pids.sort_unstable();
            pids
        }
    }

    /// A record that notes the VMM it was for, waits on `gate`, and then notes whether
    /// that VMM has exited: a kill sent before the record began has taken effect by then
    /// (the record lasts 5 ms at least), and a kill that follows the record has not.
    fn gated_record(
        recorded: &Arc<Recorded>,
        gate: &Arc<tokio::sync::Semaphore>,
    ) -> impl for<'a> Fn(&'a PeerVmm, &'a str) -> RecordFuture<'a> + Send + Sync + 'static {
        let (recorded, gate) = (Arc::clone(recorded), Arc::clone(gate));
        move |peer, _reason| {
            let pid = peer.pid;
            let (recorded, gate) = (Arc::clone(&recorded), Arc::clone(&gate));
            let record: RecordFuture<'static> = Box::pin(async move {
                let at_once = recorded.at_once.fetch_add(1, Ordering::SeqCst) + 1;
                recorded.most_at_once.fetch_max(at_once, Ordering::SeqCst);
                recorded.pids.lock().unwrap().push(pid);
                let _turn = gate.acquire().await.unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
                if has_exited(pid) {
                    recorded.already_dead.fetch_add(1, Ordering::SeqCst);
                }
                recorded.at_once.fetch_sub(1, Ordering::SeqCst);
            });
            record
        }
    }

    /// A burst of refusals, many more than are recorded at once, as a C=128 ramp against a
    /// server at its cap sends them: every one of them gets its reason recorded, before its
    /// kill, `REFUSAL_RECORDS` at a time. Dropping the record of a refusal that found the
    /// slots taken left all but the first few clones of a burst with a bare snapshot-load
    /// error.
    #[tokio::test]
    async fn refusals_arriving_together_are_all_recorded_before_their_kills() {
        const BURST: usize = 8 * REFUSAL_RECORDS;
        let recorded = Arc::new(Recorded::default());
        let open = Arc::new(tokio::sync::Semaphore::new(BURST));
        let mut refusals = Refusals::with(
            REFUSAL_RECORDS,
            REFUSALS_IN_FLIGHT,
            REFUSAL_WAIT,
            gated_record(&recorded, &open),
        );
        let victims: Vec<Victim> = (0..BURST).map(|_| spawn_victim()).collect();
        let mut pids: Vec<u32> = victims.iter().map(|victim| victim.id()).collect();
        pids.sort_unstable();
        // No await between them: the accept loop hands refusals over faster than one records.
        for (index, victim) in victims.iter().enumerate() {
            let peer = PeerVmm::from_pid(victim.id()).unwrap();
            refusals.refuse(peer, format!("vm-{index}"), "test: at the cap".into(), ());
        }
        refusals.drain().await;
        assert_eq!(
            recorded.pids(),
            pids,
            "not every refused clone of the burst had its reason recorded"
        );
        assert_eq!(
            recorded.already_dead.load(Ordering::SeqCst),
            0,
            "a refused clone was killed before its reason was recorded"
        );
        assert_eq!(
            recorded.most_at_once.load(Ordering::SeqCst),
            REFUSAL_RECORDS,
            "the records of a burst run REFUSAL_RECORDS at a time"
        );
        for victim in victims {
            assert_vmm_was_killed(victim).await;
        }
    }

    /// With as many refusals in flight as the bound allows, the next refused clone is killed
    /// at once: no task, no record, so the tasks, pidfds and connections that refusals hold
    /// stay bounded however many clones are sent to a server at its cap.
    #[tokio::test]
    async fn a_refusal_past_the_in_flight_bound_is_killed_at_once_without_a_record() {
        let recorded = Arc::new(Recorded::default());
        let closed = Arc::new(tokio::sync::Semaphore::new(0));
        let mut refusals = Refusals::with(
            1,
            2,
            Duration::from_secs(60),
            gated_record(&recorded, &closed),
        );
        let in_flight = [spawn_victim(), spawn_victim()];
        for victim in &in_flight {
            let peer = PeerVmm::from_pid(victim.id()).unwrap();
            refusals.refuse(peer, "vm-in-flight".into(), "test: at the cap".into(), ());
        }
        let over = spawn_victim();
        let over_pid = over.id();
        let peer = PeerVmm::from_pid(over_pid).unwrap();
        refusals.refuse(peer, "vm-over".into(), "test: at the cap".into(), ());
        assert_eq!(
            refusals.tasks.len(),
            2,
            "a refusal past the in-flight bound was given a task"
        );
        assert_vmm_was_killed(over).await;
        // The two in flight are untouched: one recording behind the closed gate, one waiting.
        // The check waits for the record to have begun and a moment more, so a kill sent
        // ahead of the record would have taken effect.
        eventually("the first refusal is recording", || {
            recorded.pids().len() == 1
        })
        .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        for victim in &in_flight {
            assert!(
                !has_exited(victim.id()),
                "a refusal in flight was killed before its record"
            );
        }
        closed.add_permits(2);
        refusals.drain().await;
        assert!(!recorded.pids().contains(&over_pid));
        assert_eq!(recorded.pids().len(), 2);
        for victim in in_flight {
            assert_vmm_was_killed(victim).await;
        }
    }

    /// A refusal whose turn to record does not come within the wait is killed without a
    /// record: a refused VMM runs until its kill, so the kill is not put off for as long as
    /// the records ahead of it take.
    #[tokio::test]
    async fn a_refusal_whose_turn_does_not_come_is_killed_without_a_record() {
        let recorded = Arc::new(Recorded::default());
        let closed = Arc::new(tokio::sync::Semaphore::new(0));
        let mut refusals = Refusals::with(
            1,
            8,
            Duration::from_millis(50),
            gated_record(&recorded, &closed),
        );
        let recording = spawn_victim();
        let waiting = spawn_victim();
        let (recording_pid, waiting_pid) = (recording.id(), waiting.id());
        for victim in [&recording, &waiting] {
            let peer = PeerVmm::from_pid(victim.id()).unwrap();
            refusals.refuse(peer, "vm-refused".into(), "test: at the cap".into(), ());
        }
        // The first holds the only slot behind the closed gate; the second's wait runs out,
        // 50 ms after the first began to record.
        assert_vmm_was_killed(waiting).await;
        assert_eq!(recorded.pids(), [recording_pid]);
        assert!(
            !has_exited(recording_pid),
            "the refusal that is recording was killed before its record ended"
        );
        closed.add_permits(1);
        refusals.drain().await;
        assert_eq!(recorded.pids(), [recording_pid]);
        assert_ne!(recording_pid, waiting_pid);
        assert_vmm_was_killed(recording).await;
    }

    /// A minor-mode server's refusal ends, wait and record, before Firecracker gives up on
    /// the greeting and answers the load: a clone whose load was answered finds no reason
    /// yet and gets no pointer to the serve log. A copy-mode clone's Firecracker waits for
    /// the server as long as it takes, so its refusals keep the longer wait.
    #[test]
    fn a_minor_server_s_refusals_end_before_firecracker_answers_the_load() {
        let minor = Refusals::new(true);
        assert!(
            minor.wait + RECORD_BOUND < FIRECRACKER_MINOR_GREETING_TIMEOUT,
            "a minor-mode refusal can wait {:?} for its turn and {RECORD_BOUND:?} for its \
             record, and Firecracker answers the load after \
             {FIRECRACKER_MINOR_GREETING_TIMEOUT:?}",
            minor.wait
        );
        assert_eq!(Refusals::new(false).wait, REFUSAL_WAIT);

        // And the server tells its refusals which kind it is.
        let source = include_str!("server.rs");
        let code = &source[..source.find("#[cfg(test)]\nmod tests {").unwrap()];
        assert!(
            code.contains("Refusals::new(matches!(*self.source, PageSource::Minor { .. }))"),
            "the server does not build its refusals from its page source's mode"
        );
    }

    /// A stopping server kills the refusals still in flight at once. It does not wait for
    /// their turns and records, which can outlast the 10 s `snapshot serve` gives its server
    /// to stop, after which the working-set drain that follows them is skipped.
    #[tokio::test]
    async fn a_stopping_server_kills_the_refusals_in_flight_without_waiting() {
        let recorded = Arc::new(Recorded::default());
        let closed = Arc::new(tokio::sync::Semaphore::new(0));
        let mut refusals = Refusals::with(
            1,
            8,
            Duration::from_secs(60),
            gated_record(&recorded, &closed),
        );
        let recording = spawn_victim();
        let waiting = spawn_victim();
        let recording_pid = recording.id();
        for victim in [&recording, &waiting] {
            let peer = PeerVmm::from_pid(victim.id()).unwrap();
            refusals.refuse(peer, "vm-refused".into(), "test: at the cap".into(), ());
        }
        eventually("the first refusal is recording", || {
            recorded.pids().len() == 1
        })
        .await;
        // What the server logs for the stop. This test's runtime has one thread, so the
        // tasks dropped by the stop log through this thread's subscriber.
        let log = LogLines::default();
        let logged = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(log.clone())
                .with_ansi(false)
                .finish(),
        );
        tokio::time::timeout(Duration::from_secs(1), refusals.shutdown())
            .await
            .expect("stopping waited for a refusal that is recording and one that is waiting");
        drop(logged);
        assert!(refusals.tasks.is_empty());
        assert_vmm_was_killed(recording).await;
        assert_vmm_was_killed(waiting).await;
        assert_eq!(recorded.pids(), [recording_pid]);
        // The two kills are logged as what they are, with that as the kill's reason, and
        // not as an admitted clone's task that ended abnormally.
        let log = log.text();
        assert_eq!(
            log.matches(&format!("{REFUSAL_TASK_CANCELLED}; killing its VMM"))
                .count(),
            2,
            "the stop does not log each cancelled refusal: {log}"
        );
        assert_eq!(
            log.matches(&format!("reason={REFUSAL_TASK_CANCELLED}"))
                .count(),
            2,
            "the kills do not give the cancelled refusal as their reason: {log}"
        );
        assert!(
            !log.contains("admitted clone task"),
            "a refusal killed at the stop is logged as an admitted clone's task: {log}"
        );

        // The server's stop takes that path, before it waits for anything else.
        let source = include_str!("server.rs");
        let code = &source[..source.find("#[cfg(test)]\nmod tests {").unwrap()];
        let stopped = code
            .find("drop(listener);")
            .expect("the server does not drop its listener");
        let killed = code[stopped..]
            .find("refusals.shutdown().await;")
            .expect("a stopping server does not shut its refusals down");
        let drained = code[stopped..]
            .find("vm_tasks.join_next().await")
            .expect("a stopping server does not drain its clones");
        assert!(
            killed < drained,
            "the refusals are shut down after the drain"
        );
        assert!(
            !code.contains("refusals.drain()"),
            "the server waits for its refusals' turns and records"
        );
    }

    /// Cancellation can drop a spawned future before Tokio polls its body even once. The
    /// fail-closed guard must already exist then; constructing it inside the body is too late.
    #[tokio::test]
    async fn dropping_unpolled_admitted_task_kills_the_pinned_vmm() {
        let victim = spawn_victim();
        let peer = PeerVmm::from_pid(victim.id()).unwrap();
        let guard = PeerTaskGuard::new(peer, "vm-unpolled-task");
        let admitted = async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        };
        drop(admitted);
        assert_vmm_was_killed(victim).await;
    }

    /// The headline regression: when the page-fault handler fails, the clone's VMM is
    /// KILLED. Before this, the handler merely logged that the VM "should be killed" and
    /// left it alive to wedge on its next unserved page fault.
    ///
    /// The failure injected is a real one from `drain_events`: a fault at an address the
    /// handshake's mappings do not cover, which is unresolvable by construction.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_handler_failure_kills_the_clones_vmm() {
        use std::io::Write;

        // A snapshot to serve from (contents are irrelevant — the fault never resolves).
        let (snap_path, mem_size) = write_test_snapshot();
        let mem_file = File::open(&snap_path).unwrap();
        let mmap = unsafe { MmapOptions::new().len(mem_size).map(&mem_file).unwrap() };
        let source = Arc::new(PageSource::Copy {
            mmap: Arc::new(mmap),
            fault_around: 0,
            replay: ReplayPoolSlot::new(1),
            faults: FaultPoolSlot::default(),
            holes: FileHoles::default(),
            nv2: false,
            residency: true,
            written: None,
            track: None,
        });
        std::fs::remove_file(&snap_path).ok();

        // The clone's VMM: a real process the server can kill.
        let victim = spawn_victim();
        let peer = PeerVmm::from_pid(victim.id()).unwrap();

        // Stand in for the clone's guest memory + its userfaultfd.
        let guest = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(guest, libc::MAP_FAILED, "mmapping stand-in guest memory");
        let guest_addr = guest as usize;
        let uffd = userfaultfd::UffdBuilder::new()
            .close_on_exec(true)
            .non_blocking(false)
            .user_mode_only(true)
            .create()
            .expect("creating userfaultfd (via /dev/userfaultfd)");
        uffd.register(guest, 4096).expect("MISSING registration");

        let (server_side, client_side) = UnixStream::pair().unwrap();

        // Declare a region that does NOT contain `guest_addr`. The first fault is then
        // unmappable and `drain_events` fails — the same shape as a corrupt handshake or a
        // Firecracker/fcvm disagreement about the guest layout in production.
        let bogus_base = guest_addr.wrapping_add(1 << 30);
        let mappings = format!(
            r#"[{{"base_host_virt_addr": {bogus_base}, "size": 4096, "offset": 0, "page_size": 4096}}]"#
        );

        let client = client_side.into_std().unwrap();
        client.set_nonblocking(false).unwrap();
        client
            .send_with_fd(mappings.as_bytes(), uffd.as_raw_fd())
            .expect("sending mappings + uffd the way Firecracker does");
        // This stand-in deliberately drops the client copy, unlike production Firecracker,
        // which retains it. That makes the server's received fd the final reference so the
        // blocked test thread can terminate after the handler fails; production instead
        // leaves the corresponding fault frozen until the VMM is killed.
        drop(uffd);
        std::io::stdout().flush().ok();

        // Touch the guest page: blocks in the kernel until the fault is resolved.
        let toucher =
            std::thread::spawn(move || unsafe { std::ptr::read_volatile(guest_addr as *const u8) });

        // The production fail-closed path, verbatim.
        serve_clone_fail_closed(
            "vm-test",
            server_side,
            source,
            CloneWorkingSet::default(),
            4096,
            &peer,
        )
        .await;

        assert_vmm_was_killed(victim).await;

        // Because the test deliberately closed the final UFFD reference, its synthetic fault
        // resolves as zero. Production Firecracker retains a reference and would remain
        // frozen instead; in both cases the VMM kill is the required terminal outcome.
        assert_eq!(toucher.join().unwrap(), 0);
        unsafe { libc::munmap(guest, 4096) };
        drop(client);
    }

    /// A malformed event stream is a service failure, not evidence that the VMM exited.
    /// The error must reach the existing fail-closed path and kill the exact pidfd-pinned
    /// peer instead of silently abandoning a guest whose next fault would wedge.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_read_event_error_kills_the_clones_vmm() {
        use std::io::Write;

        let (snap_path, mem_size) = write_test_snapshot();
        let mem_file = File::open(&snap_path).unwrap();
        // SAFETY: the temporary snapshot file is immutable for the mapping's lifetime.
        let mmap = unsafe { MmapOptions::new().len(mem_size).map(&mem_file).unwrap() };
        let source = Arc::new(PageSource::Copy {
            mmap: Arc::new(mmap),
            fault_around: 0,
            replay: ReplayPoolSlot::new(1),
            faults: FaultPoolSlot::default(),
            holes: FileHoles::default(),
            nv2: false,
            residency: true,
            written: None,
            track: None,
        });
        std::fs::remove_file(&snap_path).ok();

        let victim = spawn_victim();
        let peer = PeerVmm::from_pid(victim.id()).unwrap();
        let (server_side, client_side) = UnixStream::pair().unwrap();

        // Pass a socket instead of a userfaultfd through the real SCM_RIGHTS handshake.
        // One byte is shorter than `uffd_msg`, so `read_event` deterministically returns
        // `IncompleteMsg` after the handshake succeeds.
        let (fake_uffd, mut event_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        event_writer.write_all(&[0x12]).unwrap();
        let mappings = r#"[{"base_host_virt_addr":4096,"size":4096,"offset":0,"page_size":4096}]"#;
        let client = client_side.into_std().unwrap();
        client.set_nonblocking(false).unwrap();
        client
            .send_with_fd(mappings.as_bytes(), fake_uffd.as_raw_fd())
            .expect("send malformed event fd through the real handshake");

        serve_clone_fail_closed(
            "vm-read-error",
            server_side,
            source,
            CloneWorkingSet::default(),
            mem_size,
            &peer,
        )
        .await;
        assert_vmm_was_killed(victim).await;

        drop(client);
        drop(fake_uffd);
        drop(event_writer);
    }

    /// A clone whose VMM ended by itself reports that, not this server's failure, also while
    /// its fcvm has not reaped the VMM yet. The same failures of the service are recorded for
    /// a clone whose VMM still runs.
    #[tokio::test]
    async fn a_failed_service_is_recorded_only_for_a_vmm_that_still_runs() {
        use super::super::failure::{read_failure, FAILURE_FILE};
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let runtime_dir = dir.path().join("vm-clone");
        std::fs::create_dir(&runtime_dir).unwrap();
        let manager = crate::state::StateManager::new(state_dir.clone());
        manager.init().await.unwrap();
        // This process stands for the clone's fcvm: it is the VMM's parent.
        let mut state = crate::state::VmState::new("vm-clone".into(), "alpine".into(), 1, 128);
        state.pid = Some(std::process::id());
        state.config.vm_runtime_dir = Some(runtime_dir.clone());
        manager.save_state(&state).await.unwrap();

        let (mem, mem_size) = write_test_snapshot();
        let config = dir.path().join("config.json");
        std::fs::write(&config, "{}").unwrap();
        // One recorded page, so the service starts with a replay. Replay reads the
        // userfaultfd without a look at the pidfd, so its failure does not depend on which of
        // the two is seen first.
        let store = Arc::new(
            WorkingSetStore::open(
                &mem,
                mem_size as u64,
                &config,
                &dir.path().join("snap.lock"),
                &crate::uffd::WorkingSetKey::UNKEYED,
            )
            .unwrap(),
        );
        let mut recorder = store.admit_recorder().unwrap();
        recorder.insert_range_at(0, 4096, 1);
        store.finish_recording(&recorder, [false; crate::uffd::working_set::TIERS]);
        let mem_file = File::open(&mem).unwrap();
        // SAFETY: the temporary snapshot file is immutable for the mapping's lifetime.
        let mmap = Arc::new(unsafe { MmapOptions::new().len(mem_size).map(&mem_file).unwrap() });
        std::fs::remove_file(&mem).unwrap();

        for (fault_service, exited) in [(true, false), (true, true), (false, false), (false, true)]
        {
            let _ = std::fs::remove_file(runtime_dir.join(FAILURE_FILE));
            let mut vmm = spawn_victim();
            let peer = PeerVmm::from_pid(vmm.id()).unwrap();
            peer.bind_clone(state_dir.clone()).await.unwrap();
            assert!(peer.clone.get().is_some(), "the clone was not found");

            let (server_side, client_side) = UnixStream::pair().unwrap();
            let client = client_side.into_std().unwrap();
            // A socket in place of the userfaultfd. One byte is shorter than an event, so the
            // first read fails, in the fault service.
            let (fake_uffd, mut events) = std::os::unix::net::UnixStream::pair().unwrap();
            events.write_all(&[0x12]).unwrap();
            if fault_service {
                let mappings =
                    r#"[{"base_host_virt_addr":4096,"size":4096,"offset":0,"page_size":4096}]"#;
                client
                    .send_with_fd(mappings.as_bytes(), fake_uffd.as_raw_fd())
                    .unwrap();
            }
            // Without a message the handshake fails, ahead of the fault service.
            drop(client);

            if exited {
                vmm.kill().unwrap();
                eventually("the VMM is a zombie", || has_exited(vmm.id())).await;
            }
            let source = Arc::new(PageSource::Copy {
                mmap: Arc::clone(&mmap),
                fault_around: 0,
                replay: ReplayPoolSlot::new(1),
                faults: FaultPoolSlot::default(),
                holes: FileHoles::default(),
                nv2: false,
                residency: true,
                written: None,
                track: None,
            });
            let working_set = CloneWorkingSet {
                store: Some(Arc::clone(&store)),
                persistence: None,
                record_window: Duration::ZERO,
                replay_limit: ReplayLimit::NONE,
                progress: None,
            };
            serve_clone_fail_closed(
                "vm-clone",
                server_side,
                source,
                working_set,
                mem_size,
                &peer,
            )
            .await;

            let recorded = read_failure(&runtime_dir);
            if exited {
                vmm.wait().unwrap();
                assert_eq!(
                    recorded, None,
                    "a VMM that exited by itself is reported as ended by its memory server \
                     (fault service: {fault_service})"
                );
            } else {
                let failed = if fault_service {
                    "reading userfaultfd events"
                } else {
                    "UFFD handshake failed"
                };
                assert!(
                    recorded.as_deref().is_some_and(|r| r.contains(failed)),
                    "not the reason for the kill of a running VMM: {recorded:?}"
                );
                assert_vmm_was_killed(vmm).await;
            }
        }
    }

    #[test]
    fn test_max_clones_default_and_overrides() {
        assert_eq!(
            parse_max_clones(None).unwrap(),
            DEFAULT_MAX_CLONES_PER_SERVER
        );
        assert_eq!(parse_max_clones(Some("8")).unwrap(), 8);
        assert_eq!(parse_max_clones(Some(" 8 ")).unwrap(), 8);

        // A bound that cannot be honoured must fail loudly rather than silently reverting
        // to "unbounded", which is the condition the cap exists to prevent.
        let err = parse_max_clones(Some("0")).unwrap_err().to_string();
        assert!(err.contains("at least 1"), "unexpected error: {err}");
        let err = parse_max_clones(Some("lots")).unwrap_err().to_string();
        assert!(
            err.contains("not a non-negative integer"),
            "unexpected: {err}"
        );
        assert!(parse_max_clones(Some("-1")).is_err());
    }

    /// Two servers must never name the same socket: the old scheme let one server unlink
    /// the socket another was still accepting on (both on startup and on drop).
    #[test]
    fn test_socket_path_is_unique_per_server_instance() {
        let dir = Path::new("/data");
        let a = UffdServer::socket_path_for(dir, "snap", 42, 1000);
        let b = UffdServer::socket_path_for(dir, "snap", 42, 2000); // same PID, reused
        let c = UffdServer::socket_path_for(dir, "snap", 43, 1000); // same start, other PID
        assert_ne!(a, b, "a recycled PID must not reuse the socket name");
        assert_ne!(a, c);
        assert_eq!(
            a,
            UffdServer::socket_path_for(dir, "snap", 42, 1000),
            "the name must be reconstructible: clones derive it from the serve state file"
        );
        assert_eq!(a, Path::new("/data/uffd-snap-42-1000.sock"));
    }

    /// Poll the kernel until `tid` is parked in `handle_userfault`, or panic. This is
    /// the oracle that makes the stranded-faulter tests deterministic: a queued fault
    /// event does NOT imply the faulter finished its final PTE recheck and slept, and a
    /// PTE installed inside that window lets the faulter skip sleeping entirely —
    /// turning the test into a false green on an unfixed tree.
    fn wait_parked_in_handle_userfault(tid: libc::pid_t) {
        for _ in 0..5000 {
            let wchan =
                std::fs::read_to_string(format!("/proc/self/task/{tid}/wchan")).unwrap_or_default();
            if wchan.trim() == "handle_userfault" {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("faulter (tid {tid}) never parked in handle_userfault within 5s");
    }

    /// A guest thread that makes one access, as a vCPU does. An access whose fault reaches the
    /// server sleeps in the kernel until the server answers it, so an access that has not
    /// returned is how a test sees that. `T` is what the access reports once it returns.
    struct FaultingThread<T> {
        tid: libc::pid_t,
        done: std::sync::mpsc::Receiver<T>,
        thread: std::thread::JoinHandle<()>,
    }

    /// A [`FaultingThread`] that reads one byte, and reports what it read and how long the
    /// read was blocked.
    type FaultingReader = FaultingThread<(u8, Duration)>;

    /// A [`FaultingThread`] that writes one byte, and reports the minor faults the write took
    /// on its thread.
    type FaultingWriter = FaultingThread<libc::c_long>;

    impl<T: Send + 'static> FaultingThread<T> {
        fn start(access: impl FnOnce() -> T + Send + 'static) -> Self {
            let (tid_tx, tid_rx) = std::sync::mpsc::channel();
            let (done_tx, done) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                // SAFETY: gettid on the current thread.
                tid_tx.send(unsafe { libc::gettid() }).ok();
                done_tx.send(access()).ok();
            });
            let tid = tid_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the faulting thread's id");
            Self { tid, done, thread }
        }

        /// Returns once the thread is asleep in its fault; see
        /// [`wait_parked_in_handle_userfault`] for why a queued event does not prove that.
        fn wait_until_asleep(&self) {
            wait_parked_in_handle_userfault(self.tid);
        }

        /// What the access reported, once it returns within `timeout`. The thread itself when
        /// it has not, so the test can answer its fault and finish it.
        fn finish_within(self, timeout: Duration) -> std::result::Result<T, Self> {
            match self.done.recv_timeout(timeout) {
                Ok(report) => {
                    self.thread.join().expect("faulting thread");
                    Ok(report)
                }
                Err(_) => Err(self),
            }
        }

        /// What the access reported, once it returns.
        fn finish(self, why_it_must_return: &str) -> T {
            match self.finish_within(Duration::from_secs(5)) {
                Ok(report) => report,
                Err(_) => panic!("{why_it_must_return}"),
            }
        }
    }

    impl FaultingReader {
        fn spawn(addr: usize) -> Self {
            Self::start(move || {
                let blocked = std::time::Instant::now();
                // SAFETY: `addr` is inside a mapping that outlives this thread.
                let got = unsafe { std::ptr::read_volatile(addr as *const u8) };
                (got, blocked.elapsed())
            })
        }
    }

    impl FaultingWriter {
        fn spawn(addr: usize, value: u8) -> Self {
            Self::start(move || {
                let before = minor_faults_of_this_thread();
                // SAFETY: `addr` is inside a mapping that outlives this thread.
                unsafe { std::ptr::write_volatile(addr as *mut u8, value) };
                minor_faults_of_this_thread() - before
            })
        }
    }

    /// Anonymous private memory registered MISSING on a fresh userfaultfd, which is what
    /// Firecracker hands the server for a COPY clone. `features` is what the clone asked the
    /// kernel for; a clone with a balloon asks for `EVENT_REMOVE`.
    fn missing_guest_memory(len: usize, features: userfaultfd::FeatureFlags) -> (usize, Uffd) {
        // SAFETY: fresh anonymous mapping.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(base, libc::MAP_FAILED, "mapping stand-in guest memory");
        let uffd = userfaultfd::UffdBuilder::new()
            .close_on_exec(true)
            .non_blocking(true)
            .user_mode_only(true)
            .require_features(features)
            .create()
            .expect("creating userfaultfd (via /dev/userfaultfd)");
        uffd.register(base, len).expect("MISSING registration");
        (base as usize, uffd)
    }

    /// Block until the userfaultfd has an event queued, or panic with `what` never arrived.
    fn wait_for_uffd_event(uffd: &Uffd, what: &str) {
        let mut pfd = libc::pollfd {
            fd: uffd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialised pollfd, owned fd.
        assert!(
            unsafe { libc::poll(&mut pfd, 1, 5000) } > 0,
            "{what} never reached the userfaultfd"
        );
    }

    /// EEXIST from UFFDIO_CONTINUE proves the PTE is present — NOT that the faulter was
    /// woken. The kernel's check-then-sleep window lets a faulter enqueue AFTER a racing
    /// winner's wake scan, which is why userfaultfd(2) requires an explicit UFFDIO_WAKE
    /// after EEXIST. This is the userspace half of the 4K-minor clone wedge: the VMM's
    /// device thread parked forever in `handle_userfault`, the victim uffd's fdinfo
    /// reading `pending:0 total:1` (one read-but-never-woken fault), the serve idle.
    ///
    /// Deterministic — no race roulette: the "winner" installs the PTE with wake=false
    /// (a legal stand-in for a wake scan the sleeper missed), so the sleeping reader can
    /// be released ONLY by `continue_page`'s EEXIST arm issuing the mandated wake.
    #[test]
    fn eexist_resolution_wakes_the_stranded_faulter() {
        use std::os::unix::io::FromRawFd;
        use std::sync::mpsc;
        use std::time::Duration;

        const PAGE: usize = 4096;
        // Pinned from uapi/linux/userfaultfd.h: _IOWR(0xAA, 0x3F, uffdio_api) and
        // _IOWR(0xAA, 0x00, uffdio_register); identical on x86_64 and aarch64.
        const UFFDIO_API: libc::c_ulong = 0xc018_aa3f;
        const UFFDIO_REGISTER: libc::c_ulong = 0xc020_aa00;
        const UFFD_FEATURE_MINOR_SHMEM: u64 = 1 << 10;
        const UFFDIO_REGISTER_MODE_MINOR: u64 = 1 << 2;

        #[repr(C)]
        struct UffdioApi {
            api: u64,
            features: u64,
            ioctls: u64,
        }
        #[repr(C)]
        struct UffdioRange {
            start: u64,
            len: u64,
        }
        #[repr(C)]
        struct UffdioRegister {
            range: UffdioRange,
            mode: u64,
            ioctls: u64,
        }

        // The crate's builder cannot negotiate MINOR_SHMEM (no such FeatureFlag in 0.9),
        // so the api/register handshake is raw; the fd then becomes an ordinary `Uffd`
        // and `continue_page` runs exactly as production runs it. /dev/userfaultfd is a
        // CONTROL device: the real uffd comes from its USERFAULTFD_IOC_NEW ioctl
        // (_IO(0xAA, 0x00)), with the O_* flags as the ioctl argument.
        const USERFAULTFD_IOC_NEW: libc::c_ulong = 0xAA00;
        let dev =
            unsafe { libc::open(c"/dev/userfaultfd".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        assert!(
            dev >= 0,
            "open /dev/userfaultfd: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: valid control fd; IOC_NEW returns a fresh uffd fd.
        let raw =
            unsafe { libc::ioctl(dev, USERFAULTFD_IOC_NEW, libc::O_CLOEXEC | libc::O_NONBLOCK) };
        assert!(
            raw >= 0,
            "USERFAULTFD_IOC_NEW: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: closing the control fd; the created uffd is independent of it.
        unsafe { libc::close(dev) };
        let mut api = UffdioApi {
            api: 0xAA,
            features: UFFD_FEATURE_MINOR_SHMEM,
            ioctls: 0,
        };
        // SAFETY: valid fd, matching pinned request/struct pair.
        let rc = unsafe { libc::ioctl(raw, UFFDIO_API, &mut api) };
        assert_eq!(
            rc,
            0,
            "UFFDIO_API(MINOR_SHMEM): {}",
            std::io::Error::last_os_error()
        );

        // One-page memfd whose page is RESIDENT: minor faults require page-in-cache.
        let memfd = unsafe { libc::memfd_create(c"eexist-wake".as_ptr(), 0) };
        assert!(memfd >= 0);
        assert_eq!(unsafe { libc::ftruncate(memfd, PAGE as libc::off_t) }, 0);
        // SAFETY: fresh shared mapping of the memfd, written then unmapped.
        unsafe {
            let shared = libc::mmap(
                std::ptr::null_mut(),
                PAGE,
                libc::PROT_WRITE,
                libc::MAP_SHARED,
                memfd,
                0,
            );
            assert_ne!(shared, libc::MAP_FAILED);
            std::ptr::write_volatile(shared as *mut u8, 0x5A);
            libc::munmap(shared, PAGE);
        }

        // SAFETY: fresh private mapping of the same memfd.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                memfd,
                0,
            )
        };
        assert_ne!(base, libc::MAP_FAILED);
        let mut reg = UffdioRegister {
            range: UffdioRange {
                start: base as u64,
                len: PAGE as u64,
            },
            mode: UFFDIO_REGISTER_MODE_MINOR,
            ioctls: 0,
        };
        // SAFETY: valid fd, matching pinned request/struct pair.
        let rc = unsafe { libc::ioctl(raw, UFFDIO_REGISTER, &mut reg) };
        assert_eq!(
            rc,
            0,
            "UFFDIO_REGISTER(MINOR): {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `raw` is a live uffd whose API handshake just succeeded.
        let uffd = unsafe { Uffd::from_raw_fd(raw) };

        let addr = base as usize;
        let (tid_tx, tid_rx) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            // SAFETY: gettid on the current thread.
            tid_tx.send(unsafe { libc::gettid() }).ok();
            // Minor-faults (page resident, PTE absent) and sleeps until woken.
            // SAFETY: addr is a live registered mapping for the test's lifetime.
            let got = unsafe { std::ptr::read_volatile(addr as *const u8) };
            tx.send(got).ok();
        });
        let reader_tid = tid_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader tid");

        let mut pfd = libc::pollfd {
            fd: uffd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialised pollfd, owned fd.
        assert!(
            unsafe { libc::poll(&mut pfd, 1, 5000) } > 0,
            "no fault event within 5s"
        );
        match uffd.read_event() {
            Ok(Some(userfaultfd::Event::Pagefault { .. })) => {}
            other => panic!("expected the reader's pagefault event, got {other:?}"),
        }

        // ORACLE: the event proves the reader QUEUED, not that it finished its final
        // PTE recheck and slept. If the winner's PTE lands inside that window the
        // reader never sleeps and the test would pass without any fix. Proceed only
        // once the kernel reports the reader parked in handle_userfault.
        wait_parked_in_handle_userfault(reader_tid);

        // The racing winner: installs the PTE with NO wake. The fault event is already
        // consumed above and the reader is PROVEN asleep, so nothing else will ever
        // wake it.
        uffd.r#continue(base, PAGE, false)
            .expect("winner's CONTINUE must succeed");

        // The handler under test answers the consumed fault: it must see EEXIST and wake.
        let outcome = continue_page(&uffd, "eexist-wake-test", addr, PAGE).expect("continue_page");
        assert!(matches!(outcome, FaultOutcome::Resolved));

        let got = rx.recv_timeout(Duration::from_secs(5)).expect(
            "faulter still asleep after EEXIST resolution — continue_page must UFFDIO_WAKE \
             the granule (userfaultfd(2) EEXIST contract); this is the 4K clone wedge",
        );
        assert_eq!(got, 0x5A, "reader must observe the resident page's bytes");
        reader.join().expect("reader thread");
        // SAFETY: unmapping our own mapping; memfd close releases the file.
        unsafe {
            libc::munmap(base, PAGE);
            libc::close(memfd);
        }
    }

    /// The COPY twin of the stranded-faulter test: the default (file-backed) serve mode
    /// resolves MISSING faults with UFFDIO_COPY, whose EEXIST has the same check-then-sleep
    /// window. Linux's own uffd selftests wake after COPY EEXIST. Constructs the stranded
    /// state with the parked-oracle, then answers the consumed fault the way the handler
    /// does, through `copy_page`, which must see EEXIST and wake.
    #[test]
    fn eexist_copy_resolution_wakes_the_stranded_faulter() {
        const PAGE: usize = 4096;
        let (addr, uffd) = missing_guest_memory(PAGE, userfaultfd::FeatureFlags::empty());

        let reader = FaultingReader::spawn(addr);
        wait_for_uffd_event(&uffd, "the reader's fault");
        match uffd.read_event() {
            Ok(Some(userfaultfd::Event::Pagefault { .. })) => {}
            other => panic!("expected the reader's pagefault event, got {other:?}"),
        }
        reader.wait_until_asleep();

        // The racing winner: fills the page with NO wake; the event is consumed and
        // the reader is proven asleep.
        let snapshot = vec![0xA5u8; PAGE];
        // SAFETY: `snapshot` outlives the ioctl; `addr` is the registered page.
        unsafe {
            uffd.copy(
                snapshot.as_ptr().cast(),
                addr as *mut libc::c_void,
                PAGE,
                false,
            )
        }
        .expect("winner's COPY must succeed");

        // The handler under test answers the consumed fault: it must see EEXIST and wake.
        let outcome = copy_page(
            &uffd,
            "eexist-copy-wake-test",
            &ReplayGate::default(),
            &snapshot,
            addr,
            0,
            PAGE,
            false,
        )
        .expect("copy_page");
        assert!(matches!(outcome, FaultOutcome::AlreadyPresent));

        let (got, _) = reader.finish(
            "faulter still asleep after COPY EEXIST: copy_page must UFFDIO_WAKE the granule \
             (userfaultfd(2) EEXIST contract; the COPY-mode half of the clone wedge)",
        );
        assert_eq!(got, 0xA5, "reader must observe the winner's bytes");
        // SAFETY: unmapping our own mapping, with no thread left that uses it.
        unsafe { libc::munmap(addr as *mut libc::c_void, PAGE) };
    }

    /// A COPY-mode clone with a balloon, as far as the fault path can tell: guest memory
    /// registered MISSING on a userfaultfd that asked for REMOVE events, and a snapshot whose
    /// page `i` is filled with the byte `i + 1`, mapped as its page source.
    struct BalloonedCopyClone {
        base: usize,
        mem_size: usize,
        source: PageSource,
        mappings: [GuestRegionUffdMapping; 1],
    }

    impl BalloonedCopyClone {
        const PAGE: usize = 4096;

        fn new(pages: usize) -> (Self, Uffd) {
            let mem_size = pages * Self::PAGE;
            let mut snapshot = memmap2::MmapMut::map_anon(mem_size).expect("mapping a snapshot");
            for (index, page) in snapshot
                .as_chunks_mut::<{ Self::PAGE }>()
                .0
                .iter_mut()
                .enumerate()
            {
                page.fill((index + 1) as u8);
            }
            let mmap = snapshot.make_read_only().expect("sealing the snapshot");
            let (base, uffd) =
                missing_guest_memory(mem_size, userfaultfd::FeatureFlags::EVENT_REMOVE);
            let clone = Self {
                base,
                mem_size,
                source: PageSource::Copy {
                    mmap: Arc::new(mmap),
                    fault_around: 0,
                    replay: ReplayPoolSlot::new(1),
                    faults: FaultPoolSlot::default(),
                    holes: FileHoles::default(),
                    nv2: false,
                    residency: true,
                    written: None,
                    track: None,
                },
                mappings: [GuestRegionUffdMapping {
                    base_host_virt_addr: base as u64,
                    size: mem_size,
                    offset: 0,
                    page_size: Self::PAGE,
                }],
            };
            (clone, uffd)
        }

        fn page(&self, index: usize) -> usize {
            self.base + index * Self::PAGE
        }

        fn ctx(&self) -> VmContext<'_> {
            VmContext {
                vm_id: "ballooned-copy-clone",
                mappings: &self.mappings,
                source: &self.source,
                page_size: Self::PAGE,
                page_mask: !(Self::PAGE - 1),
                mem_size: self.mem_size,
                gate: test_gate(),
            }
        }

        fn state() -> VmState {
            VmState {
                hand_over: HandOverState::Not,
                fault_count: 0,
                routing: FaultRouting::default(),
                fault_around: FaultAroundStats::default(),
                parked_faults: ParkedFaults::default(),
                removed: RemovedPages::default(),
                given_back: GivenBackStats::default(),
                hole_zero_filled: 0,
                zero_page_refused: false,
                replaying: false,
                read_batch: READ_BATCH,
                fault_workers: None,
                replay_progress: None,
                replay_limit: ReplayLimit::NONE,
                recorded: None,
                recording_sink: None,
                record_until: None,
                service_ended: None,
                started: std::time::Instant::now(),
                trace: None,
            }
        }

        /// The balloon: `madvise(MADV_DONTNEED)` on page 0 from another thread. It raises
        /// `mmap_changing`, queues a REMOVE event and sleeps until the event is read. Returns
        /// once the event is queued. The kernel refuses every populate ioctl on this
        /// userfaultfd from here until that thread runs again, which it cannot do before the
        /// event is read.
        fn inflate_page_zero(&self, uffd: &Uffd) -> std::thread::JoinHandle<libc::c_int> {
            let base = self.base;
            let balloon = std::thread::spawn(move || {
                // SAFETY: advising this test's own live mapping.
                unsafe { libc::madvise(base as *mut libc::c_void, Self::PAGE, libc::MADV_DONTNEED) }
            });
            wait_for_uffd_event(uffd, "the REMOVE event");
            balloon
        }

        /// A balloon that keeps inflating: back-to-back single-page `madvise` calls over the
        /// first `pages` pages, from a thread pinned to `cpu`, until stopped or until `until`.
        /// Each call sleeps until the handler reads its REMOVE event.
        fn inflate_until_stopped(
            &self,
            pages: usize,
            cpu: usize,
            until: Option<std::time::Instant>,
        ) -> BalloonStream {
            let base = self.base;
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread = std::thread::spawn({
                let stop = Arc::clone(&stop);
                move || {
                    let _pinned = PinnedThread::to(cpu);
                    let mut calls = 0u64;
                    while !stop.load(Ordering::Relaxed)
                        && until.is_none_or(|until| std::time::Instant::now() < until)
                    {
                        let page = base + (calls as usize % pages) * Self::PAGE;
                        // SAFETY: advising this test's own live mapping.
                        let rc = unsafe {
                            libc::madvise(
                                page as *mut libc::c_void,
                                Self::PAGE,
                                libc::MADV_DONTNEED,
                            )
                        };
                        assert_eq!(rc, 0, "madvise");
                        calls += 1;
                    }
                    calls
                }
            });
            BalloonStream { stop, thread }
        }

        /// Unmap the guest memory. Only after every thread that touches it has been joined:
        /// a thread woken from a fault on an address that is no longer mapped takes SIGSEGV,
        /// which would turn a failed assertion into a crashed test binary.
        fn unmap(self) {
            // SAFETY: unmapping our own mapping, with no thread left that uses it.
            unsafe { libc::munmap(self.base as *mut libc::c_void, self.mem_size) };
        }
    }

    /// Issue #961, demand half. With a balloon, a REMOVE event left unread keeps
    /// `mmap_changing` raised and the kernel answers the fault's UFFDIO_COPY with `EAGAIN`
    /// and no progress. The vCPU behind that fault is still asleep, so the handler must
    /// neither fail (which kills the clone's VMM) nor drop the fault: it parks it and a
    /// retry after the drain resolves it.
    ///
    /// Drives the production `drain_events` and `retry_parked_faults` against a real
    /// userfaultfd. `read` hands out a pending fault ahead of any queued event, so the COPY
    /// is always attempted while the REMOVE is still unread.
    #[test]
    fn a_demand_copy_behind_an_unread_remove_event_parks_and_resolves() {
        let (clone, uffd) = BalloonedCopyClone::new(3);
        let ctx = clone.ctx();
        let mut state = BalloonedCopyClone::state();
        // One event a read: the fault is read ahead of the event queued behind it.
        state.read_batch = 1;
        let balloon = clone.inflate_page_zero(&uffd);

        // A vCPU touches page 2 and sleeps in the kernel until the fault is resolved.
        let addr = clone.page(2);
        let vcpu = FaultingReader::spawn(addr);
        vcpu.wait_until_asleep();

        let outcome = drain_events(&uffd, &ctx, &mut state).expect(
            "a demand COPY refused with a zero-progress EAGAIN must not fail the handler: \
             the fail-closed path kills the clone's VMM",
        );
        assert_eq!(outcome, DrainOutcome::QueueDrained);
        assert_eq!(state.fault_count, 1);
        assert_eq!(
            state
                .parked_faults
                .by_page
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![addr],
            "the refused fault must stay parked; dropping it leaves its vCPU asleep for good"
        );
        assert!(
            vcpu.done.try_recv().is_err(),
            "nothing has resolved the fault yet, so the vCPU must still be asleep"
        );

        // That drain also read the REMOVE, so the thread inside madvise can run again and
        // lower mmap_changing. Retry the way the handler does until one goes through. The
        // deadline here is shorter than the handler's own, so a fault that stays refused
        // fails with this message and not with the handler's error.
        let deadline = std::time::Instant::now() + MAX_PARKED_WAIT / 2;
        while !state.parked_faults.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the parked COPY never resolved after the REMOVE event was read"
            );
            assert!(
                retry_parked_faults(&ctx, &uffd, &mut state).expect("retrying the parked COPY"),
                "the clone is alive; a retry must not report it gone"
            );
            std::thread::sleep(PARKED_RETRY_DELAY);
        }

        let (got, _) = vcpu.finish("the vCPU is still asleep after its parked fault resolved");
        assert_eq!(got, 3, "the fault must be served the snapshot's page 2");
        assert_eq!(balloon.join().expect("balloon thread"), 0, "madvise");
        clone.unmap();
    }

    /// The wait of a parked fault is bounded, for a COPY as for a CONTINUE. While the REMOVE
    /// event stays unread every retry is refused; a fault still refused MAX_PARKED_WAIT
    /// after it was parked fails the handler, and the fail-closed path kills the VMM rather
    /// than leave a vCPU asleep for good.
    #[test]
    fn a_parked_copy_still_refused_at_the_deadline_fails_the_handler() {
        let (clone, uffd) = BalloonedCopyClone::new(3);
        let ctx = clone.ctx();
        let mut state = BalloonedCopyClone::state();
        // Queued and deliberately left unread until the end of the test.
        let balloon = clone.inflate_page_zero(&uffd);

        let page = clone.page(2);
        state
            .parked_faults
            .park(page, 2 * BalloonedCopyClone::PAGE, false, None);
        assert!(
            retry_parked_faults(&ctx, &uffd, &mut state)
                .expect("a refusal inside the wait is not a failure"),
            "the clone is alive; a retry must not report it gone"
        );
        assert_eq!(
            state.parked_faults.by_page.len(),
            1,
            "refused inside the wait: the fault stays parked"
        );

        // The same refusal once the fault has been parked for the whole wait.
        state
            .parked_faults
            .by_page
            .get_mut(&page)
            .expect("the fault is parked")
            .parked_at = std::time::Instant::now()
            .checked_sub(MAX_PARKED_WAIT)
            .expect("the monotonic clock is older than the wait");
        let error = retry_parked_faults(&ctx, &uffd, &mut state)
            .expect_err("a COPY still refused at the deadline must fail the handler");
        let message = format!("{error:#}");
        assert!(
            message.contains("UFFDIO_COPY") && message.contains(&format!("0x{page:x}")),
            "the error must name the ioctl and the fault: {message}"
        );

        // Let madvise return.
        let event = uffd.read_event().expect("reading the REMOVE event");
        assert!(
            matches!(event, Some(Event::Remove { .. })),
            "expected the queued REMOVE, got {event:?}"
        );
        assert_eq!(balloon.join().expect("balloon thread"), 0, "madvise");
        clone.unmap();
    }

    /// The bound counts from the later of the park and the last REMOVE event read, decided
    /// on the clock rather than on a schedule. The REMOVE stays unread, so every retry is
    /// refused. A fault parked longer than MAX_PARKED_WAIT ago, with a REMOVE read since,
    /// must stay parked; once MAX_PARKED_WAIT passes with no REMOVE read, it fails the
    /// handler. Counted from the park alone, the first retry fails.
    #[test]
    fn a_parked_copy_refused_past_the_deadline_stays_parked_while_remove_events_are_read() {
        let (clone, uffd) = BalloonedCopyClone::new(3);
        let ctx = clone.ctx();
        let mut state = BalloonedCopyClone::state();
        // Queued and deliberately left unread until the end of the test.
        let balloon = clone.inflate_page_zero(&uffd);

        let page = clone.page(2);
        state
            .parked_faults
            .park(page, 2 * BalloonedCopyClone::PAGE, false, None);
        state
            .parked_faults
            .by_page
            .get_mut(&page)
            .expect("the fault is parked")
            .parked_at = std::time::Instant::now()
            .checked_sub(MAX_PARKED_WAIT * 2)
            .expect("the monotonic clock is older than twice the wait");
        state.parked_faults.a_remove_was_read();
        assert!(
            retry_parked_faults(&ctx, &uffd, &mut state).expect(
                "a fault refused past the deadline from its park, with a REMOVE read since, \
                 must not fail the handler"
            ),
            "the clone is alive; a retry must not report it gone"
        );
        assert_eq!(
            state.parked_faults.by_page.len(),
            1,
            "still refused: the fault stays parked"
        );

        // The same refusal once MAX_PARKED_WAIT has passed since that REMOVE was read.
        state.parked_faults.last_remove_read =
            std::time::Instant::now().checked_sub(MAX_PARKED_WAIT);
        let error = retry_parked_faults(&ctx, &uffd, &mut state)
            .expect_err("a COPY refused for the wait with no REMOVE read must fail the handler");
        let message = format!("{error:#}");
        assert!(
            message.contains("with no REMOVE event read for"),
            "the error must give the time without a REMOVE read: {message}"
        );

        // Let madvise return.
        let event = uffd.read_event().expect("reading the REMOVE event");
        assert!(
            matches!(event, Some(Event::Remove { .. })),
            "expected the queued REMOVE, got {event:?}"
        );
        assert_eq!(balloon.join().expect("balloon thread"), 0, "madvise");
        clone.unmap();
    }

    /// The CPUs this process may run on.
    fn allowed_cpus() -> Vec<usize> {
        // SAFETY: a zeroed cpu_set_t is a valid empty set, filled in by the kernel.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        // SAFETY: the size passed is the size of `set`.
        let rc =
            unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) };
        assert_eq!(
            rc,
            0,
            "sched_getaffinity: {}",
            std::io::Error::last_os_error()
        );
        (0..libc::CPU_SETSIZE as usize)
            // SAFETY: `cpu` is below CPU_SETSIZE.
            .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &set) })
            .collect()
    }

    /// Two different CPUs this process may run on, for a test whose claim holds only while
    /// the balloon and the handler run at the same time.
    fn two_cpus() -> (usize, usize) {
        let cpus = allowed_cpus();
        assert!(
            cpus.len() >= 2,
            "this test needs two CPUs to put the handler and the balloon on; allowed: {cpus:?}"
        );
        let busy = cpu_busy_over(Duration::from_millis(50));
        let pair = idle_pair(&cpus, &busy, std::process::id() as usize);
        eprintln!("pinned to CPUs {pair:?} of {} allowed", cpus.len());
        pair
    }

    /// One of the least busy allowed CPUs, for a test that puts the handler and the balloon
    /// on the same CPU: it needs only one, so it still runs with a single CPU allowed.
    fn one_cpu() -> usize {
        let cpus = allowed_cpus();
        let busy = cpu_busy_over(Duration::from_millis(50));
        let cpu = idle_one(&cpus, &busy, std::process::id() as usize);
        eprintln!("pinned to CPU {cpu} of {} allowed", cpus.len());
        cpu
    }

    /// Ticks each CPU spent busy (not idle, not waiting on I/O) over `window`, from
    /// /proc/stat. A CPU missing from the file reads as busy.
    fn cpu_busy_over(window: Duration) -> std::collections::HashMap<usize, u64> {
        fn sample() -> std::collections::HashMap<usize, u64> {
            let stat = std::fs::read_to_string("/proc/stat").unwrap_or_default();
            stat.lines()
                .filter_map(|line| {
                    let mut fields = line.split_whitespace();
                    let cpu = fields.next()?.strip_prefix("cpu")?.parse().ok()?;
                    let ticks: Vec<u64> = fields.filter_map(|f| f.parse().ok()).collect();
                    let total: u64 = ticks.iter().sum();
                    let idle =
                        ticks.get(3).copied().unwrap_or(0) + ticks.get(4).copied().unwrap_or(0);
                    Some((cpu, total - idle))
                })
                .collect()
        }
        let before = sample();
        std::thread::sleep(window);
        let after = sample();
        after
            .into_iter()
            .map(|(cpu, busy)| {
                (
                    cpu,
                    busy.saturating_sub(before.get(&cpu).copied().unwrap_or(0)),
                )
            })
            .collect()
    }

    /// Two of `cpus` for a test to pin its handler and balloon to: two of the least busy,
    /// picked by `spread` among those, so the tests of one suite that pin at the same moment
    /// do not all land on the same pair.
    ///
    /// The first two CPUs were always the pair once (#1035, #1092). A pinned thread cannot
    /// move away from other work on its CPU, so every pinned test of a parallel suite, and
    /// whatever else the host ran there, shared CPUs 0 and 1, and one fault in 200 waited out
    /// that work: hundreds of milliseconds against a median of under one.
    fn idle_one(
        cpus: &[usize],
        busy: &std::collections::HashMap<usize, u64>,
        spread: usize,
    ) -> usize {
        let mut ranked: Vec<usize> = cpus.to_vec();
        ranked.sort_by_key(|cpu| (busy.get(cpu).copied().unwrap_or(u64::MAX), *cpu));
        let least = busy.get(&ranked[0]).copied().unwrap_or(u64::MAX);
        let idle = ranked
            .iter()
            .take_while(|cpu| busy.get(cpu).copied().unwrap_or(u64::MAX) <= least.saturating_add(1))
            .count()
            .max(1);
        ranked[spread % idle]
    }

    fn idle_pair(
        cpus: &[usize],
        busy: &std::collections::HashMap<usize, u64>,
        spread: usize,
    ) -> (usize, usize) {
        let mut ranked: Vec<usize> = cpus.to_vec();
        ranked.sort_by_key(|cpu| (busy.get(cpu).copied().unwrap_or(u64::MAX), *cpu));
        let least = busy.get(&ranked[0]).copied().unwrap_or(u64::MAX);
        // Every CPU within one tick of the least busy is as good a choice as any other.
        let idle = ranked
            .iter()
            .take_while(|cpu| busy.get(cpu).copied().unwrap_or(u64::MAX) <= least.saturating_add(1))
            .count()
            .max(2);
        let first = spread % idle;
        (ranked[first], ranked[(first + 1) % idle])
    }

    /// The pinned pair is two of the least busy CPUs, never one that is busy while an idle one
    /// is left, and different tests pick different pairs among equally idle CPUs (#1092).
    #[test]
    fn balloon_tests_pin_to_idle_cpus_and_spread_out() {
        let cpus = [0, 1, 2, 3, 4, 5];
        let busy: std::collections::HashMap<usize, u64> =
            [(0, 5), (1, 5), (2, 0), (3, 0), (4, 1), (5, 0)].into();
        let mut seen = std::collections::BTreeSet::new();
        for spread in 0..6 {
            let (a, b) = idle_pair(&cpus, &busy, spread);
            assert_ne!(a, b);
            for cpu in [a, b] {
                assert!(
                    ![0, 1].contains(&cpu),
                    "spread {spread} pinned to busy CPU {cpu}"
                );
            }
            seen.insert((a, b));
        }
        assert!(seen.len() > 1, "every test got the same pair: {seen:?}");
        // With only two CPUs allowed, those two.
        let (a, b) = idle_pair(&[7, 9], &busy, 3);
        assert_eq!([a.min(b), a.max(b)], [7, 9]);
        // The test that pins both threads to one CPU needs only one: with a single CPU
        // allowed it takes that one, where two_cpus() panicked before the test ran.
        assert_eq!(idle_one(&[7], &busy, 3), 7);
        assert!(![0, 1].contains(&idle_one(&cpus, &busy, 4)), "a busy CPU");
        let test = include_str!("server.rs");
        let test = &test[test
            .find(concat!(
                "async fn a_fault_parked_behind_a_balloon_on_its_own_cpu_",
                "waits_for_the_balloon"
            ))
            .unwrap()..];
        assert!(
            test[..test.find("PinnedThread::to(").unwrap()].contains("one_cpu()"),
            "the same-CPU balloon test asks for two CPUs"
        );
    }

    /// The calling thread pinned to one CPU until dropped, when its old affinity comes back.
    struct PinnedThread {
        old: libc::cpu_set_t,
    }

    impl PinnedThread {
        fn to(cpu: usize) -> Self {
            let size = std::mem::size_of::<libc::cpu_set_t>();
            // SAFETY: zeroed cpu_set_t values are valid empty sets; `cpu` is one this process
            // may run on, so below CPU_SETSIZE; the sizes passed are the sets' own.
            unsafe {
                let mut old: libc::cpu_set_t = std::mem::zeroed();
                assert_eq!(
                    libc::sched_getaffinity(0, size, &mut old),
                    0,
                    "sched_getaffinity"
                );
                let mut one: libc::cpu_set_t = std::mem::zeroed();
                libc::CPU_SET(cpu, &mut one);
                assert_eq!(
                    libc::sched_setaffinity(0, size, &one),
                    0,
                    "pinning to CPU {cpu}: {}",
                    std::io::Error::last_os_error()
                );
                Self { old }
            }
        }
    }

    impl Drop for PinnedThread {
        fn drop(&mut self) {
            // SAFETY: restoring the mask this thread had, with its own size.
            unsafe {
                libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &self.old)
            };
        }
    }

    /// See [`BalloonedCopyClone::inflate_until_stopped`].
    struct BalloonStream {
        stop: Arc<std::sync::atomic::AtomicBool>,
        thread: std::thread::JoinHandle<u64>,
    }

    impl BalloonStream {
        /// Stop inflating and return how many `madvise` calls were made. The thread is asleep
        /// inside one until its REMOVE event is read, so keep reading events, through the
        /// production drain, until it has returned.
        fn stop(self, uffd: &Uffd, ctx: &VmContext<'_>, state: &mut VmState) -> u64 {
            self.stop.store(true, Ordering::Relaxed);
            while !self.thread.is_finished() {
                drain_events(uffd, ctx, state).expect("reading the balloon's last events");
                std::thread::sleep(Duration::from_millis(1));
            }
            self.thread.join().expect("balloon thread")
        }
    }

    /// After a measured phase. With the balloon stopped nothing refuses a COPY any more, so
    /// serve whatever is still queued or parked until `guest_is_done`. A stream test does this
    /// BEFORE it asserts, so a failure cannot leave a thread asleep in the kernel.
    fn serve_until(
        uffd: &Uffd,
        ctx: &VmContext<'_>,
        state: &mut VmState,
        guest_is_done: impl Fn() -> bool,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !(guest_is_done() && state.parked_faults.is_empty()) {
            assert!(
                std::time::Instant::now() < deadline,
                "guest threads are still blocked 10 s after the balloon stopped"
            );
            drain_events(uffd, ctx, state).expect("serving after the balloon stopped");
            // A fault that outlived the handler's bound makes this an error for as long as
            // it is still refused. Keep going: with the balloon stopped it will not be.
            let _ = retry_parked_faults(ctx, uffd, state);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The pause between two rounds of retrying parked faults is a yield, not a sleep, for
    /// PARKED_RETRY_BURST after a fault is parked and after every REMOVE event that is read.
    /// It is bounded, so a flag that stays up costs a sleeping retry loop and not a spinning
    /// one.
    #[test]
    fn parked_faults_are_retried_without_sleeping_while_the_flag_is_about_to_drop() {
        let mut parked = ParkedFaults::default();
        assert_eq!(
            parked.retry_pause(),
            ParkedRetryPause::Sleep,
            "nothing says the flag is about to drop"
        );

        parked.park(0x1000, 0, false, None);
        assert_eq!(
            parked.retry_pause(),
            ParkedRetryPause::Yield,
            "a fault was refused just now, so the flag is up and its drop is what frees it"
        );

        let read_at = std::time::Instant::now();
        parked.retry_without_sleeping_from(read_at);
        assert_eq!(
            parked.retry_pause_at(read_at + PARKED_RETRY_BURST / 2),
            ParkedRetryPause::Yield
        );
        assert_eq!(
            parked.retry_pause_at(read_at + PARKED_RETRY_BURST),
            ParkedRetryPause::Sleep,
            "the burst is bounded"
        );
        parked.retry_without_sleeping_from(read_at + PARKED_RETRY_BURST);
        assert_eq!(
            parked.retry_pause_at(read_at + PARKED_RETRY_BURST),
            ParkedRetryPause::Yield,
            "every REMOVE that is read starts the burst again"
        );
    }

    /// Issue #961, the wait. Reading a REMOVE event does not lower `mmap_changing`: the
    /// thread inside `madvise` does, when it next runs, and nothing signals that. While a
    /// balloon inflates, the next REMOVE has raised the flag again within microseconds. A
    /// loop that retries a parked fault only right after a drain, and then sleeps, retries
    /// while the flag is up nearly every time, and the fault stays parked until a retry
    /// gets lucky or the handler's bound kills the VMM.
    ///
    /// Drives the production `replay_working_set` against a real userfaultfd while a thread
    /// issues back-to-back single-page `madvise` calls. Each round's fault is read ahead of
    /// the queued REMOVE, so it is always parked. Every one must resolve far inside the
    /// bound, and replay must not fail. Five rounds, because one proves little: with the
    /// sleeping cadence a single parked fault waited 0.8 to 1.8 s in five of eight runs on a
    /// 6.16 host, and got through at once in two.
    ///
    /// The handler and the balloon are pinned to two different CPUs. A retry gets through
    /// only while it runs at the same time as the balloon's thread, between that thread
    /// lowering the flag and raising it again, so the bound below holds only when the two
    /// can run at once. Left to the scheduler, they sometimes shared a CPU and the fault
    /// waited out MAX_PARKED_WAIT; that case is
    /// `a_fault_parked_behind_a_balloon_on_its_own_cpu_waits_for_the_balloon_without_failing`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fault_parked_during_replay_resolves_while_the_balloon_keeps_inflating() {
        const PAGE: usize = BalloonedCopyClone::PAGE;
        const ROUNDS: usize = 5;
        let (handler_cpu, balloon_cpu) = two_cpus();
        let _pinned = PinnedThread::to(handler_cpu);
        let (clone, uffd) = BalloonedCopyClone::new(64);
        let ctx = clone.ctx();
        let mut state = BalloonedCopyClone::state();
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        // Something for replay to populate once the parked fault is out of its way.
        let mut recorded = PageSet::empty(clone.mem_size as u64);
        recorded.insert_range((48 * PAGE) as u64, (8 * PAGE) as u64);

        let balloon = clone.inflate_until_stopped(16, balloon_cpu, None);
        let mut rounds = Vec::new();
        for round in 0..ROUNDS {
            // Nothing reads events between two replays, so by now the balloon is asleep
            // inside a `madvise`, with its REMOVE queued and the flag up.
            wait_for_uffd_event(async_uffd.get_ref(), "a REMOVE event");
            let vcpu = FaultingReader::spawn(clone.page(40 + round));
            vcpu.wait_until_asleep();
            let replayed = replay_working_set(
                &ctx,
                &async_uffd,
                std::sync::Arc::new(recorded.by_first_touch()),
                &mut state,
            )
            .await;
            let failed = replayed.is_err();
            rounds.push((vcpu, replayed));
            if failed {
                break;
            }
        }

        let madvise_calls = balloon.stop(async_uffd.get_ref(), &ctx, &mut state);
        serve_until(async_uffd.get_ref(), &ctx, &mut state, || {
            rounds.iter().all(|(vcpu, _)| vcpu.thread.is_finished())
        });
        let rounds: Vec<_> = rounds
            .into_iter()
            .map(|(vcpu, replayed)| {
                let (got, blocked) =
                    vcpu.finish("the vCPU is still asleep after the balloon stopped");
                (got, blocked, replayed)
            })
            .collect();
        println!(
            "replay under a REMOVE stream, {madvise_calls} madvise calls; each round's fault \
             was blocked for: {:?}",
            rounds
                .iter()
                .map(|(_, blocked, _)| *blocked)
                .collect::<Vec<_>>()
        );

        for (round, (got, blocked, replayed)) in rounds.iter().enumerate() {
            assert!(
                matches!(replayed, Ok(Replay::Finished { .. })),
                "round {round}: replay must not fail the handler while a fault is parked \
                 behind a balloon that keeps inflating, because the fail-closed path kills \
                 the clone's VMM: {replayed:?}"
            );
            assert!(
                *blocked < MAX_PARKED_WAIT / 8,
                "round {round}: the parked fault was blocked for {blocked:?}; it has to \
                 resolve far inside the {MAX_PARKED_WAIT:?} bound"
            );
            assert_eq!(
                *got as usize,
                41 + round,
                "round {round}: the fault must be served its own snapshot page"
            );
        }
        assert_eq!(rounds.len(), ROUNDS);
        clone.unmap();
    }

    /// The same traffic against the production `serve_faults` loop, which is where a clone
    /// spends its life: two hundred faults, one after another, while the balloon keeps
    /// inflating. The flag is up whenever one of them is read, so each is refused at first.
    /// None may wait anywhere near the bound, and the loop must not fail. Two hundred,
    /// because the damage was in the tail: with the old cadence the slowest of thirty such
    /// faults waited 210 to 551 ms across seven runs, against a median of 1 to 25 ms. The
    /// handler and the balloon are pinned to two different CPUs, for the reason given on
    /// `a_fault_parked_during_replay_resolves_while_the_balloon_keeps_inflating`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn faults_served_while_the_balloon_keeps_inflating_resolve_far_inside_the_bound() {
        const FAULTS: usize = 200;
        let (handler_cpu, balloon_cpu) = two_cpus();
        let _pinned = PinnedThread::to(handler_cpu);
        let (clone, uffd) = BalloonedCopyClone::new(256);
        let ctx = clone.ctx();
        let mut state = BalloonedCopyClone::state();
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        // serve_faults ends when its peer does. Pin this process, which outlives the test.
        let peer = PeerVmm::from_pid(std::process::id()).expect("pinning this process");
        let async_peer_pidfd =
            register_peer_pidfd(&peer.pidfd).expect("registering the peer pidfd");

        let balloon = clone.inflate_until_stopped(16, balloon_cpu, None);
        wait_for_uffd_event(async_uffd.get_ref(), "the balloon's first REMOVE event");
        let pages: Vec<usize> = (32..32 + FAULTS).map(|index| clone.page(index)).collect();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let vcpu = std::thread::spawn(move || {
            let blocked: Vec<Duration> = pages
                .iter()
                .map(|&addr| {
                    let started = std::time::Instant::now();
                    // SAFETY: `addr` is inside a mapping that outlives this thread.
                    unsafe { std::ptr::read_volatile(addr as *const u8) };
                    started.elapsed()
                })
                .collect();
            done_tx.send(()).ok();
            blocked
        });

        // serve_faults returns only when its peer exits or serving fails, and the peer is
        // this process, so any return before the vCPU is through is a failure.
        let ended_early = tokio::select! {
            ended = serve_faults(&ctx, &async_uffd, &async_peer_pidfd, peer.pid, &mut state) => {
                Some(ended)
            }
            _ = done_rx => None,
        };

        let madvise_calls = balloon.stop(async_uffd.get_ref(), &ctx, &mut state);
        serve_until(async_uffd.get_ref(), &ctx, &mut state, || {
            vcpu.is_finished()
        });
        let mut blocked = vcpu.join().expect("vCPU thread");
        blocked.sort();
        let (median, longest) = (blocked[blocked.len() / 2], blocked[blocked.len() - 1]);
        println!(
            "serving under a REMOVE stream: {} faults blocked for a median of {median:?} and \
             at most {longest:?} across {madvise_calls} madvise calls; ended early: \
             {ended_early:?}",
            blocked.len()
        );

        assert!(
            ended_early.is_none(),
            "serve_faults must keep serving while a balloon keeps inflating, because its \
             failure kills the clone's VMM: {ended_early:?}"
        );
        assert!(
            longest < MAX_PARKED_WAIT / 8,
            "a fault was blocked for {longest:?} (median {median:?}) across {madvise_calls} \
             madvise calls; every fault has to resolve far inside the {MAX_PARKED_WAIT:?} bound"
        );
        clone.unmap();
    }

    /// #2489. The same traffic against `serve_faults`, with a handler that takes 10 us after
    /// each read before it goes on. The thread inside `madvise` lowers the flag about 1 us
    /// after the read that wakes it and raises it again under 2 us after it, so a handler that
    /// retries only once the batch has been handled always retries with the flag up, and the
    /// two stay in step: in an unoptimised build, which took 3.1 us, faults stayed parked for
    /// 5 to 38 s while the balloon ran. A parked fault has to resolve far inside the bound
    /// however long the handler takes after a read. The handler and the balloon are pinned to
    /// two different CPUs, as in the tests above.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_parked_fault_resolves_behind_an_inflating_balloon_however_slow_the_handler() {
        const FAULTS: usize = 20;
        let (handler_cpu, balloon_cpu) = two_cpus();
        let _pinned = PinnedThread::to(handler_cpu);
        let _slow = slow_handler::by(Duration::from_micros(10));
        let (clone, uffd) = BalloonedCopyClone::new(64);
        let ctx = clone.ctx();
        let mut state = BalloonedCopyClone::state();
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        // serve_faults ends when its peer does. Pin this process, which outlives the test.
        let peer = PeerVmm::from_pid(std::process::id()).expect("pinning this process");
        let async_peer_pidfd =
            register_peer_pidfd(&peer.pidfd).expect("registering the peer pidfd");

        let balloon = clone.inflate_until_stopped(16, balloon_cpu, None);
        wait_for_uffd_event(async_uffd.get_ref(), "the balloon's first REMOVE event");
        let pages: Vec<usize> = (32..32 + FAULTS).map(|index| clone.page(index)).collect();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let vcpu = std::thread::spawn(move || {
            let blocked: Vec<Duration> = pages
                .iter()
                .map(|&addr| {
                    let started = std::time::Instant::now();
                    // SAFETY: `addr` is inside a mapping that outlives this thread.
                    unsafe { std::ptr::read_volatile(addr as *const u8) };
                    started.elapsed()
                })
                .collect();
            done_tx.send(()).ok();
            blocked
        });

        // A handler in step with the balloon leaves a fault parked for seconds. Stop serving
        // under the balloon after 5 s, so the assertion below reports it rather than the
        // test running until something shifts the step.
        let ended_early = tokio::select! {
            ended = serve_faults(&ctx, &async_uffd, &async_peer_pidfd, peer.pid, &mut state) => {
                Some(ended)
            }
            _ = done_rx => None,
            _ = tokio::time::sleep(Duration::from_secs(5)) => None,
        };

        let madvise_calls = balloon.stop(async_uffd.get_ref(), &ctx, &mut state);
        serve_until(async_uffd.get_ref(), &ctx, &mut state, || {
            vcpu.is_finished()
        });
        let mut blocked = vcpu.join().expect("vCPU thread");
        blocked.sort();
        let (median, longest) = (blocked[blocked.len() / 2], blocked[blocked.len() - 1]);
        println!(
            "serving under a REMOVE stream with a slow handler: {} faults blocked for a median \
             of {median:?} and at most {longest:?} across {madvise_calls} madvise calls; ended \
             early: {ended_early:?}",
            blocked.len()
        );

        assert!(
            ended_early.is_none(),
            "serve_faults must keep serving while a balloon keeps inflating: {ended_early:?}"
        );
        assert!(
            longest < MAX_PARKED_WAIT / 8,
            "a fault was blocked for {longest:?} (median {median:?}) across {madvise_calls} \
             madvise calls with a handler slower after a read than the balloon's window"
        );
        clone.unmap();
    }

    /// A balloon whose thread shares the handler's CPU. Reading a REMOVE wakes the thread
    /// inside `madvise`, and on one CPU it runs only while the handler is off it: it lowers
    /// the flag, returns, and raises the flag again for its next call before the handler runs
    /// again, so no retry can get through until the balloon pauses. Each REMOVE read still
    /// lowers the flag, so the fault is waiting on a balloon that is making progress, not on
    /// a flag that stays up, and MAX_PARKED_WAIT must not kill the clone for it. The handler
    /// counted that bound from the park and failed `serve_faults` at 2 s, every run.
    ///
    /// The balloon inflates for longer than the bound and then stops. The fault must then be
    /// served, and `serve_faults` must still be running. Whether the fault is still refused
    /// when the bound passes is up to the scheduler, so this test can pass with the bound
    /// counted from the park; the decision itself is pinned on the clock by
    /// `a_parked_copy_refused_past_the_deadline_stays_parked_while_remove_events_are_read`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fault_parked_behind_a_balloon_on_its_own_cpu_waits_for_the_balloon_without_failing()
    {
        let cpu = one_cpu();
        let _pinned = PinnedThread::to(cpu);
        let (clone, uffd) = BalloonedCopyClone::new(64);
        let ctx = clone.ctx();
        let mut state = BalloonedCopyClone::state();
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        // serve_faults ends when its peer does. Pin this process, which outlives the test.
        let peer = PeerVmm::from_pid(std::process::id()).expect("pinning this process");
        let async_peer_pidfd =
            register_peer_pidfd(&peer.pidfd).expect("registering the peer pidfd");

        let inflating = MAX_PARKED_WAIT + Duration::from_millis(500);
        let balloon =
            clone.inflate_until_stopped(16, cpu, Some(std::time::Instant::now() + inflating));
        // The balloon is asleep inside a `madvise` with its REMOVE queued and the flag up, so
        // the fault below is read ahead of the REMOVE and refused.
        wait_for_uffd_event(async_uffd.get_ref(), "the balloon's first REMOVE event");
        let addr = clone.page(40);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let vcpu = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            // SAFETY: `addr` is inside a mapping that outlives this thread.
            let got = unsafe { std::ptr::read_volatile(addr as *const u8) };
            let blocked = started.elapsed();
            done_tx.send(()).ok();
            (got, blocked)
        });

        // serve_faults returns only when its peer exits or serving fails, and the peer is
        // this process, so any return before the vCPU is through is a failure.
        let ended_early = tokio::select! {
            ended = serve_faults(&ctx, &async_uffd, &async_peer_pidfd, peer.pid, &mut state) => {
                Some(ended)
            }
            _ = done_rx => None,
        };

        let madvise_calls = balloon.stop(async_uffd.get_ref(), &ctx, &mut state);
        serve_until(async_uffd.get_ref(), &ctx, &mut state, || {
            vcpu.is_finished()
        });
        let (got, blocked) = vcpu.join().expect("vCPU thread");
        println!(
            "a balloon on the handler's CPU, {madvise_calls} madvise calls over {inflating:?}; \
             the parked fault was blocked for {blocked:?}; ended early: {ended_early:?}"
        );

        assert!(
            ended_early.is_none(),
            "serve_faults must not fail a fault parked behind a balloon whose REMOVE events \
             keep being read, because its failure kills the clone's VMM: {ended_early:?}"
        );
        assert_eq!(got, 41, "the fault must be served its own snapshot page");
        clone.unmap();
    }

    #[test]
    fn replay_yields_once_per_batch_of_small_runs() {
        let mut pacer = ReplayPacer::default();
        let mut batches = Vec::new();
        for _ in 0..3 {
            let mut populates = 1;
            while !pacer.populated(4096) {
                populates += 1;
            }
            batches.push(populates);
        }
        assert_eq!(
            batches,
            [32, 32, 32],
            "32 small populate calls to a yield, batch after batch"
        );
    }

    #[test]
    fn replay_yields_after_every_chunk_of_bytes() {
        let mut pacer = ReplayPacer::default();
        assert!(
            pacer.populated(prefetch::CHUNK_BYTES),
            "a full chunk is a batch"
        );
        let half = prefetch::CHUNK_BYTES / 2;
        for _ in 0..3 {
            assert!(!pacer.populated(half));
            assert!(
                pacer.populated(half),
                "two half chunks are a batch, batch after batch"
            );
        }
    }

    #[test]
    fn replay_counts_a_refused_populate_towards_the_batch() {
        let mut pacer = ReplayPacer::default();
        let yields = (0..ReplayPacer::MAX_POPULATES)
            .filter(|_| pacer.populated(0))
            .count();
        assert_eq!(
            yields, 1,
            "a run of refused segments still yields once per batch"
        );
    }

    /// The replay loop drains before every populate call (through [`drain_if_readable`], whose
    /// poll is what finds an empty queue) and yields only when the pacer ends a batch. A loop
    /// that made the drain conditional would let a fault wait behind a whole batch, and one
    /// that yielded after every populate call again would pass every behavioural test while
    /// replay time followed the run count.
    #[test]
    fn replay_loop_drains_before_every_populate_and_yields_by_batch() {
        let source = include_str!("server.rs");
        let start = source
            .find("async fn replay_segments")
            .expect("replay_segments was renamed without updating this test");
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").expect("replay_segments ends")];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("the replay loop lost `{needle}`"))
        };
        let count = |needle: &str| body.matches(needle).count();

        assert!(
            at("let mut pacer = ReplayPacer::default();") < at("'segments: for segment"),
            "one pacer for the whole replay: a pacer per segment never ends a batch of small runs"
        );
        let chunk = at("'chunk: while done < segment.len {");
        let drain = at("drain_if_readable(");
        let populate = at("prefetch::populate_chunk_counted(");
        assert!(
            chunk < drain && drain < populate,
            "every populate call follows a drain"
        );
        assert_eq!(count("drain_if_readable("), 1);
        assert_eq!(
            count("drain_events("),
            0,
            "the replay loop drains through drain_if_readable"
        );
        assert!(
            !body[chunk..drain].contains("if "),
            "nothing may gate the drain"
        );
        // The zero-byte gate appears twice: after a refused populate, and after a step over a
        // run that is given back or a hole.
        let gates = [
            ("if pacer.populated(progress) {", 1),
            ("if pacer.populated(0) {", 2),
        ];
        let mut gated = 0;
        for (gate, times) in gates {
            assert_eq!(count(gate), times, "`{gate}` appears {times} time(s)");
            for (found, _) in body.match_indices(gate) {
                let after = &body[found..];
                let to_yield = &after[..after.find("yield_now()").expect("a gated yield")];
                assert!(
                    !to_yield.contains('}'),
                    "the yield after `{gate}` sits inside that branch"
                );
                gated += 1;
            }
        }
        assert_eq!(
            count("yield_now()"),
            gated + 1,
            "one yield per ended batch in each populate arm and after a step over, and the one \
             that waits out a busy queue; any other yield runs after every populate call"
        );
    }

    // =========================================================================
    // Write tracking (`snapshot create`'s probe).
    // =========================================================================

    /// The `VmFlags` of the mapping that holds `addr`, from `/proc/self/smaps`.
    fn vm_flags_at(addr: usize) -> String {
        let smaps = std::fs::read_to_string("/proc/self/smaps").expect("reading smaps");
        let mut inside = false;
        for line in smaps.lines() {
            if let Some((range, _)) = line.split_once(' ') {
                if let Some((start, end)) = range.split_once('-') {
                    if let (Ok(start), Ok(end)) = (
                        usize::from_str_radix(start, 16),
                        usize::from_str_radix(end, 16),
                    ) {
                        inside = (start..end).contains(&addr);
                        continue;
                    }
                }
            }
            if inside {
                if let Some(flags) = line.strip_prefix("VmFlags:") {
                    return flags.trim().to_string();
                }
            }
        }
        panic!("no mapping in smaps holds 0x{addr:x}");
    }

    impl FaultAroundClone {
        /// A COPY-mode clone of `region_pages` pages whose writes are tracked, as
        /// `snapshot create`'s probe's are, registered as its handler registers it.
        fn tracked(region_pages: usize) -> (Self, Uffd, Arc<WriteTracker>) {
            let (mut clone, uffd) = Self::new(0, 0, region_pages);
            let tracker = WriteTracker::new((clone.file_pages * Self::PAGE) as u64);
            match &mut clone.source {
                PageSource::Copy { track, .. } => *track = Some(tracker.clone()),
                PageSource::Minor { .. } => unreachable!(),
            }
            assert!(
                register_write_tracking(&uffd, &clone.mappings, &clone.source).unwrap(),
                "a tracked clone was not registered for write-protect faults"
            );
            (clone, uffd, tracker)
        }

        /// A vCPU writes `value` to `region_page` and sleeps in its fault (a missing page, or
        /// a write-protected one), the handler drains the userfaultfd once, and the write
        /// returns.
        fn write(&self, uffd: &Uffd, state: &mut VmState, region_page: usize, value: u8) {
            let vcpu = FaultingWriter::spawn(self.region_addr(region_page), value);
            vcpu.wait_until_asleep();
            let outcome = drain_events(uffd, &self.ctx(), state).expect("serving the fault");
            assert_eq!(outcome, DrainOutcome::QueueDrained);
            vcpu.finish("the vCPU is still asleep after its write fault was served");
        }
    }

    /// The probe's server records exactly the pages its clone writes: a page written first
    /// (a missing fault with the write flag) and a page read and then written (a write-protect
    /// fault on the read-only copy the read installed), and not a page only read or one never
    /// touched. Every write lands, and every read sees the snapshot's bytes.
    #[test]
    fn a_tracked_clone_records_the_pages_it_writes_and_no_page_it_only_reads() {
        let (clone, uffd, tracker) = FaultAroundClone::tracked(4);
        let mut state = clone.state();
        let page = FaultAroundClone::PAGE as u64;

        assert_eq!(
            clone.touch(&uffd, &mut state, 0),
            1,
            "page 0 holds the file's page 0"
        );
        clone.write(&uffd, &mut state, 1, 0xa1);
        assert_eq!(clone.touch(&uffd, &mut state, 3), 4);
        clone.write(&uffd, &mut state, 3, 0xa3);

        // SAFETY: pages of this test's own mapping, all present now.
        let read = |region_page| unsafe {
            std::ptr::read_volatile(clone.region_addr(region_page) as *const u8)
        };
        assert_eq!((read(0), read(1), read(3)), (1, 0xa1, 0xa3));
        assert_eq!(
            tracker.runs(),
            vec![(page, page), (3 * page, page)],
            "the tracked set is not the pages written"
        );
        assert_eq!(
            tracker.protect_faults(),
            1,
            "the read-then-write page reached the server once, as a write-protect fault"
        );
        assert_eq!(resident_pages(clone.region_addr(0), 4), vec![0, 1, 3]);
    }

    /// Write-protection is registered for the probe's clone only. A clone that is not tracked
    /// keeps the missing-only registration its VMM made, so its writes never fault on the
    /// server, which is what every serve and every other restore runs.
    #[test]
    fn only_a_tracked_clone_is_registered_for_write_protect_faults() {
        let (plain, plain_uffd) = FaultAroundClone::new(0, 0, 2);
        assert!(!register_write_tracking(&plain_uffd, &plain.mappings, &plain.source).unwrap());
        let flags = vm_flags_at(plain.region_addr(0));
        assert!(
            flags.split(' ').any(|flag| flag == "um"),
            "not registered: {flags}"
        );
        assert!(
            !flags.split(' ').any(|flag| flag == "uw"),
            "an untracked clone is write-protected: {flags}"
        );

        let (tracked, _uffd, _tracker) = FaultAroundClone::tracked(2);
        let flags = vm_flags_at(tracked.region_addr(0));
        assert!(
            flags.split(' ').any(|flag| flag == "uw"),
            "the tracked clone is not registered for write-protect faults: {flags}"
        );
    }

    // =========================================================================
    // Fault-around (`--uffd-fault-around`).
    // =========================================================================

    #[test]
    fn fault_around_accepts_zero_or_a_power_of_two_above_a_page_through_2_mib() {
        const PAGE: usize = 4096;
        assert_eq!(
            FaultAround::for_host_page(0, PAGE).unwrap(),
            FaultAround::OFF
        );
        for bytes in [8192u64, 65536, 2 * 1024 * 1024] {
            assert_eq!(
                FaultAround::for_host_page(bytes, PAGE).unwrap().bytes(),
                bytes as usize
            );
        }

        let refused = |bytes: u64, host_page: usize, why: &str| {
            let error = FaultAround::for_host_page(bytes, host_page)
                .err()
                .unwrap_or_else(|| panic!("{bytes} must be refused: {why}"));
            let error = format!("{error:#}");
            assert!(
                error.contains("--uffd-fault-around") && error.contains(&bytes.to_string()),
                "the refusal must name the option and the value, got: {error}"
            );
        };
        for bytes in [4097, 12288, 65535, 3 * 1024 * 1024] {
            refused(bytes, PAGE, "not a power of two");
        }
        refused(2048, PAGE, "below a 4 KiB host page");
        refused(4096, 65536, "below a 64 KiB host page");
        // One host page is the page a demand fault already serves: on, and doing nothing.
        refused(4096, PAGE, "equal to a 4 KiB host page");
        refused(65536, 65536, "equal to a 64 KiB host page");
        assert_eq!(
            FaultAround::for_host_page(131072, 65536).unwrap().bytes(),
            131072,
            "the first size above a 64 KiB host page"
        );
        refused(4 * 1024 * 1024, PAGE, "above 2 MiB");
        refused(u64::MAX, PAGE, "above 2 MiB");
    }

    #[test]
    fn fault_around_env_value_is_a_whole_number_of_bytes() {
        assert_eq!(FaultAround::parse("0").unwrap(), FaultAround::OFF);
        assert_eq!(FaultAround::parse("2097152").unwrap().bytes(), 2097152);
        assert_eq!(FaultAround::parse(" 2097152 ").unwrap().bytes(), 2097152);
        for raw in ["64K", "2M", "-1", "", "65536.0"] {
            assert!(FaultAround::parse(raw).is_err(), "{raw:?} must be refused");
        }
    }

    /// Minor mode has no populate step to extend, so the pairing is an error and not an
    /// option that silently does nothing. `UffdServer::new` is the one place every shape
    /// passes through, the serve CLI's and the implicit server's alike.
    #[tokio::test]
    async fn minor_mode_refuses_fault_around() {
        let nowhere = tempfile::tempdir().unwrap();
        let missing = nowhere.path().join("memory.bin");
        let serve = |backing: UffdBacking| {
            UffdServer::new(
                "fault-around".to_string(),
                &missing,
                &missing,
                &missing,
                SocketAt::Shared(nowhere.path()),
                ServeShape {
                    backing,
                    prefetch: Prefetch::Off,
                    record_window: Duration::ZERO,
                    fault_around: FaultAround::for_host_page(65536, 4096).unwrap(),
                    replay_threads: ReplayThreads::ONE,
                    replay_limit: ReplayLimit::NONE,
                    working_set_key: WorkingSetKey::UNKEYED,
                    nv2: false,
                    track_writes: None,
                },
            )
        };

        let refusal = serve(UffdBacking::Minor { hugepages: false })
            .await
            .err()
            .expect("minor mode with fault-around must be refused");
        let refusal = format!("{refusal:#}");
        assert!(
            refusal.contains("--uffd-fault-around 65536") && refusal.contains("minor"),
            "the refusal must name the option and the mode, got: {refusal}"
        );

        // Control: copy mode gets past that check and fails on the missing snapshot instead.
        let copy = serve(UffdBacking::Copy)
            .await
            .err()
            .expect("there is no snapshot to serve");
        assert!(
            !format!("{copy:#}").contains("fault-around"),
            "copy mode must accept fault-around, got: {copy:#}"
        );
    }

    fn fault_around_region(first_file_page: usize, pages: usize) -> GuestRegionUffdMapping {
        GuestRegionUffdMapping {
            base_host_virt_addr: 0x7f00_0000_0000,
            size: pages * 4096,
            offset: (first_file_page * 4096) as u64,
            page_size: 4096,
        }
    }

    /// The two pieces of the granule around `region_page`, each as (first region page, first
    /// file page, pages).
    fn granule_pieces(
        region: &GuestRegionUffdMapping,
        granule_pages: usize,
        region_page: usize,
    ) -> [Option<(usize, usize, usize)>; 2] {
        let base = region.base_host_virt_addr as usize;
        granule_segments(
            region,
            granule_pages * 4096,
            4096,
            base + region_page * 4096,
            region.offset as usize + region_page * 4096,
        )
        .map(|piece| {
            piece.map(|segment| {
                (
                    (segment.host_addr - base) / 4096,
                    segment.file_offset as usize / 4096,
                    segment.len / 4096,
                )
            })
        })
    }

    #[test]
    fn a_granule_is_the_pages_after_the_demanded_one_then_the_pages_before_it() {
        let region = fault_around_region(0, 16);
        assert_eq!(
            granule_pieces(&region, 4, 5),
            [Some((6, 6, 2)), Some((4, 4, 1))]
        );
        assert_eq!(
            granule_pieces(&region, 4, 4),
            [Some((5, 5, 3)), None],
            "the first page of a granule has nothing before it"
        );
        assert_eq!(
            granule_pieces(&region, 4, 7),
            [None, Some((4, 4, 3))],
            "the last page of a granule has nothing after it"
        );
    }

    /// The region maps file pages 2..10, so with 4-page granules it starts and ends in the
    /// middle of one. Granules are aligned in the file, which is why region page 0 (file page
    /// 2) shares a granule with region page 1 only.
    #[test]
    fn a_granule_is_clipped_to_the_region_that_took_the_fault() {
        let region = fault_around_region(2, 8);
        assert_eq!(
            granule_pieces(&region, 4, 0),
            [Some((1, 3, 1)), None],
            "file pages 0 and 1 belong to no page of this region"
        );
        assert_eq!(
            granule_pieces(&region, 4, 7),
            [None, Some((6, 8, 1))],
            "file pages 10 and 11 belong to no page of this region"
        );
    }

    #[test]
    fn fault_around_is_inert_for_a_clone_whose_own_page_is_already_that_large() {
        const GRANULE: usize = 2 * 1024 * 1024;
        let mmap = memmap2::MmapMut::map_anon(4096)
            .expect("mapping a snapshot")
            .make_read_only()
            .expect("sealing the snapshot");
        let source = PageSource::Copy {
            mmap: Arc::new(mmap),
            fault_around: GRANULE,
            replay: ReplayPoolSlot::new(1),
            faults: FaultPoolSlot::default(),
            holes: FileHoles::default(),
            nv2: false,
            residency: true,
            written: None,
            track: None,
        };
        let ctx = |page_size: usize| VmContext {
            vm_id: "fault-around-page-size",
            mappings: &[],
            source: &source,
            page_size,
            page_mask: !(page_size - 1),
            mem_size: 4096,
            gate: test_gate(),
        };
        assert_eq!(
            ctx(4096).fault_around().map(|(granule, _)| granule),
            Some(GRANULE)
        );
        assert!(
            ctx(GRANULE).fault_around().is_none(),
            "a 2 MiB page is already the largest granule"
        );
    }

    // -------------------------------------------------------------------------
    // Against a real userfaultfd, through the production `drain_events`.
    // -------------------------------------------------------------------------

    /// Indices of the resident pages in `[base, base + pages * 4096)`, read from the page
    /// tables with `mincore`. Reading a missing page instead would block on a fault that
    /// nothing serves.
    fn resident_pages(base: usize, pages: usize) -> Vec<usize> {
        let mut vec = vec![0u8; pages];
        // SAFETY: `vec` has one byte for each page of a live mapping this test owns.
        let rc =
            unsafe { libc::mincore(base as *mut libc::c_void, pages * 4096, vec.as_mut_ptr()) };
        assert_eq!(rc, 0, "mincore: {}", std::io::Error::last_os_error());
        vec.iter()
            .enumerate()
            .filter(|(_, residency)| **residency & 1 == 1)
            .map(|(index, _)| index)
            .collect()
    }

    /// A COPY-mode clone served with fault-around. Its one memory region sits between two
    /// stretches of guard pages that are registered on the same userfaultfd and belong to no
    /// region, so a granule that escaped its region shows up as resident guard pages. Page
    /// `i` of the snapshot file is filled with the byte `i + 1`.
    /// One gate for every test clone: nothing in the tests reads a REMOVE while a worker copies.
    fn test_gate() -> &'static Arc<ReplayGate> {
        static GATE: std::sync::OnceLock<Arc<ReplayGate>> = std::sync::OnceLock::new();
        GATE.get_or_init(Default::default)
    }

    struct FaultAroundClone {
        base: usize,
        guard_pages: usize,
        region_pages: usize,
        file_pages: usize,
        source: PageSource,
        mappings: [GuestRegionUffdMapping; 1],
    }

    impl FaultAroundClone {
        const PAGE: usize = 4096;

        /// `region_pages` pages of guest memory that map the snapshot from file page
        /// `first_file_page` on, served with granules of `granule_pages` pages (0 is off).
        fn new(granule_pages: usize, first_file_page: usize, region_pages: usize) -> (Self, Uffd) {
            Self::with_features(
                granule_pages,
                first_file_page,
                region_pages,
                userfaultfd::FeatureFlags::empty(),
            )
        }

        /// [`Self::new`] on a userfaultfd that also asked the kernel for `features`. A clone
        /// with a balloon asks for `EVENT_REMOVE`.
        fn with_features(
            granule_pages: usize,
            first_file_page: usize,
            region_pages: usize,
            features: userfaultfd::FeatureFlags,
        ) -> (Self, Uffd) {
            let file_pages = Self::file_pages(granule_pages, first_file_page, region_pages);
            let mut snapshot =
                memmap2::MmapMut::map_anon(file_pages * Self::PAGE).expect("mapping a snapshot");
            for (index, page) in snapshot
                .as_chunks_mut::<{ Self::PAGE }>()
                .0
                .iter_mut()
                .enumerate()
            {
                page.fill((index + 1) as u8);
            }
            let mmap = snapshot.make_read_only().expect("sealing the snapshot");
            Self::with_snapshot(granule_pages, first_file_page, region_pages, features, mmap)
        }

        /// Pages of the snapshot file for a clone of this shape. Long enough that an
        /// unclipped granule would still be inside the file: a missing clip must show up as
        /// resident guard pages and not as a refused copy.
        fn file_pages(granule_pages: usize, first_file_page: usize, region_pages: usize) -> usize {
            first_file_page + region_pages + granule_pages.max(1)
        }

        /// [`Self::new`] over a snapshot file on a disk, evicted from the page cache, and
        /// mapped `MADV_RANDOM` so that a copy out of it reads the one page it copies and no
        /// read-around. Page `i` is incompressible, with `i + 1` as its first byte, so a
        /// compressing filesystem stores it as is and reads no neighbour with it.
        fn on_disk(granule_pages: usize, region_pages: usize) -> (Self, Uffd) {
            use crate::uffd::warmup::testing::{disk_dir, make_cold};
            use std::io::Write;
            let file_pages = Self::file_pages(granule_pages, 0, region_pages);
            let mut file = tempfile::tempfile_in(disk_dir()).expect("a snapshot file");
            let mut state = 0x9e37_79b9_7f4a_7c15u64;
            for index in 0..file_pages {
                let mut page = vec![0u8; Self::PAGE];
                for word in page.as_chunks_mut::<8>().0 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    word.copy_from_slice(&state.to_le_bytes());
                }
                page[0] = (index + 1) as u8;
                file.write_all(&page).expect("writing the snapshot file");
            }
            file.sync_all().expect("flushing the snapshot file");
            // SAFETY: the file is unnamed and private to this test, and is not written again.
            let mmap = unsafe { memmap2::MmapOptions::new().map(&file) }.expect("mapping it");
            mmap.advise(memmap2::Advice::Random).expect("MADV_RANDOM");
            make_cold(&file, &mmap, &[(0, (file_pages * Self::PAGE) as u64)]);
            Self::with_snapshot(
                granule_pages,
                0,
                region_pages,
                userfaultfd::FeatureFlags::empty(),
                mmap,
            )
        }

        fn with_snapshot(
            granule_pages: usize,
            first_file_page: usize,
            region_pages: usize,
            features: userfaultfd::FeatureFlags,
            mmap: memmap2::Mmap,
        ) -> (Self, Uffd) {
            let guard_pages = granule_pages.max(1);
            let file_pages = Self::file_pages(granule_pages, first_file_page, region_pages);
            let (base, uffd) = missing_guest_memory(
                (guard_pages + region_pages + guard_pages) * Self::PAGE,
                features,
            );
            let clone = Self {
                base,
                guard_pages,
                region_pages,
                file_pages,
                source: PageSource::Copy {
                    mmap: Arc::new(mmap),
                    fault_around: granule_pages * Self::PAGE,
                    replay: ReplayPoolSlot::new(1),
                    faults: FaultPoolSlot::default(),
                    holes: FileHoles::default(),
                    nv2: false,
                    residency: true,
                    written: None,
                    track: None,
                },
                mappings: [GuestRegionUffdMapping {
                    base_host_virt_addr: (base + guard_pages * Self::PAGE) as u64,
                    size: region_pages * Self::PAGE,
                    offset: (first_file_page * Self::PAGE) as u64,
                    page_size: Self::PAGE,
                }],
            };
            (clone, uffd)
        }

        fn region_addr(&self, region_page: usize) -> usize {
            self.base + (self.guard_pages + region_page) * Self::PAGE
        }

        fn ctx(&self) -> VmContext<'_> {
            self.ctx_with_gate(test_gate())
        }

        /// [`Self::ctx`] on a gate of the test's own, for a test whose workers and REMOVE
        /// reads must not meet another test's.
        fn ctx_with_gate<'a>(&'a self, gate: &'a Arc<ReplayGate>) -> VmContext<'a> {
            VmContext {
                vm_id: "fault-around-clone",
                mappings: &self.mappings,
                source: &self.source,
                page_size: Self::PAGE,
                page_mask: !(Self::PAGE - 1),
                mem_size: self.file_pages * Self::PAGE,
                gate,
            }
        }

        fn state(&self) -> VmState {
            VmState {
                hand_over: HandOverState::Not,
                fault_count: 0,
                routing: FaultRouting::default(),
                fault_around: FaultAroundStats::default(),
                parked_faults: ParkedFaults::default(),
                removed: RemovedPages::default(),
                given_back: GivenBackStats::default(),
                hole_zero_filled: 0,
                zero_page_refused: false,
                replaying: false,
                read_batch: READ_BATCH,
                fault_workers: None,
                replay_progress: None,
                replay_limit: ReplayLimit::NONE,
                recorded: Some(PageSet::empty((self.file_pages * Self::PAGE) as u64)),
                recording_sink: None,
                record_until: None,
                service_ended: None,
                started: std::time::Instant::now(),
                trace: None,
            }
        }

        /// A vCPU reads one byte of `region_page` and sleeps in its fault, the handler drains
        /// the userfaultfd once, and the read returns.
        fn touch(&self, uffd: &Uffd, state: &mut VmState, region_page: usize) -> u8 {
            let vcpu = FaultingReader::spawn(self.region_addr(region_page));
            vcpu.wait_until_asleep();
            let outcome = drain_events(uffd, &self.ctx(), state).expect("serving the fault");
            assert_eq!(outcome, DrainOutcome::QueueDrained);
            let (got, _) = vcpu.finish("the vCPU is still asleep after its fault was served");
            got
        }

        /// The balloon: `madvise(MADV_DONTNEED)` on one region page from another thread. It
        /// raises `mmap_changing`, queues a REMOVE event and sleeps until the event is read.
        /// Returns once the event is queued. Needs `EVENT_REMOVE`.
        fn inflate(&self, uffd: &Uffd, region_page: usize) -> std::thread::JoinHandle<libc::c_int> {
            let addr = self.region_addr(region_page);
            let balloon = std::thread::spawn(move || {
                // SAFETY: advising this test's own live mapping.
                unsafe { libc::madvise(addr as *mut libc::c_void, Self::PAGE, libc::MADV_DONTNEED) }
            });
            wait_for_uffd_event(uffd, "the REMOVE event");
            balloon
        }

        /// [`Self::inflate`] for a queue that already holds events, where the userfaultfd
        /// being readable proves nothing: returns once the balloon thread sleeps in the
        /// kernel with its REMOVE queued.
        fn inflate_queued(&self, region_page: usize) -> std::thread::JoinHandle<libc::c_int> {
            let addr = self.region_addr(region_page);
            let (tid_tx, tid_rx) = std::sync::mpsc::channel();
            let balloon = std::thread::spawn(move || {
                // SAFETY: gettid on the current thread.
                tid_tx.send(unsafe { libc::gettid() }).ok();
                // SAFETY: advising this test's own live mapping.
                unsafe { libc::madvise(addr as *mut libc::c_void, Self::PAGE, libc::MADV_DONTNEED) }
            });
            let tid = tid_rx.recv().expect("the balloon thread reports its tid");
            // The thread sleeps in `userfaultfd_event_wait_completion`; the name wchan shows
            // for it differs between kernels, so any userfaultfd sleep counts.
            let mut seen = std::collections::BTreeSet::new();
            for _ in 0..5000 {
                let wchan = std::fs::read_to_string(format!("/proc/self/task/{tid}/wchan"))
                    .unwrap_or_default();
                let wchan = wchan.trim().to_string();
                if wchan.starts_with("userfaultfd") {
                    return balloon;
                }
                seen.insert(wchan);
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("the balloon thread never slept with its REMOVE queued; wchan seen: {seen:?}");
        }

        fn resident_region_pages(&self) -> Vec<usize> {
            resident_pages(self.region_addr(0), self.region_pages)
        }

        fn resident_guard_pages(&self) -> usize {
            resident_pages(self.base, self.guard_pages).len()
                + resident_pages(self.region_addr(self.region_pages), self.guard_pages).len()
        }

        /// The first byte of a region page. Only for a page the test has already shown to be
        /// resident: reading a missing one faults with nothing left to serve it.
        fn byte(&self, region_page: usize) -> u8 {
            // SAFETY: inside this clone's live mapping.
            unsafe { std::ptr::read_volatile(self.region_addr(region_page) as *const u8) }
        }

        /// Unmap the guest memory, once every thread that touches it has been joined.
        fn unmap(self) {
            let len = (self.guard_pages + self.region_pages + self.guard_pages) * Self::PAGE;
            // SAFETY: unmapping our own mapping, with no thread left that uses it.
            unsafe { libc::munmap(self.base as *mut libc::c_void, len) };
        }
    }

    /// Today's behaviour, pinned: with the option off, one touch makes one page resident.
    #[test]
    fn without_fault_around_one_touch_leaves_exactly_one_page_resident() {
        let (clone, uffd) = FaultAroundClone::new(0, 0, 12);
        let mut state = clone.state();

        assert_eq!(clone.touch(&uffd, &mut state, 5), 6);

        assert_eq!(clone.resident_region_pages(), vec![5]);
        assert_eq!(clone.resident_guard_pages(), 0);
        assert_eq!(state.fault_count, 1);
        assert_eq!(state.fault_around.granules, 0);
        assert_eq!(state.fault_around.extra_bytes, 0);
        clone.unmap();
    }

    /// One touch makes its whole granule resident with the snapshot's bytes, and nothing
    /// outside that granule.
    #[test]
    fn one_touch_populates_its_whole_granule_and_nothing_outside_it() {
        let (clone, uffd) = FaultAroundClone::new(4, 0, 12);
        let mut state = clone.state();

        assert_eq!(clone.touch(&uffd, &mut state, 5), 6, "the demanded page");

        assert_eq!(
            clone.resident_region_pages(),
            vec![4, 5, 6, 7],
            "exactly the granule that holds page 5"
        );
        assert_eq!(clone.resident_guard_pages(), 0);
        for page in 4..8 {
            assert_eq!(
                clone.byte(page),
                (page + 1) as u8,
                "page {page} must hold the snapshot's bytes"
            );
        }
        assert_eq!(state.fault_count, 1);
        assert_eq!(state.fault_around.granules, 1);
        assert_eq!(
            state.fault_around.extra_bytes,
            3 * FaultAroundClone::PAGE as u64,
            "the demanded page is not an extra page"
        );
        assert_eq!(state.fault_around.refused, 0);
        clone.unmap();
    }

    /// Fault-around stands down while working-set replay runs: the recorded set is the better
    /// prediction, and fault-around competed with it for the one task that serves faults, so
    /// replay with fault-around on an evicted memory file had not finished after 150 s (#978).
    #[test]
    fn a_fault_during_replay_gets_no_fault_around() {
        let (clone, uffd) = FaultAroundClone::new(4, 0, 12);
        let mut state = clone.state();
        state.replaying = true;

        assert_eq!(clone.touch(&uffd, &mut state, 5), 6, "the demanded page");

        assert_eq!(clone.resident_region_pages(), vec![5]);
        assert_eq!(state.fault_around.granules, 0);
        assert_eq!(state.fault_around.during_replay, 1);

        // Once replay is over the next fault gets its granule as before.
        state.replaying = false;
        assert_eq!(clone.touch(&uffd, &mut state, 9), 10);
        assert_eq!(clone.resident_region_pages(), vec![5, 8, 9, 10, 11]);
        assert_eq!(state.fault_around.granules, 1);
        clone.unmap();

        // `replay_working_set` raises the flag for the whole of the replay, workers included.
        let source = include_str!("server.rs");
        let replay = &source[source.find("\nasync fn replay_working_set(").unwrap()..];
        let replay = &replay[..replay.find("\n}\n").unwrap()];
        let raised = replay
            .find("state.replaying = true;")
            .expect("replay raises the flag");
        let segments = replay.find("replay_segments(ctx,").unwrap();
        let finished = replay.find("workers.finish(").unwrap();
        let lowered = replay
            .find("state.replaying = false;")
            .expect("and lowers it");
        assert!(
            raised < segments && finished < lowered,
            "the flag covers replay"
        );
    }

    /// Fault-around populates only granule pages whose source is in the host page cache. A
    /// page that is not would be read from disk inside the task that serves every fault, so
    /// it is left to demand paging (#978).
    #[test]
    fn fault_around_steps_over_source_pages_that_are_not_cached() {
        let (clone, uffd) = FaultAroundClone::on_disk(4, 12);
        let mut state = clone.state();
        let PageSource::Copy { mmap, .. } = &clone.source else {
            unreachable!()
        };
        // Page 6 of the granule 4..8 is in the page cache; 4 and 7 are not.
        // SAFETY: a byte inside the live read-only mapping.
        assert_eq!(
            unsafe { std::ptr::read_volatile(&mmap[6 * FaultAroundClone::PAGE]) },
            7
        );

        assert_eq!(clone.touch(&uffd, &mut state, 5), 6, "the demanded page");

        assert_eq!(
            clone.resident_region_pages(),
            vec![5, 6],
            "the demanded page and the cached one, not the two that would be read from disk"
        );
        assert_eq!(clone.byte(6), 7);
        assert_eq!(
            state.fault_around.extra_bytes,
            FaultAroundClone::PAGE as u64
        );
        assert_eq!(
            state.fault_around.uncached_bytes,
            2 * FaultAroundClone::PAGE as u64
        );
        clone.unmap();
    }

    /// The residency answer splits a range at every change, and a range `mincore` cannot
    /// answer for counts as not cached.
    #[test]
    fn source_residency_runs_split_where_the_page_cache_changes() {
        const PAGE: usize = 4096;
        let mut anon = memmap2::MmapMut::map_anon(8 * PAGE).unwrap();
        for page in [0, 1, 4] {
            anon[page * PAGE] = 1;
        }
        let mmap = anon.make_read_only().unwrap();
        assert_eq!(source_residency_run(&mmap, 0, 8 * PAGE), (true, 2 * PAGE));
        assert_eq!(
            source_residency_run(&mmap, 2 * PAGE, 6 * PAGE),
            (false, 2 * PAGE)
        );
        assert_eq!(
            source_residency_run(&mmap, 4 * PAGE, 4 * PAGE),
            (true, PAGE)
        );
        assert_eq!(
            source_residency_run(&mmap, 5 * PAGE, 3 * PAGE),
            (false, 3 * PAGE)
        );
        assert_eq!(
            source_residency_run(&mmap, 6 * PAGE, 4 * PAGE),
            (false, 4 * PAGE),
            "past the end of the mapping"
        );
        assert_eq!(
            source_residency_run(&mmap, 1, PAGE),
            (false, PAGE),
            "an offset that is not page aligned"
        );
    }

    /// A clone whose snapshot mapping is itself served by a test userfaultfd, so the test
    /// decides when a read of a source page completes: the stand-in for a disk read that a
    /// slow device holds. Source page `i` holds the byte `i + 1` once the test serves it.
    struct HeldSourceClone {
        source: Arc<PageSource>,
        source_uffd: Uffd,
        source_base: usize,
        guest: usize,
        uffd: Uffd,
        mappings: [GuestRegionUffdMapping; 1],
    }

    impl HeldSourceClone {
        const PAGE: usize = 4096;
        const PAGES: usize = 8;

        fn new(features: userfaultfd::FeatureFlags) -> Self {
            let mut anon = memmap2::MmapMut::map_anon(Self::PAGES * Self::PAGE).unwrap();
            // Not user-mode only: the handler's own UFFDIO_COPY reads the source from the
            // kernel, and that read must wait here like a disk read, not fail.
            let source_uffd = userfaultfd::UffdBuilder::new()
                .close_on_exec(true)
                .non_blocking(true)
                .user_mode_only(false)
                .create()
                .expect("creating the source's userfaultfd");
            source_uffd
                .register(anon.as_mut_ptr().cast(), Self::PAGES * Self::PAGE)
                .expect("registering the source");
            let mmap = anon.make_read_only().unwrap();
            let source_base = mmap.as_ptr() as usize;
            let (guest, uffd) = missing_guest_memory(Self::PAGES * Self::PAGE, features);
            Self {
                source: Arc::new(PageSource::Copy {
                    mmap: Arc::new(mmap),
                    fault_around: 0,
                    replay: ReplayPoolSlot::new(1),
                    faults: FaultPoolSlot::default(),
                    holes: FileHoles::default(),
                    nv2: false,
                    residency: true,
                    written: None,
                    track: None,
                }),
                source_uffd,
                source_base,
                guest,
                uffd,
                mappings: [GuestRegionUffdMapping {
                    base_host_virt_addr: guest as u64,
                    size: Self::PAGES * Self::PAGE,
                    offset: 0,
                    page_size: Self::PAGE,
                }],
            }
        }

        /// Serve source page `page`: the read of it completes.
        fn serve_source(&self, page: usize) {
            let bytes = vec![(page + 1) as u8; Self::PAGE];
            // SAFETY: the destination is a page of the registered source mapping.
            unsafe {
                self.source_uffd
                    .copy(
                        bytes.as_ptr().cast(),
                        (self.source_base + page * Self::PAGE) as *mut libc::c_void,
                        Self::PAGE,
                        true,
                    )
                    .expect("serving a source page");
            }
        }

        fn ctx(&self) -> VmContext<'_> {
            VmContext {
                vm_id: "held-source-clone",
                mappings: &self.mappings,
                source: &self.source,
                page_size: Self::PAGE,
                page_mask: !(Self::PAGE - 1),
                mem_size: Self::PAGES * Self::PAGE,
                gate: test_gate(),
            }
        }

        fn state(&self) -> VmState {
            VmState {
                hand_over: HandOverState::Not,
                fault_count: 0,
                routing: FaultRouting::default(),
                fault_around: FaultAroundStats::default(),
                parked_faults: ParkedFaults::default(),
                removed: RemovedPages::default(),
                given_back: GivenBackStats::default(),
                hole_zero_filled: 0,
                zero_page_refused: false,
                replaying: false,
                read_batch: READ_BATCH,
                fault_workers: FaultWorkers::start(&self.uffd, &self.source, &self.ctx(), None),
                replay_progress: None,
                replay_limit: ReplayLimit::NONE,
                recorded: None,
                recording_sink: None,
                record_until: None,
                service_ended: None,
                started: std::time::Instant::now(),
                trace: None,
            }
        }

        fn guest_addr(&self, page: usize) -> usize {
            self.guest + page * Self::PAGE
        }

        /// A lane for this clone on a fault pool of its own with one thread.
        fn one_worker(&self, ctx: &VmContext<'_>) -> FaultWorkers {
            let PageSource::Copy { mmap, .. } = &*self.source else {
                unreachable!()
            };
            let pool = FaultPool::start(1, Arc::clone(mmap)).expect("one fault worker");
            FaultWorkers::lane(pool, &self.uffd, ctx, None).expect("a lane")
        }

        /// Answer returned source reads until `vcpu` wakes, or panic after five seconds.
        fn finish_reads_until<T: Send + 'static>(
            &self,
            state: &mut VmState,
            vcpu: FaultingThread<T>,
        ) -> T {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut vcpu = vcpu;
            loop {
                assert!(finish_worker_returns(&self.uffd, &self.ctx(), state).unwrap());
                match vcpu.finish_within(Duration::from_millis(5)) {
                    Ok(report) => return report,
                    Err(still) if std::time::Instant::now() < deadline => vcpu = still,
                    Err(_) => panic!("the fault was never answered after its read came back"),
                }
            }
        }
    }

    /// A fault whose source page is cached is copied on the handler, and answered while another
    /// fault's source read is held on a worker. Handing the cached one over as well ran a
    /// cached burst of 2000 clones at 56 to 66 clones/s, against 147 to 157 with cached faults
    /// copied on the handler. Before #1050 the handler copied the uncached page itself and
    /// every fault behind it waited for that read: 1.9 percent of faults took 1 ms and over,
    /// and they were 82 percent of the time inside a copy.
    #[test]
    fn a_cached_fault_is_answered_while_another_faults_source_read_is_held() {
        let clone = HeldSourceClone::new(userfaultfd::FeatureFlags::empty());
        clone.serve_source(6);
        let mut state = clone.state();

        let held = FaultingReader::spawn(clone.guest_addr(2));
        held.wait_until_asleep();
        let cached = FaultingReader::spawn(clone.guest_addr(6));
        cached.wait_until_asleep();

        let (drained, cached_answered) = std::thread::scope(|scope| {
            let ctx = clone.ctx();
            let state = &mut state;
            let uffd = &clone.uffd;
            let handler = scope.spawn(move || drain_events(uffd, &ctx, state));
            let cached_answered = cached.finish_within(Duration::from_secs(2));
            // Whatever happened, let the held read complete so the handler can return.
            wait_for_uffd_event(&clone.source_uffd, "the read of source page 2");
            clone.serve_source(2);
            (handler.join().unwrap(), cached_answered)
        });
        let (got, _) = cached_answered.unwrap_or_else(|_| {
            panic!("the cached fault was not answered while page 2's source read was held")
        });
        assert_eq!(got, 7);
        assert_eq!(drained.unwrap(), DrainOutcome::QueueDrained);
        assert_eq!(
            state.fault_workers.as_ref().unwrap().handed,
            1,
            "the fault whose source page is cached was handed to a worker, not copied here"
        );
        // The exit line's `fault routing` counts say which path answered each fault.
        let routing = &state.routing;
        assert_eq!(routing.handler_cached.iter().sum::<u64>(), 1);
        assert_eq!(routing.handed.iter().sum::<u64>(), 1);
        assert_eq!(routing.faults.iter().sum::<u64>(), 2);

        let (got, _) = clone.finish_reads_until(&mut state, held);
        assert_eq!(
            got, 3,
            "the held fault gets the snapshot's bytes once its read is back"
        );
        assert_eq!(state.fault_count, 2);
    }

    /// A call that a fault of the guest waits for is seen while it lasts and when it is over:
    /// a worker's read of the memory file, a copy on the handler, a replay copy, and the
    /// handler's wait for the copies in flight.
    #[test]
    fn a_call_that_holds_up_a_fault_is_seen_while_it_lasts() {
        use stall::Call;
        const PAGE: usize = HeldSourceClone::PAGE;

        let clone = HeldSourceClone::new(userfaultfd::FeatureFlags::empty());
        let PageSource::Copy { mmap, .. } = &*clone.source else {
            unreachable!()
        };
        let gate = ReplayGate::default();
        let copy = |page: usize| {
            let outcome = copy_page(
                &clone.uffd,
                "held",
                &gate,
                mmap,
                clone.guest_addr(page),
                page * PAGE,
                PAGE,
                false,
            );
            assert!(matches!(outcome.unwrap(), FaultOutcome::Resolved));
        };
        let replay = |page: usize| {
            let segment = prefetch::Segment {
                host_addr: clone.guest_addr(page),
                file_offset: (page * PAGE) as u64,
                len: PAGE,
            };
            let source = prefetch::Source::Copy(&mmap[..]);
            prefetch::populate_chunk(&clone.uffd, &source, &segment, 0, PAGE, "held")
                .unwrap_or_else(|_| panic!("the replay copy was refused"));
        };
        let read = |page: usize| read_source_range(mmap, page * PAGE, PAGE);
        let calls: [(Call, &(dyn Fn(usize) + Sync)); 3] = [
            (Call::Read, &read),
            (Call::Fill, &copy),
            (Call::Fill, &replay),
        ];
        for (page, (call, run)) in calls.into_iter().enumerate() {
            stall::assert_seen(call, || run(page), || clone.serve_source(page));
        }
        let copying = gate.copying();
        stall::assert_seen(Call::Gate, || drop(gate.reading()), || drop(copying));
    }

    /// A fault's read-size bucket: 1, 2, 3-4, 5-8, 9-16, 17-32, 33 and up.
    #[test]
    fn fault_routing_buckets_faults_by_the_size_of_their_read() {
        let buckets: Vec<usize> = [0, 1, 2, 3, 4, 5, 8, 9, 16, 17, 32, 33, READ_BATCH]
            .into_iter()
            .map(FaultRouting::bucket)
            .collect();
        assert_eq!(buckets, [0, 0, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6]);
    }

    /// A file `mincore` does not answer for (another user's snapshot, which the server may
    /// read and not write) reports every page resident, cached or not. Its faults go to the
    /// fault workers, as on main: the source page here is resident, and with `residency` off
    /// that verdict must not put the fault on the handler.
    #[test]
    fn a_source_mincore_does_not_answer_for_sends_every_fault_to_the_workers() {
        let mut clone = HeldSourceClone::new(userfaultfd::FeatureFlags::empty());
        match Arc::get_mut(&mut clone.source).expect("the clone holds the only reference") {
            PageSource::Copy { residency, .. } => *residency = false,
            PageSource::Minor { .. } => unreachable!(),
        }
        clone.serve_source(6);
        let PageSource::Copy { mmap, .. } = &*clone.source else {
            unreachable!()
        };
        assert!(
            source_residency_run(&mmap[..], 6 * HeldSourceClone::PAGE, HeldSourceClone::PAGE).0,
            "mincore says the source page is cached"
        );
        let mut state = clone.state();
        let reader = FaultingReader::spawn(clone.guest_addr(6));
        reader.wait_until_asleep();
        assert_eq!(
            drain_events(&clone.uffd, &clone.ctx(), &mut state).unwrap(),
            DrainOutcome::QueueDrained
        );
        let (got, _) = clone.finish_reads_until(&mut state, reader);
        assert_eq!(got, 7);
        assert_eq!(
            state.routing.handler_cached.iter().sum::<u64>(),
            0,
            "a fault was copied on the handler on mincore's word for a file it does not answer for"
        );
        assert_eq!(state.routing.handed.iter().sum::<u64>(), 1);
    }

    /// Cached faults from a read of more than [`HANDLER_COPY_MAX_READ`] events go to the fault
    /// workers. Copied on the handler, a 32-vCPU guest faulting 6.5 M pages from an evicted
    /// memory file took 17.3 to 19.1 s against 14.1 to 15.1 s with every fault handed over:
    /// 3.29 M copies were queued behind the one handler, 97 percent from reads of 9 to 32.
    #[test]
    fn cached_faults_from_a_large_read_go_to_the_fault_workers() {
        let clone = HeldSourceClone::new(userfaultfd::FeatureFlags::empty());
        let pages = HANDLER_COPY_MAX_READ + 1;
        for page in 0..pages {
            clone.serve_source(page);
        }
        let mut state = clone.state();
        let readers: Vec<_> = (0..pages)
            .map(|page| {
                let reader = FaultingReader::spawn(clone.guest_addr(page));
                reader.wait_until_asleep();
                reader
            })
            .collect();
        assert_eq!(
            drain_events(&clone.uffd, &clone.ctx(), &mut state).unwrap(),
            DrainOutcome::QueueDrained
        );
        for (page, reader) in readers.into_iter().enumerate() {
            let (got, _) = clone.finish_reads_until(&mut state, reader);
            assert_eq!(
                got as usize,
                page + 1,
                "page {page} got the snapshot's bytes"
            );
        }
        let routing = &state.routing;
        assert_eq!(
            routing.faults[FaultRouting::bucket(pages)],
            pages as u64,
            "the faults arrived in one read"
        );
        assert_eq!(
            routing.handler_cached.iter().sum::<u64>(),
            0,
            "a cached fault from a read of {pages} events was copied on the handler"
        );
        assert_eq!(routing.handed.iter().sum::<u64>(), pages as u64);
    }

    /// The exit line's `hole_zero_filled` counts the holes the fault workers answered as well
    /// as the handler's. It counted the handler's alone, so a clone whose hole faults all went
    /// to the workers reported none (test_snapshot_clone_serves_snapshot_holes_as_zeros failed
    /// on main with "the memory server answered no fault from a hole").
    #[test]
    fn the_exit_line_counts_the_holes_the_fault_workers_answered() {
        let clone = HeldSourceClone::new(userfaultfd::FeatureFlags::empty());
        let mut state = clone.state();
        state.hole_zero_filled = 2;
        state
            .fault_workers
            .as_ref()
            .expect("a copy-mode clone has fault workers")
            .lane
            .holes
            .store(3, Ordering::Relaxed);
        let retired = state
            .retire_fault_workers()
            .expect("the workers were running");
        assert_eq!(retired.holes, 3);
        assert_eq!(state.hole_zero_filled, 5);
        assert!(state.fault_workers.is_none(), "the lane is retired");
        assert_eq!(state.retire_fault_workers(), None);
        let source = include_str!("server.rs");
        let log = &source[source.find(concat!("fn log_clone_", "finished(")).unwrap()..];
        let retire = log
            .find("state.retire_fault_workers()")
            .expect("the exit retires the workers");
        let exit = log
            .find(concat!("        reason,\n        \"VM ", "exited\""))
            .unwrap();
        assert!(
            retire < exit,
            "the exit line is logged before the workers are joined"
        );
        assert!(log[..exit].contains("hole_zero_filled = state.hole_zero_filled,"));
        assert!(
            log[..exit].contains("holes_before_hand_over = state.routing.holes_before_hand_over,")
        );
        // The counters are read after the drop, which waits for the lane's jobs in a worker.
        let retire_fn = &source[source.find(concat!("fn re", "tire(self)")).unwrap()..];
        let retire_fn = &retire_fn[..retire_fn.find("\n    }\n").unwrap()];
        assert!(
            retire_fn.find("drop(self);").unwrap() < retire_fn.find(".load(").unwrap(),
            "the lane's counters are read before its jobs in a worker have finished"
        );
        // A worker counts a hole only when its fill installed the page.
        let worker = &source[source.find(concat!("fn answer", "_fault(")).unwrap()..];
        let counted = &worker[..worker.find("lane.holes.fetch_add(1").unwrap()];
        let condition = &counted[counted.rfind("if matches!(job.answer").unwrap()..];
        assert!(
            condition.contains("matches!(outcome, FaultOutcome::Resolved)"),
            "a worker counts a hole another populator filled"
        );
    }

    /// The next thing `workers`' lane sent back, waiting for it.
    fn next_return(workers: &mut FaultWorkers) -> WorkerReturn {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            if let Ok(reply) = workers.back.try_recv() {
                return reply;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the lane got nothing back"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Wait until `workers`' lane has `n` faults answered.
    fn wait_answered(workers: &FaultWorkers, n: u64, what: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while workers.lane.answered.load(Ordering::Acquire) < n {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn snapshot_fault(addr: usize, page: usize, generation: u64) -> FaultJob {
        FaultJob {
            page: addr,
            offset: page * HeldSourceClone::PAGE,
            write: false,
            trace_t0: 0,
            answer: WorkerAnswer::Snapshot,
            before_hand_over: false,
            generation,
        }
    }

    /// Every copy-mode clone of one server answers its faults on the server's one fault pool:
    /// the second clone starts no thread. Each clone starting sixteen fault worker threads of
    /// its own put the serve's mmap_lock and the host's tasklist_lock on every restore.
    #[test]
    fn two_clones_answer_faults_on_one_fault_pool() {
        let clone = HeldSourceClone::new(userfaultfd::FeatureFlags::empty());
        let ctx = clone.ctx();
        let first = FaultWorkers::start(&clone.uffd, &clone.source, &ctx, None)
            .expect("the first clone's lane");
        let second = FaultWorkers::start(&clone.uffd, &clone.source, &ctx, None)
            .expect("the second clone's lane");
        assert!(
            Arc::ptr_eq(&first.pool, &second.pool),
            "the second clone started fault workers of its own"
        );
        assert_eq!(
            first.pool.thread_ids().len(),
            fault_worker_count(std::env::var(FAULT_WORKERS_ENV).ok().as_deref()),
            "the pool holds the configured number of fault workers"
        );
    }

    /// A REMOVE read on one clone makes that clone's queued fault stale and leaves another
    /// clone's fault on the same pool to be answered: each is checked against its own
    /// clone's gate. One pool thread, a fault of each clone decided under generation 0, then
    /// the first clone's gate moves.
    #[test]
    fn a_remove_on_one_clone_leaves_the_other_clones_faults_current() {
        let clone = HeldSourceClone::new(userfaultfd::FeatureFlags::empty());
        clone.serve_source(1);
        let (other_base, other_uffd) = missing_guest_memory(
            HeldSourceClone::PAGES * HeldSourceClone::PAGE,
            userfaultfd::FeatureFlags::empty(),
        );
        let PageSource::Copy { mmap, .. } = &*clone.source else {
            unreachable!()
        };
        let pool = FaultPool::start(1, Arc::clone(mmap)).expect("one fault worker");
        let (moved_gate, other_gate) = (
            Arc::new(ReplayGate::default()),
            Arc::new(ReplayGate::default()),
        );
        let moved_ctx = VmContext {
            gate: &moved_gate,
            ..clone.ctx()
        };
        let other_ctx = VmContext {
            gate: &other_gate,
            ..clone.ctx()
        };
        let mut moved =
            FaultWorkers::lane(Arc::clone(&pool), &clone.uffd, &moved_ctx, None).expect("lane");
        let mut other =
            FaultWorkers::lane(Arc::clone(&pool), &other_uffd, &other_ctx, None).expect("lane");
        // Held as the moved clone's handler holds it while it reads the REMOVE, so the pool's
        // thread copies neither fault before the generation has moved.
        let reading = moved_gate.reading();
        assert!(moved.submit(snapshot_fault(clone.guest_addr(1), 1, 0)));
        assert!(other.submit(snapshot_fault(other_base + HeldSourceClone::PAGE, 1, 0)));
        moved_gate.removed();
        drop(reading);
        assert!(
            matches!(next_return(&mut moved), WorkerReturn::Stale(job) if job.offset == HeldSourceClone::PAGE),
            "the moved clone's fault must come back stale"
        );
        wait_answered(&other, 1, "the other clone's fault was never answered");
        assert_eq!(moved.lane.answered.load(Ordering::Acquire), 0);
        // SAFETY: the page was just filled through the other clone's userfaultfd.
        let byte =
            unsafe { std::ptr::read_volatile((other_base + HeldSourceClone::PAGE) as *const u8) };
        assert_eq!(byte, 2, "the other clone's page holds source page 1");
    }

    /// A worker that finds one clone's VMM gone reports it on that clone's lane and keeps
    /// serving the pool: a thread that exited there would leave every other clone's faults
    /// queued with nobody to answer them.
    #[test]
    fn a_vm_gone_does_not_cost_the_fault_pool_a_thread() {
        let clone = HeldSourceClone::new(userfaultfd::FeatureFlags::empty());
        clone.serve_source(0);
        clone.serve_source(3);
        let ctx = clone.ctx();
        let (gone_uffd, gone_addr) = uffd_of_an_exited_process();
        let PageSource::Copy { mmap, .. } = &*clone.source else {
            unreachable!()
        };
        let pool = FaultPool::start(1, Arc::clone(mmap)).expect("one fault worker");
        let mut gone = FaultWorkers::lane(Arc::clone(&pool), &gone_uffd, &ctx, None).expect("lane");
        let mut live =
            FaultWorkers::lane(Arc::clone(&pool), &clone.uffd, &ctx, None).expect("lane");
        assert!(gone.submit(snapshot_fault(gone_addr, 0, ctx.gate.generation())));
        assert!(
            matches!(next_return(&mut gone), WorkerReturn::VmGone),
            "a fill into an exited process is reported VmGone"
        );
        assert!(!gone.submit(snapshot_fault(gone_addr, 0, ctx.gate.generation())));
        assert!(live.submit(snapshot_fault(
            clone.guest_addr(3),
            3,
            ctx.gate.generation()
        )));
        wait_answered(
            &live,
            1,
            "the live clone's fault was never answered: the pool lost its thread",
        );
    }

    /// A fault whose answer panics goes back to its handler as a failure, which takes that
    /// clone down the fail-closed path, and the pool keeps its thread for the next fault.
    #[test]
    fn a_panicking_fault_is_reported_and_the_fault_thread_stays() {
        let clone = HeldSourceClone::new(userfaultfd::FeatureFlags::empty());
        clone.serve_source(5);
        let ctx = clone.ctx();
        let mut workers = clone.one_worker(&ctx);
        let mut panics = snapshot_fault(clone.guest_addr(5), 5, ctx.gate.generation());
        panics.offset = PANICKING_FAULT;
        panics.answer = WorkerAnswer::Hole(ZeroFill::PrivateCopy);
        assert!(workers.submit(panics));
        assert!(
            matches!(next_return(&mut workers), WorkerReturn::Failed(_)),
            "a panicking fault is reported failed"
        );
        assert!(workers.submit(snapshot_fault(
            clone.guest_addr(5),
            5,
            ctx.gate.generation()
        )));
        wait_answered(
            &workers,
            1,
            "the fault after the panic was never answered: the pool lost its thread",
        );
    }

    /// Dropping the fault workers stops them before the jobs still queued are read: a clone
    /// that is gone does not pay one source read per queued fault before its handler can
    /// return. Without the stop the one worker went on to read page 4 after page 2.
    #[test]
    fn dropped_fault_workers_read_no_queued_source_page() {
        let clone = HeldSourceClone::new(userfaultfd::FeatureFlags::empty());
        let ctx = clone.ctx();
        let mut workers = clone.one_worker(&ctx);
        let job = |page: usize| FaultJob {
            page: clone.guest_addr(page),
            offset: page * HeldSourceClone::PAGE,
            write: false,
            trace_t0: 0,
            answer: WorkerAnswer::Snapshot,
            before_hand_over: false,
            generation: ctx.gate.generation(),
        };
        assert!(workers.submit(job(2)));
        wait_for_uffd_event(&clone.source_uffd, "page 2's source read");
        assert!(workers.submit(job(4)));
        let lane = Arc::clone(&workers.lane);
        let dropper = std::thread::spawn(move || drop(workers));
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while !lane.stop.load(Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "dropping the workers never stopped their lane"
            );
            std::thread::yield_now();
        }
        clone.serve_source(2);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !dropper.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let in_time = dropper.is_finished();
        if !in_time {
            clone.serve_source(4);
        }
        dropper.join().unwrap();
        assert!(
            in_time,
            "the dropped workers read the queued page 4 before they stopped"
        );
    }

    /// While replay runs the handler answers every fault itself, ahead of replay; once replay
    /// is over the fault workers take the ones whose source page is not cached (#1694).
    /// Handed to the workers during replay, a restore under page cache pressure reached
    /// healthy in 91.8 s against 7.5 s.
    #[test]
    fn the_handler_answers_the_faults_that_arrive_while_replay_runs() {
        let clone = HeldSourceClone::new(userfaultfd::FeatureFlags::empty());
        clone.serve_source(2);
        let mut state = clone.state();
        state.replaying = true;
        let vcpu = FaultingReader::spawn(clone.guest_addr(2));
        vcpu.wait_until_asleep();
        assert_eq!(
            drain_events(&clone.uffd, &clone.ctx(), &mut state).unwrap(),
            DrainOutcome::QueueDrained
        );
        assert_eq!(
            state.fault_workers.as_ref().unwrap().handed,
            0,
            "a fault during replay went to a worker"
        );
        let (got, _) = vcpu.finish("the handler answered the fault during replay");
        assert_eq!(got, 3);

        state.replaying = false;
        let vcpu = FaultingReader::spawn(clone.guest_addr(4));
        vcpu.wait_until_asleep();
        assert_eq!(
            drain_events(&clone.uffd, &clone.ctx(), &mut state).unwrap(),
            DrainOutcome::QueueDrained
        );
        assert_eq!(state.fault_workers.as_ref().unwrap().handed, 1);
        wait_for_uffd_event(&clone.source_uffd, "the read of source page 4");
        clone.serve_source(4);
        let (got, _) = clone.finish_reads_until(&mut state, vcpu);
        assert_eq!(got, 5);
    }

    /// A REMOVE that is read while a fault's source page is being read leaves what it leaves
    /// for a parked fault: the page is given back, so the fault is answered with zeros and the
    /// snapshot's bytes are not installed in memory the guest gave back.
    #[test]
    fn a_remove_read_while_a_source_read_is_held_answers_the_fault_with_zeros() {
        let clone = HeldSourceClone::new(userfaultfd::FeatureFlags::EVENT_REMOVE);
        let mut state = clone.state();

        let held = FaultingReader::spawn(clone.guest_addr(3));
        held.wait_until_asleep();
        // A handler that reads the source itself sleeps in that read until the test serves
        // it, so the drain runs on a thread of its own and the test gives up after 2 s.
        let drained_in_time = std::thread::scope(|scope| {
            let ctx = clone.ctx();
            let state = &mut state;
            let uffd = &clone.uffd;
            let handler = scope.spawn(move || drain_events(uffd, &ctx, state));
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !handler.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            let in_time = handler.is_finished();
            if !in_time {
                clone.serve_source(3);
            }
            assert_eq!(handler.join().unwrap().unwrap(), DrainOutcome::QueueDrained);
            in_time
        });
        assert!(
            drained_in_time,
            "the handler waited for page 3's source read instead of reading on"
        );
        assert_eq!(state.fault_workers.as_ref().unwrap().handed, 1);

        // The balloon gives page 3 back while its read is held.
        let addr = clone.guest_addr(3);
        let balloon = std::thread::spawn(move || {
            // SAFETY: advising the test's own live mapping.
            unsafe {
                libc::madvise(
                    addr as *mut libc::c_void,
                    HeldSourceClone::PAGE,
                    libc::MADV_DONTNEED,
                )
            }
        });
        wait_for_uffd_event(&clone.uffd, "the REMOVE event");
        assert_eq!(
            drain_events(&clone.uffd, &clone.ctx(), &mut state).unwrap(),
            DrainOutcome::QueueDrained
        );
        assert_eq!(balloon.join().unwrap(), 0);
        assert_eq!(state.given_back.events, 1);

        wait_for_uffd_event(&clone.source_uffd, "the read of source page 3");
        clone.serve_source(3);
        let (got, _) = clone.finish_reads_until(&mut state, held);
        assert_eq!(
            got, 0,
            "a page given back is answered with zeros, not the snapshot"
        );
        assert_eq!(state.given_back.zero_filled, 1);
        assert_eq!(state.fault_workers.as_ref().unwrap().stale, 1);
    }

    /// The worker count: the default, a number, 0 for none, and the default for a value that
    /// is not a number.
    #[test]
    fn the_fault_worker_count_reads_its_environment_value() {
        assert_eq!(fault_worker_count(None), default_fault_workers());
        assert_eq!(fault_worker_count(Some(" 4\n")), 4);
        assert_eq!(fault_worker_count(Some("0")), 0);
        assert_eq!(fault_worker_count(Some("many")), default_fault_workers());
        assert_eq!(fault_worker_count(Some("100000")), MAX_FAULT_WORKERS);
    }

    /// The region maps file pages 2..10, so with 4-page granules both of its ends fall inside
    /// a granule. Populating must stop at the region's edges: the guard pages on either side
    /// are registered on the same userfaultfd, and an unclipped copy would land in them.
    #[test]
    fn the_populated_granule_is_clipped_at_both_ends_of_its_region() {
        let (clone, uffd) = FaultAroundClone::new(4, 2, 8);
        let mut state = clone.state();

        assert_eq!(clone.touch(&uffd, &mut state, 0), 3, "file page 2");
        assert_eq!(
            clone.resident_region_pages(),
            vec![0, 1],
            "file pages 2 and 3: the part of granule 0..4 that is inside the region"
        );
        assert_eq!(
            clone.resident_guard_pages(),
            0,
            "the granule ran past the start of its region"
        );

        assert_eq!(clone.touch(&uffd, &mut state, 7), 10, "file page 9");
        assert_eq!(
            clone.resident_region_pages(),
            vec![0, 1, 6, 7],
            "file pages 8 and 9: the part of granule 8..12 that is inside the region"
        );
        assert_eq!(
            clone.resident_guard_pages(),
            0,
            "the granule ran past the end of its region"
        );
        assert_eq!(clone.byte(1), 4, "file page 3");
        assert_eq!(clone.byte(6), 9, "file page 8");
        assert_eq!(state.fault_around.granules, 2);
        assert_eq!(
            state.fault_around.extra_bytes,
            2 * FaultAroundClone::PAGE as u64
        );
        clone.unmap();
    }

    /// A page that is already present is stepped over, keeps its bytes, and does not stop
    /// the pages on either side of it from being populated.
    #[test]
    fn pages_already_present_are_skipped_and_the_rest_of_the_granule_is_populated() {
        let (clone, uffd) = FaultAroundClone::new(8, 0, 8);
        let mut state = clone.state();

        // Page 5 is already there, with bytes the snapshot does not hold.
        let present = vec![0xEEu8; FaultAroundClone::PAGE];
        // SAFETY: `present` outlives the ioctl and the target is one registered page.
        unsafe {
            uffd.copy(
                present.as_ptr().cast(),
                clone.region_addr(5) as *mut libc::c_void,
                FaultAroundClone::PAGE,
                true,
            )
        }
        .expect("filling page 5 ahead of the fault");

        assert_eq!(clone.touch(&uffd, &mut state, 2), 3);

        assert_eq!(clone.resident_region_pages(), (0..8).collect::<Vec<_>>());
        for page in 0..8 {
            let expected = if page == 5 { 0xEE } else { (page + 1) as u8 };
            assert_eq!(clone.byte(page), expected, "page {page}");
        }
        assert_eq!(state.fault_around.granules, 1);
        assert_eq!(
            state.fault_around.extra_bytes,
            6 * FaultAroundClone::PAGE as u64,
            "pages 0, 1, 3, 4, 6 and 7: neither the demanded page nor the present one"
        );
        assert_eq!(state.fault_around.refused, 0);
        clone.unmap();
    }

    /// The working set records what the guest asked for. Recording the granule would turn
    /// the hint into its own prediction, and replay would then populate it into every clone.
    #[test]
    fn fault_around_records_only_the_demanded_page() {
        let (clone, uffd) = FaultAroundClone::new(4, 0, 12);
        let mut state = clone.state();

        clone.touch(&uffd, &mut state, 5);

        assert_eq!(clone.resident_region_pages(), vec![4, 5, 6, 7]);
        let recorded: Vec<(u64, u64)> = state
            .recorded
            .as_ref()
            .expect("this clone records")
            .runs()
            .map(|run| (run.offset, run.len))
            .collect();
        assert_eq!(
            recorded,
            vec![(
                5 * FaultAroundClone::PAGE as u64,
                FaultAroundClone::PAGE as u64
            )]
        );
        clone.unmap();
    }

    /// A second vCPU asleep on another page of the granule is released by the populate
    /// itself: `UFFDIO_COPY` wakes every sleeper in the range it installs and takes their
    /// events off the queue, so that vCPU's fault never reaches the handler. A populate that
    /// did not wake would leave it to its own event, and the handler would count two faults.
    #[test]
    fn a_vcpu_asleep_inside_the_granule_is_woken_by_the_populate() {
        let (clone, uffd) = FaultAroundClone::new(4, 0, 8);
        let mut state = clone.state();
        // One event a read: the fault is read ahead of the event queued behind it.
        state.read_batch = 1;

        let first = FaultingReader::spawn(clone.region_addr(1));
        first.wait_until_asleep();
        let second = FaultingReader::spawn(clone.region_addr(2));
        second.wait_until_asleep();

        let outcome = drain_events(&uffd, &clone.ctx(), &mut state).expect("serving the faults");
        assert_eq!(outcome, DrainOutcome::QueueDrained);

        let (got, _) = first.finish("the first vCPU is still asleep after its fault was served");
        assert_eq!(got, 2);
        let (got, _) = second.finish("the second vCPU is still asleep after the granule populate");
        assert_eq!(got, 3);
        assert_eq!(
            state.fault_count, 1,
            "the second vCPU's page was installed by the first fault's granule"
        );
        assert_eq!(clone.resident_region_pages(), vec![0, 1, 2, 3]);
        clone.unmap();
    }

    // -------------------------------------------------------------------------
    // Fault-around and the rest of the handler: replay, parked faults, lost races.
    // -------------------------------------------------------------------------

    /// Replay restores the recorded pages and nothing more, with fault-around on as well.
    ///
    /// A page that fault-around installed is never recorded, because the guest never faults
    /// on it, so with the option on the recorded set converges one demanded page per granule
    /// per clone. Expanding every recorded run to its granule on replay would hide that, and
    /// it is deliberately not done. Right after a restore the demanded pages are sparse: the
    /// one measurement at 64 KiB installed 14.5 pages beyond each demanded one. Expansion
    /// would multiply the replayed memory by up to the granule factor, in a restore the
    /// option already slows. This pins the decision, so that replay starts honouring the
    /// granule only on purpose.
    #[tokio::test]
    async fn replay_populates_only_the_recorded_pages_with_fault_around_on() {
        const PAGE: usize = FaultAroundClone::PAGE;
        // The region maps file pages 2..10 and granules are 4 pages.
        let (clone, uffd) = FaultAroundClone::new(4, 2, 8);
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        {
            let ctx = clone.ctx();
            assert!(
                ctx.fault_around().is_some(),
                "the option must be on for this clone, or the test pins nothing"
            );
            let mut state = clone.state();
            // An earlier clone demanded file page 5 and file page 9.
            let mut recorded = PageSet::empty((clone.file_pages * PAGE) as u64);
            recorded.insert_range((5 * PAGE) as u64, PAGE as u64);
            recorded.insert_range((9 * PAGE) as u64, PAGE as u64);
            let exited = replay_working_set(
                &ctx,
                &async_uffd,
                std::sync::Arc::new(recorded.by_first_touch()),
                &mut state,
            )
            .await
            .expect("replay")
                == Replay::Exited;
            assert!(!exited, "the clone is alive");
            assert_eq!(
                clone.resident_region_pages(),
                vec![3, 7],
                "replay populated more than the recorded pages"
            );
            assert_eq!(clone.resident_guard_pages(), 0);
            assert_eq!(clone.byte(3), 6, "file page 5");
            assert_eq!(clone.byte(7), 10, "file page 9");
            assert_eq!(state.fault_count, 0, "nothing faulted");
            assert_eq!(state.fault_around.granules, 0, "replay is not fault-around");
        }
        drop(async_uffd);
        clone.unmap();
    }

    /// A clone of a keyed serve (`--working-set-key`) replays nothing that another
    /// workload recorded, and its own demand faults are recorded under its key, through the
    /// path an admitted clone takes: the server's [`UffdServer::clone_working_set`] and
    /// [`VmState::for_clone`]. The snapshot's unkeyed set holds two pages that long-held
    /// clones first touched at 2.9 s and 91.9 s, recorded four times and so frozen.
    #[tokio::test]
    async fn a_keyed_serves_clone_replays_and_records_only_its_own_workload() {
        use crate::uffd::working_set::{GRANULE, RECORDING_CLONES};
        const PAGE: usize = FaultAroundClone::PAGE;
        const PAGES: usize = 16;
        let dir = tempfile::tempdir().unwrap();
        let sockets = tempfile::tempdir().unwrap();
        let image = dir.path().join("memory.bin");
        let config = dir.path().join("config.json");
        let lock = dir.path().join("snapshot.lock");
        std::fs::write(&image, vec![0u8; PAGES * PAGE]).unwrap();
        std::fs::write(&config, b"generation-1").unwrap();
        let mem_len = (PAGES * PAGE) as u64;
        let mut shared_set = PageSet::empty(mem_len);
        shared_set.insert_range_at(3 * GRANULE, GRANULE, 29);
        shared_set.insert_range_at(11 * GRANULE, GRANULE, 919);
        {
            let shared =
                WorkingSetStore::open(&image, mem_len, &config, &lock, &WorkingSetKey::UNKEYED)
                    .unwrap();
            for _ in 0..RECORDING_CLONES {
                let mut recorder = shared.admit_recorder().unwrap();
                recorder.union_from(&shared_set);
                shared.finish_recording(&recorder, [true; crate::uffd::working_set::TIERS]);
            }
            shared.merge_and_persist(&PageSet::empty(mem_len)).unwrap();
        }
        let start = WorkingSetKey::parse("start").unwrap();
        let server = UffdServer::new(
            "keyed".to_string(),
            &image,
            &config,
            &lock,
            SocketAt::Shared(sockets.path()),
            ServeShape {
                backing: UffdBacking::Copy,
                prefetch: Prefetch::On,
                record_window: DEFAULT_PREFETCH_RECORD_WINDOW,
                fault_around: FaultAround::OFF,
                replay_threads: ReplayThreads::ONE,
                replay_limit: ReplayLimit::NONE,
                working_set_key: start.clone(),
                nv2: false,
                track_writes: None,
            },
        )
        .await
        .unwrap();

        let (mut state, store) = VmState::for_clone(
            "keyed-clone",
            server.clone_working_set(),
            std::time::Instant::now(),
        );
        let store = store.expect("prefetch is on");
        let (clone, uffd) = FaultAroundClone::new(0, 0, PAGES);
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        {
            let ctx = clone.ctx();
            let replay =
                replay_working_set(&ctx, &async_uffd, store.to_prefetch_ordered(), &mut state)
                    .await
                    .expect("replay");
            assert!(!matches!(replay, Replay::Exited), "the clone is alive");
            assert_eq!(
                clone.resident_region_pages(),
                Vec::<usize>::new(),
                "the keyed clone replayed another workload's pages"
            );
            assert_eq!(
                clone.touch(async_uffd.get_ref(), &mut state, 3),
                4,
                "file page 3"
            );
            assert_eq!(clone.resident_region_pages(), vec![3]);
            state.finish_recording("keyed-clone", std::time::Instant::now(), true);
        }
        drop(async_uffd);
        clone.unmap();
        assert!(server
            .working_set_persistence
            .as_ref()
            .expect("persistence runs")
            .drain(Duration::from_secs(60)));

        let keyed = WorkingSetStore::open(&image, mem_len, &config, &lock, &start)
            .unwrap()
            .to_prefetch();
        assert_eq!(
            keyed
                .runs()
                .map(|run| (run.offset, run.len))
                .collect::<Vec<_>>(),
            vec![(3 * GRANULE, GRANULE)],
            "the demand read was not recorded under the key"
        );
        let shared =
            WorkingSetStore::open(&image, mem_len, &config, &lock, &WorkingSetKey::UNKEYED)
                .unwrap();
        let after = shared.to_prefetch();
        assert_eq!(
            after
                .runs()
                .map(|run| (run.offset, run.len))
                .collect::<Vec<_>>(),
            shared_set
                .runs()
                .map(|run| (run.offset, run.len))
                .collect::<Vec<_>>(),
            "the keyed clone changed the shared set's pages"
        );
        assert_eq!((after.first_touch(3), after.first_touch(11)), (29, 919));
        assert!(
            shared.admit_recorder().is_none(),
            "the shared set is still frozen"
        );
    }

    /// Replay stops planning once it has passed the clone's ReplayLimit; the recorded pages
    /// past it fault on demand (#955). Without the limit all five recorded pages replay.
    #[tokio::test]
    async fn replay_stops_at_the_clones_replay_limit() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (clone, uffd) = FaultAroundClone::new(0, 0, 10);
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        {
            let ctx = clone.ctx();
            let mut recorded = PageSet::empty((clone.file_pages * PAGE) as u64);
            for page in [0, 2, 4, 6, 8] {
                recorded.insert_range((page * PAGE) as u64, PAGE as u64);
            }
            let mut state = clone.state();
            state.replay_limit = ReplayLimit::mib(0);
            replay_working_set(
                &ctx,
                &async_uffd,
                Arc::new(recorded.by_first_touch()),
                &mut state,
            )
            .await
            .expect("replay");
            assert_eq!(
                clone.resident_region_pages(),
                Vec::<usize>::new(),
                "a zero limit"
            );

            let mut state = clone.state();
            state.replay_limit = ReplayLimit(Some(2 * PAGE as u64));
            replay_working_set(
                &ctx,
                &async_uffd,
                Arc::new(recorded.by_first_touch()),
                &mut state,
            )
            .await
            .expect("replay");
            assert_eq!(
                clone.resident_region_pages(),
                vec![0, 2],
                "replay went past its limit of two pages"
            );
        }
        drop(async_uffd);
        clone.unmap();

        // One contiguous recorded run longer than the limit is cut at the limit.
        let (clone, uffd) = FaultAroundClone::new(0, 0, 10);
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        {
            let ctx = clone.ctx();
            let mut recorded = PageSet::empty((clone.file_pages * PAGE) as u64);
            recorded.insert_range(0, (6 * PAGE) as u64);
            let mut state = clone.state();
            state.replay_limit = ReplayLimit(Some(2 * PAGE as u64 + 1));
            replay_working_set(
                &ctx,
                &async_uffd,
                Arc::new(recorded.by_first_touch()),
                &mut state,
            )
            .await
            .expect("replay");
            assert_eq!(
                clone.resident_region_pages(),
                vec![0, 1],
                "a six-page run replayed past its limit of two pages and a byte"
            );
        }
        assert_eq!(ReplayLimit::parse(" 3\n").unwrap().bytes(), Some(3 << 20));
        assert!(ReplayLimit::parse("lots").is_err());
        assert_eq!(
            ReplayLimit::default().bytes(),
            None,
            "unbounded unless asked"
        );
        drop(async_uffd);
        clone.unmap();
    }

    /// Replay reports its position as it copies a segment, not only when a segment begins,
    /// so a warm-up paced to it moves on inside one long recorded run (#1066). Reported only
    /// at segment starts, a set that is one run left the position at 0 for the whole replay.
    #[tokio::test]
    async fn replay_reports_its_position_inside_a_segment() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (clone, uffd) = FaultAroundClone::new(0, 0, 10);
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let warmer = crate::uffd::warmup::Warmer::new(
            "position",
            Arc::new(tempfile::tempfile().unwrap()),
            (clone.file_pages * PAGE) as u64,
        );
        let progress = warmer.progress();
        {
            let ctx = clone.ctx();
            let mut recorded = PageSet::empty((clone.file_pages * PAGE) as u64);
            recorded.insert_range(0, (6 * PAGE) as u64);
            let mut state = clone.state();
            state.replay_progress = Some(Arc::clone(&progress));
            replay_working_set(
                &ctx,
                &async_uffd,
                Arc::new(recorded.by_first_touch()),
                &mut state,
            )
            .await
            .expect("replay");
            assert_eq!(clone.resident_region_pages(), vec![0, 1, 2, 3, 4, 5]);
        }
        assert_eq!(
            progress.furthest(),
            (6 * PAGE) as u64,
            "replay copied the six-page run and reported no progress inside it"
        );
        drop(async_uffd);
        clone.unmap();

        // With replay workers, a run is handed to them a chunk at a time and each hand-over
        // is reported. Handed over whole, an 8 MiB run reported its start and its end only.
        const PAGES: usize = 4 * prefetch::CHUNK_BYTES / PAGE;
        let (mut clone, uffd) = FaultAroundClone::new(1, 0, PAGES);
        if let PageSource::Copy { replay, .. } = &mut clone.source {
            *replay = ReplayPoolSlot::new(4);
        }
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let gate = Arc::new(ReplayGate::default());
        let warmer = crate::uffd::warmup::Warmer::new(
            "position-workers",
            Arc::new(tempfile::tempfile().unwrap()),
            (clone.file_pages * PAGE) as u64,
        );
        let progress = warmer.progress();
        {
            let ctx = clone.ctx_with_gate(&gate);
            assert_eq!(ctx.replay_pool().map(|pool| pool.threads()), Some(4));
            let mut recorded = PageSet::empty((clone.file_pages * PAGE) as u64);
            recorded.insert_range(0, (PAGES * PAGE) as u64);
            let mut state = clone.state();
            state.replay_progress = Some(Arc::clone(&progress));
            replay_working_set(
                &ctx,
                &async_uffd,
                Arc::new(recorded.by_first_touch()),
                &mut state,
            )
            .await
            .expect("replay");
            assert_eq!(
                clone.resident_region_pages(),
                (0..PAGES).collect::<Vec<_>>()
            );
        }
        let total = (PAGES * PAGE) as u64;
        let inside: Vec<u64> = progress
            .reported()
            .into_iter()
            .filter(|&at| at > 0 && at < total)
            .collect();
        assert_eq!(
            inside,
            [1, 2, 3].map(|chunks| chunks * prefetch::CHUNK_BYTES as u64),
            "the workers' run was reported only at its start and its end"
        );
        drop(async_uffd);
        clone.unmap();
    }

    /// The fault trace is written in demand order, the time the handler read each fault,
    /// although fault workers report them in the order they finish. Written as recorded, a
    /// three-page sequential demand finished 1, 2, 0 read as non-sequential.
    #[test]
    fn the_fault_trace_is_written_in_demand_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.faults");
        {
            let mut trace = FaultTrace {
                path: path.clone(),
                origin: std::time::Instant::now(),
                records: Vec::new(),
            };
            trace.record(4096, 20, 25);
            trace.record(8192, 30, 35);
            trace.record(0, 10, 90);
        }
        let bytes = std::fs::read(&path).unwrap();
        let offsets: Vec<u64> = bytes
            .as_chunks::<24>()
            .0
            .iter()
            .map(|record| u64::from_le_bytes(record[..8].try_into().unwrap()))
            .collect();
        assert_eq!(offsets, [0, 4096, 8192]);
    }

    /// A job planned before a REMOVE was read is not copied after it: the worker finds the
    /// job's generation stale and leaves the run to demand paging, where a fault on a
    /// given-back page is answered with zeros. Without the check the worker copies the
    /// snapshot's bytes into memory the guest gave back.
    #[tokio::test]
    async fn a_replay_job_planned_before_a_remove_is_not_copied_after_it() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (clone, uffd) = FaultAroundClone::new(1, 0, 8);
        let gate = Arc::new(ReplayGate::default());
        let snapshot = match &clone.source {
            PageSource::Copy { mmap, .. } => Arc::clone(mmap),
            PageSource::Minor { .. } => unreachable!(),
        };
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let ctx = clone.ctx();
        let mut state = clone.state();
        let mut workers = ReplayPool::start(2, snapshot)
            .expect("starting a replay pool")
            .lane(async_uffd.get_ref(), "stale-job", PAGE, &gate)
            .expect("opening a lane");
        // The job names region page 3 (file page 3), planned under the current generation;
        // then a REMOVE is recorded before any worker takes it.
        let stale = ReplayJob {
            runs: vec![ReplayRun {
                host_addr: clone.region_addr(3),
                file_offset: (3 * PAGE) as u64,
                len: PAGE,
            }],
            generation: gate.generation(),
        };
        gate.removed();
        workers.try_submit(stale).expect("room in an empty queue");
        let tally = workers
            .finish(&ctx, &async_uffd, &mut state)
            .await
            .expect("finishing the workers");
        assert_eq!(tally.dispatched, 1);
        assert_eq!(
            tally.requeued, 1,
            "the worker must hand a job planned before the REMOVE back for re-planning"
        );
        // The worker copied nothing, and finish leaves the stale job's run to demand paging.
        assert_eq!(
            clone.resident_region_pages(),
            Vec::<usize>::new(),
            "a job planned before the REMOVE was copied after it"
        );
        assert_eq!(tally.populated, 0);
        drop(async_uffd);
        clone.unmap();
    }

    /// A job the dispatcher holds while the queue is full is planned again when a REMOVE is
    /// read in the wait: the given-back page is left out, not re-stamped and copied. One
    /// worker, a queued REMOVE on region page 7 that makes the worker's first copy wait for
    /// the generation, four jobs filling the queue, then page 7 is dispatched: the wait for
    /// room reads the REMOVE, and page 7 must not become resident.
    #[tokio::test]
    async fn a_job_held_while_a_remove_is_read_is_replanned_against_it() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (clone, uffd) =
            FaultAroundClone::with_features(0, 0, 16, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let gate = Arc::new(ReplayGate::default());
        let snapshot = match &clone.source {
            PageSource::Copy { mmap, .. } => Arc::clone(mmap),
            PageSource::Minor { .. } => unreachable!(),
        };
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let ctx = clone.ctx_with_gate(&gate);
        let mut state = clone.state();
        let mut workers = ReplayPool::start(1, snapshot)
            .expect("starting a replay pool")
            .lane(async_uffd.get_ref(), "held-job", PAGE, &gate)
            .expect("opening a lane");
        let balloon = clone.inflate(async_uffd.get_ref(), 7);
        let job = |page: usize| ReplayJob {
            runs: vec![ReplayRun {
                host_addr: clone.region_addr(page),
                file_offset: (page * PAGE) as u64,
                len: PAGE,
            }],
            generation: gate.generation(),
        };
        // The worker takes page 0 and waits on its refused copy; pages 1 to 4 fill the queue.
        for page in 0..=ReplayWorkers::QUEUE_PER_WORKER {
            let deadline = std::time::Instant::now() + MAX_PARKED_WAIT / 2;
            loop {
                match workers.try_submit(job(page)) {
                    Ok(()) => break,
                    Err(_) => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the worker never took its first job"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }
        assert!(
            workers.try_submit(job(5)).is_err(),
            "the queue must be full before the held job is dispatched"
        );
        workers.collect();
        assert_eq!(
            workers.populated, 0,
            "nothing is copied while the REMOVE is unread"
        );
        // Page 7 is planned onto the pending job, then flushed into the full queue.
        workers
            .dispatch_run(
                &ctx,
                &async_uffd,
                &mut state,
                clone.region_addr(7),
                (7 * PAGE) as u64,
                PAGE,
            )
            .await
            .expect("planning the held job");
        assert_eq!(
            workers.pending.len(),
            1,
            "the held job is pending, not submitted"
        );
        workers
            .flush(&ctx, &async_uffd, &mut state)
            .await
            .expect("flushing the held job");
        assert_eq!(
            state.given_back.events, 1,
            "the wait for room read the REMOVE"
        );
        balloon.join().expect("the balloon thread");
        let tally = workers
            .finish(&ctx, &async_uffd, &mut state)
            .await
            .expect("finishing the workers");
        // The five jobs planned before the REMOVE come back stale and finish leaves them to
        // demand paging; the held job's page must not be resident.
        assert_eq!(
            clone.resident_region_pages(),
            Vec::<usize>::new(),
            "the held job was copied although its page was given back while it waited"
        );
        assert_eq!(
            tally.dispatched,
            (ReplayWorkers::QUEUE_PER_WORKER + 1) as u64
        );
        assert_eq!(tally.requeued, (ReplayWorkers::QUEUE_PER_WORKER + 1) as u64);
        drop(async_uffd);
        clone.unmap();
    }

    /// A demand fault the kernel refuses while a REMOVE is unread is parked, and the handler
    /// retries it as soon as the REMOVE is read. While it waits for room in the workers'
    /// queue the handler is still the one serving faults, so the retry happens inside the
    /// wait, not when the wait ends: a vCPU asleep in a parked fault must not wait behind the
    /// queued jobs. A reader faults on page 9, then a REMOVE on page 7 is queued behind the
    /// fault, the queue fills behind a copy the REMOVE refuses, and the flush of a held job
    /// waits for room: its drain parks the fault, reads the REMOVE and must retry the fault
    /// before it returns.
    #[tokio::test]
    async fn a_fault_parked_while_the_handler_waits_for_room_is_retried_in_the_wait() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (clone, uffd) =
            FaultAroundClone::with_features(0, 0, 16, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let gate = Arc::new(ReplayGate::default());
        let snapshot = match &clone.source {
            PageSource::Copy { mmap, .. } => Arc::clone(mmap),
            PageSource::Minor { .. } => unreachable!(),
        };
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let ctx = clone.ctx_with_gate(&gate);
        let mut state = clone.state();
        let mut workers = ReplayPool::start(1, snapshot)
            .expect("starting a replay pool")
            .lane(async_uffd.get_ref(), "parked-in-wait", PAGE, &gate)
            .expect("opening a lane");
        // Two REMOVEs with the fault between them: the drain reads the first, then the
        // fault, whose copy the kernel refuses while the second is unread, so the fault is
        // parked; then the second. Each balloon thread sleeps with its event queued.
        let balloon_a = clone.inflate_queued(7);
        let reader = FaultingReader::spawn(clone.region_addr(9));
        reader.wait_until_asleep();
        let balloon_b = clone.inflate_queued(6);
        let job = |page: usize| ReplayJob {
            runs: vec![ReplayRun {
                host_addr: clone.region_addr(page),
                file_offset: (page * PAGE) as u64,
                len: PAGE,
            }],
            generation: gate.generation(),
        };
        for page in 0..=ReplayWorkers::QUEUE_PER_WORKER {
            let deadline = std::time::Instant::now() + MAX_PARKED_WAIT / 2;
            loop {
                match workers.try_submit(job(page)) {
                    Ok(()) => break,
                    Err(_) => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the worker never took its first job"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }
        assert!(
            workers.try_submit(job(5)).is_err(),
            "the queue must be full before the held job is flushed"
        );
        // Page 8 is held and flushed into the full queue: the wait for room drains.
        workers
            .dispatch_run(
                &ctx,
                &async_uffd,
                &mut state,
                clone.region_addr(8),
                (8 * PAGE) as u64,
                PAGE,
            )
            .await
            .expect("planning the held job");
        workers
            .flush(&ctx, &async_uffd, &mut state)
            .await
            .expect("flushing the held job");
        assert_eq!(
            state.given_back.events, 2,
            "the wait for room read both REMOVEs"
        );
        assert!(state.fault_count >= 1, "the wait for room read the fault");
        // The retry that resolves the fault happens inside the handler's waits (for room,
        // then for the last outcomes), or not at all: nothing after `finish` retries it.
        let tally = workers
            .finish(&ctx, &async_uffd, &mut state)
            .await
            .expect("finishing the workers");
        let (got, _) = reader.finish(
            "the fault parked in the wait for room was not retried inside the handler's waits",
        );
        assert_eq!(got, 10, "page 9 holds the snapshot's byte");
        assert!(state.parked_faults.is_empty(), "nothing stays parked");
        balloon_a.join().expect("the first balloon thread");
        balloon_b.join().expect("the second balloon thread");
        assert!(
            clone.resident_region_pages().contains(&8),
            "the held job was planned again and copied"
        );
        assert_eq!(tally.requeued, (ReplayWorkers::QUEUE_PER_WORKER + 1) as u64);
        drop(async_uffd);
        clone.unmap();
    }

    /// One long run is planned in pieces, and a flush between two of them can read a REMOVE
    /// that covers a piece still to come. The pieces after the flush carry the generation the
    /// run was planned under, so the flush that submits them plans them again and leaves the
    /// given-back page out; stamping them with the generation read after the flush would send
    /// the given-back page to a worker. The queue is filled behind a copy the queued REMOVE
    /// refuses, then one run of 2,040 pages, 128 pieces and two jobs, is dispatched over the
    /// REMOVE's page.
    #[tokio::test]
    async fn the_pieces_of_a_run_after_a_flush_that_read_a_remove_are_planned_again() {
        const PAGE: usize = FaultAroundClone::PAGE;
        const REGION_PAGES: usize = 2048;
        const GIVEN_BACK: usize = 1500;
        let (clone, uffd) = FaultAroundClone::with_features(
            0,
            0,
            REGION_PAGES,
            userfaultfd::FeatureFlags::EVENT_REMOVE,
        );
        let gate = Arc::new(ReplayGate::default());
        let snapshot = match &clone.source {
            PageSource::Copy { mmap, .. } => Arc::clone(mmap),
            PageSource::Minor { .. } => unreachable!(),
        };
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let ctx = clone.ctx_with_gate(&gate);
        let mut state = clone.state();
        let mut workers = ReplayPool::start(1, snapshot)
            .expect("starting a replay pool")
            .lane(async_uffd.get_ref(), "long-run", PAGE, &gate)
            .expect("opening a lane");
        let balloon = clone.inflate_queued(GIVEN_BACK);
        let job = |page: usize| ReplayJob {
            runs: vec![ReplayRun {
                host_addr: clone.region_addr(page),
                file_offset: (page * PAGE) as u64,
                len: PAGE,
            }],
            generation: gate.generation(),
        };
        for page in 0..=ReplayWorkers::QUEUE_PER_WORKER {
            let deadline = std::time::Instant::now() + MAX_PARKED_WAIT / 2;
            loop {
                match workers.try_submit(job(page)) {
                    Ok(()) => break,
                    Err(_) => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the worker never took its first job"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }
        assert!(
            workers.try_submit(job(5)).is_err(),
            "the queue must be full before the long run is dispatched"
        );
        // Pages 8 through 2047: the first job's flush waits for room and reads the REMOVE.
        workers
            .dispatch_run(
                &ctx,
                &async_uffd,
                &mut state,
                clone.region_addr(8),
                (8 * PAGE) as u64,
                (REGION_PAGES - 8) * PAGE,
            )
            .await
            .expect("dispatching the long run");
        assert_eq!(state.given_back.events, 1, "the flush read the REMOVE");
        assert!(gate.generation() > 0);
        balloon.join().expect("the balloon thread");
        let tally = workers
            .finish(&ctx, &async_uffd, &mut state)
            .await
            .expect("finishing the workers");
        let resident = clone.resident_region_pages();
        assert!(
            !resident.contains(&GIVEN_BACK),
            "a piece planned before the REMOVE was read was copied over the given-back page"
        );
        assert!(
            resident.contains(&(GIVEN_BACK - 1)) && resident.contains(&(GIVEN_BACK + 1)),
            "the pieces around the given-back page were copied"
        );
        assert!(
            resident.contains(&8) && resident.contains(&(REGION_PAGES - 1)),
            "the run's ends were copied"
        );
        assert!(tally.dispatched >= 2, "the run took at least two jobs");
        drop(async_uffd);
        clone.unmap();
    }

    /// A copy the kernel refuses because a REMOVE is queued and unread is retried until the
    /// refusal clears, not only until the generation moves: the read of that REMOVE lets the
    /// balloon thread finish, which clears `mmap_changing` a moment later with no further
    /// generation change, and a job planned after the read must still be copied. The REMOVE
    /// is read here without the handler, so the generation never moves; the worker's copy must
    /// land all the same, well inside MAX_PARKED_WAIT.
    #[tokio::test]
    async fn a_refused_copy_is_retried_until_the_remove_behind_it_clears() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (clone, uffd) =
            FaultAroundClone::with_features(0, 0, 16, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let gate = Arc::new(ReplayGate::default());
        let snapshot = match &clone.source {
            PageSource::Copy { mmap, .. } => Arc::clone(mmap),
            PageSource::Minor { .. } => unreachable!(),
        };
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let ctx = clone.ctx_with_gate(&gate);
        let mut state = clone.state();
        let mut workers = ReplayPool::start(1, snapshot)
            .expect("starting a replay pool")
            .lane(async_uffd.get_ref(), "refused-retry", PAGE, &gate)
            .expect("opening a lane");
        let balloon = clone.inflate_queued(7);
        let started = std::time::Instant::now();
        workers
            .try_submit(ReplayJob {
                runs: vec![ReplayRun {
                    host_addr: clone.region_addr(8),
                    file_offset: (8 * PAGE) as u64,
                    len: PAGE,
                }],
                generation: gate.generation(),
            })
            .expect("room in an empty queue");
        // The worker's copy is refused while the REMOVE is unread. Read it here, as a drain
        // that recorded nothing would: the balloon thread finishes and the refusal clears.
        std::thread::sleep(Duration::from_millis(20));
        workers.collect();
        assert_eq!(
            workers.populated, 0,
            "nothing is copied while the REMOVE is unread"
        );
        match async_uffd.get_ref().read_event() {
            Ok(Some(userfaultfd::Event::Remove { .. })) => {}
            other => panic!("expected the REMOVE event, read {other:?}"),
        }
        balloon.join().expect("the balloon thread");
        let tally = workers
            .finish(&ctx, &async_uffd, &mut state)
            .await
            .expect("finishing the workers");
        let took = started.elapsed();
        assert_eq!(
            clone.resident_region_pages(),
            vec![8],
            "the refused copy was not retried once the REMOVE behind it was read"
        );
        assert_eq!(tally.refused, 0, "the job was not given up");
        assert!(
            took < MAX_PARKED_WAIT,
            "the copy landed only after the worker's wait expired ({took:?})"
        );
        assert_eq!(gate.generation(), 0, "the generation never moved");
        drop(async_uffd);
        clone.unmap();
    }

    /// fcvm#3108: a clone that the pool of 2 MiB pages could not hold ended with "Copy failed".
    #[test]
    fn a_failed_copy_names_its_cause() {
        let failed = |errno: i32, page_size| {
            let error = userfaultfd::Error::PartiallyCopied(-(errno as isize) as usize);
            copy_failed(&error, page_size).to_string()
        };
        let short = failed(libc::ENOMEM, HUGE_PAGE_2M);
        assert!(short.contains("vm.nr_hugepages"), "{short}");
        for (errno, page_size) in [(libc::ENOMEM, 4096), (libc::EFAULT, HUGE_PAGE_2M)] {
            let other = failed(errno, page_size);
            assert!(!other.contains("vm.nr_hugepages"), "{other}");
            assert!(other.contains(&format!("os error {errno}")), "{other}");
        }
    }

    /// fcvm#3108: eight clones on 2 MiB pages used up the pool, and each then faulted on one
    /// page 70,000 times a second for as long as it ran. The kernel answers a copy that finds
    /// no free page with EEXIST, which was taken for a page that is there.
    ///
    /// Every page size of this host whose pool has no free page is tried, so the test sets up
    /// no pool and takes no page from another test. The kernel's answer depends on the size.
    /// On arm64 (7.0) it is EEXIST for 32 MiB pages, as it was for the clones' 2 MiB ones, and
    /// ENOMEM for 64 KiB and 1 GiB ones. So where only the 1 GiB pool is empty, as on an
    /// x86_64 host with 2 MiB pages set aside, this passes without the check too.
    ///
    /// RED without the check: "an empty pool of 33554432 byte pages was reported as
    /// AlreadyPresent".
    #[test]
    fn a_copy_that_finds_the_page_pool_empty_fails_and_does_not_count_as_there() {
        let read = |path: std::path::PathBuf| -> usize {
            std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
                .trim()
                .parse()
                .expect("a number of pages")
        };
        let mut sizes: Vec<usize> = std::fs::read_dir("/sys/kernel/mm/hugepages")
            .expect("this host has no hugetlb pages")
            .filter_map(|entry| {
                let entry = entry.unwrap();
                let empty = read(entry.path().join("free_hugepages")) == 0
                    && read(entry.path().join("nr_overcommit_hugepages")) == 0;
                let name = entry.file_name().into_string().unwrap();
                let kib = name.strip_prefix("hugepages-")?.strip_suffix("kB")?;
                empty.then(|| kib.parse::<usize>().unwrap() << 10)
            })
            .collect();
        sizes.sort();
        assert!(!sizes.is_empty(), "every hugetlb pool here has free pages");
        for page_size in sizes {
            a_copy_into_an_empty_pool_fails(page_size);
        }
    }

    fn a_copy_into_an_empty_pool_fails(page_size: usize) {
        let map = |flags: libc::c_int| {
            // SAFETY: a fresh anonymous mapping, unmapped with the process.
            let at = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    page_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | flags,
                    -1,
                    0,
                )
            };
            let error = std::io::Error::last_os_error();
            assert_ne!(at, libc::MAP_FAILED, "mapping {page_size} bytes: {error}");
            at
        };
        let guest = map(libc::MAP_HUGETLB
            | ((page_size.trailing_zeros() as libc::c_int) << libc::MAP_HUGE_SHIFT));
        // SAFETY: `page_size` bytes mapped above, which nothing writes.
        let source = unsafe { std::slice::from_raw_parts(map(0) as *const u8, page_size) };
        let uffd = userfaultfd::UffdBuilder::new()
            .user_mode_only(true)
            .non_blocking(true)
            .create()
            .expect("creating a userfaultfd");
        uffd.register(guest, page_size).expect("registering");

        let gate = ReplayGate::default();
        // The second is another vCPU's fault on the page, which must not be woken either.
        for fault in ["first", "second"] {
            match copy_page(
                &uffd,
                "empty-pool",
                &gate,
                source,
                guest as usize,
                0,
                page_size,
                false,
            ) {
                Err(error) => assert!(
                    format!("{error:#}").contains(&format!("os error {}", libc::ENOMEM)),
                    "{page_size} bytes, the {fault} fault: {error:#}"
                ),
                Ok(FaultOutcome::AlreadyPresent) => {
                    panic!("an empty pool of {page_size} byte pages was reported as AlreadyPresent")
                }
                Ok(_) => panic!("the {fault} copy found a page in an empty pool"),
            }
        }
    }

    /// A page that is there is still told from one that is not: only a hole takes the marker.
    #[test]
    fn a_page_that_is_there_takes_no_poison_marker() {
        const PAGE: usize = 4096;
        let (addr, uffd) = missing_guest_memory(2 * PAGE, userfaultfd::FeatureFlags::empty());
        let snapshot = vec![0xA5u8; PAGE];
        // SAFETY: `snapshot` outlives the ioctl; `addr` is a registered page.
        unsafe { uffd.copy(snapshot.as_ptr().cast(), addr as *mut _, PAGE, false) }
            .expect("filling the first page");
        let gate = ReplayGate::default();
        assert!(gate.is_there(&uffd, addr, PAGE).expect("the filled page"));
        assert!(gate.pool_had_a_page(PAGE).is_ok());
        assert!(!gate.is_there(&uffd, addr + PAGE, PAGE).expect("the hole"));
        // The clone has failed also when its VMM's exit is seen before the refused copy.
        let failed = gate.pool_had_a_page(PAGE).unwrap_err();
        assert!(format!("{failed:#}").contains("copying a page failed"));
    }

    /// A hugetlb clone's page is 2 MiB, and `UFFDIO_COPY` takes a destination and a length
    /// aligned to the registered page, so the cursor's pieces are at least one page: a 64 KiB
    /// piece of a 2 MiB page would be refused with EINVAL, retried for MAX_PARKED_WAIT and
    /// then left to demand paging, for every job of the clone.
    #[test]
    fn the_cursor_cuts_a_hugepage_run_at_the_page() {
        const HUGE: usize = 2 * 1024 * 1024;
        let (clone, uffd) = FaultAroundClone::new(0, 0, 4);
        let ctx = clone.ctx();
        // Six hugepages, none given back: six pieces of one page each, not 192 of 64 KiB.
        let mut plain = PlainRuns::new(0x1000_0000, 0, 6 * HUGE);
        let mut pieces = Vec::new();
        while let Some(run) = plain.next(&RemovedPages::default(), HUGE) {
            pieces.push(run);
        }
        assert_eq!(
            pieces.iter().map(|run| run.len).collect::<Vec<_>>(),
            vec![HUGE; 6],
            "a hugepage run is cut at the page, never inside it"
        );
        assert!(
            pieces
                .iter()
                .all(|run| run.host_addr % HUGE == 0 && run.file_offset % HUGE as u64 == 0),
            "every piece starts at a page"
        );
        // Small pages keep the 64 KiB cap.
        let mut plain = PlainRuns::new(0, 0, 6 * HUGE);
        let mut small = 0usize;
        while let Some(run) = plain.next(&RemovedPages::default(), ctx.page_size) {
            assert_eq!(run.len, ReplayWorkers::COPY_BYTES);
            small += 1;
        }
        assert_eq!(small, 6 * HUGE / ReplayWorkers::COPY_BYTES);
        drop(uffd);
        clone.unmap();
    }

    /// The wait for room ends when a worker reports the VMM gone. A VMM that has exited sends
    /// no event and no worker signals room for it again, so a wait that watched only those
    /// never returned and the clone's task never ended. Here nothing is queued, so nothing
    /// signals room, and the VmGone arrives while the handler waits.
    #[tokio::test]
    async fn the_wait_for_room_ends_when_a_worker_finds_the_vmm_gone() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (clone, uffd) =
            FaultAroundClone::with_features(0, 0, 16, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let gate = Arc::new(ReplayGate::default());
        let snapshot = match &clone.source {
            PageSource::Copy { mmap, .. } => Arc::clone(mmap),
            PageSource::Minor { .. } => unreachable!(),
        };
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let ctx = clone.ctx_with_gate(&gate);
        let mut state = clone.state();
        let mut workers = ReplayPool::start(1, snapshot)
            .expect("starting a replay pool")
            .lane(async_uffd.get_ref(), "gone-in-wait", PAGE, &gate)
            .expect("opening a lane");
        let worker = workers.lane.results.clone();
        let (waited, ()) = tokio::time::timeout(Duration::from_secs(120), async {
            tokio::join!(
                workers.wait_for_room(&ctx, &async_uffd, &mut state),
                async {
                    tokio::task::yield_now().await;
                    worker
                        .send(ReplayOutcome::VmGone)
                        .expect("reporting the VMM gone");
                }
            )
        })
        .await
        .expect("the wait for room did not end after a worker reported the VMM gone");
        assert_eq!(
            waited.expect("waiting for room"),
            DrainOutcome::VmExited,
            "a worker reported the VMM gone"
        );
        assert!(workers.vm_gone);
        drop(workers);
        drop(async_uffd);
        clone.unmap();
    }

    /// The snapshot mapping a test clone's pool copies from.
    fn snapshot_of(clone: &FaultAroundClone) -> Arc<memmap2::Mmap> {
        match &clone.source {
            PageSource::Copy { mmap, .. } => Arc::clone(mmap),
            PageSource::Minor { .. } => unreachable!(),
        }
    }

    /// A job of one region page of `clone`, planned under `generation`.
    fn one_page_job(clone: &FaultAroundClone, page: usize, generation: u64) -> ReplayJob {
        ReplayJob {
            runs: vec![ReplayRun {
                host_addr: clone.region_addr(page),
                file_offset: (page * FaultAroundClone::PAGE) as u64,
                len: FaultAroundClone::PAGE,
            }],
            generation,
        }
    }

    /// Queue `job`, waiting for room while the pool's workers take what is queued.
    fn submit_when_room(workers: &mut ReplayWorkers, mut job: ReplayJob) {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            match workers.try_submit(job) {
                Ok(()) => return,
                Err(returned) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the lane's queue never had room"
                    );
                    job = returned;
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    /// A userfaultfd whose address space is gone, and the address of the page it registered: a
    /// child process makes it over one page of its own memory, sends it here and exits. A copy
    /// through it fails with ESRCH, as one into a clone whose VMM exited does.
    fn uffd_of_an_exited_process() -> (Uffd, usize) {
        use std::os::unix::io::{FromRawFd, IntoRawFd};
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
        // SAFETY: the child makes the userfaultfd, sends it and leaves with `_exit`; glibc's
        // fork leaves its allocator usable in the child.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
        if pid == 0 {
            let code = std::panic::catch_unwind(|| {
                let (base, uffd) = missing_guest_memory(
                    FaultAroundClone::PAGE,
                    userfaultfd::FeatureFlags::empty(),
                );
                let addr = (base as u64).to_le_bytes();
                i32::from(theirs.send_with_fd(&addr[..], uffd.as_raw_fd()).is_err())
            })
            .unwrap_or(2);
            // SAFETY: leaving the forked child without running the parent's destructors.
            unsafe { libc::_exit(code) };
        }
        drop(theirs);
        let mut addr = [0u8; 8];
        let (read, fd) = ours
            .recv_with_fd(&mut addr)
            .expect("receiving the userfaultfd");
        let mut status = 0;
        // SAFETY: reaping our own child.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "the child failed to send its userfaultfd: status {status}"
        );
        assert_eq!(read, 8);
        let fd = fd.expect("the child's userfaultfd");
        // SAFETY: the descriptor is the child's userfaultfd, now ours alone.
        let uffd = unsafe { Uffd::from_raw_fd(fd.into_raw_fd()) };
        (uffd, u64::from_le_bytes(addr) as usize)
    }

    /// Two clones of one server replay on one pool: the first clone starts it, the second
    /// starts no thread of its own, and both clones' copies run on the pool's threads. Each
    /// clone starting its own threads cost the server 1035 ms of lock wait per clone with
    /// 512 clones starting at once (sr3).
    #[tokio::test]
    async fn two_clones_replay_on_one_pool_and_start_no_threads() {
        const PAGE: usize = FaultAroundClone::PAGE;
        const REGION_PAGES: usize = 16 * ReplayWorkers::RUNS_PER_JOB;
        let (mut first, first_uffd) = FaultAroundClone::new(1, 0, REGION_PAGES);
        let (second, second_uffd) = FaultAroundClone::new(1, 0, REGION_PAGES);
        if let PageSource::Copy { replay, .. } = &mut first.source {
            *replay = ReplayPoolSlot::new(4);
        }
        let pool_of = |clone: &FaultAroundClone| match &clone.source {
            PageSource::Copy { replay, .. } => replay.pool.lock().unwrap().clone(),
            PageSource::Minor { .. } => unreachable!(),
        };
        // Every other page: single-page runs, 8 jobs of RUNS_PER_JOB for each clone.
        let mut recorded = PageSet::empty((first.file_pages * PAGE) as u64);
        for page in (0..REGION_PAGES).step_by(2) {
            recorded.insert_range((page * PAGE) as u64, PAGE as u64);
        }
        let recorded = Arc::new(recorded.by_first_touch());
        assert!(pool_of(&first).is_none(), "nothing has replayed yet");
        let mut started: Option<Arc<ReplayPool>> = None;
        for (clone, uffd) in [(&first, first_uffd), (&second, second_uffd)] {
            let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
            let gate = Arc::new(ReplayGate::default());
            // The second clone is served from the first one's source, as every clone of a
            // server is: its own memory, its own gate, the server's snapshot and pool.
            let ctx = VmContext {
                source: &first.source,
                ..clone.ctx_with_gate(&gate)
            };
            let mut state = clone.state();
            prefetch::populate_threads_seen().clear();
            let replayed = replay_working_set(&ctx, &async_uffd, Arc::clone(&recorded), &mut state)
                .await
                .expect("replay");
            assert!(replayed != Replay::Exited, "the clone is alive");
            assert_eq!(
                clone.resident_region_pages(),
                (0..REGION_PAGES).step_by(2).collect::<Vec<_>>(),
                "replay populated other than the recorded pages"
            );
            let pool = pool_of(&first).expect("the first replay started the server's pool");
            match &started {
                None => started = Some(Arc::clone(&pool)),
                Some(first_pool) => assert!(
                    Arc::ptr_eq(first_pool, &pool),
                    "the second clone started a pool of its own"
                ),
            }
            let threads = pool.thread_ids();
            assert_eq!(threads.len(), 4);
            let seen = prefetch::populate_threads_seen().ids();
            assert!(
                !seen.is_empty() && seen.iter().all(|id| threads.contains(id)),
                "a copy ran off the pool's threads: seen {seen:?}, pool {threads:?}"
            );
            drop(async_uffd);
        }
        first.unmap();
        second.unmap();
    }

    /// A REMOVE read on one clone makes that clone's queued job stale and leaves another
    /// clone's job on the same pool current: a job is checked against the generation of its
    /// own clone's gate. One pool thread, a job of each clone planned under generation 0,
    /// then the first clone's gate moves.
    #[tokio::test]
    async fn a_remove_on_one_clone_leaves_the_other_clones_jobs_current() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (moved, moved_uffd) = FaultAroundClone::new(1, 0, 8);
        let (other, other_uffd) = FaultAroundClone::new(1, 0, 8);
        let pool = ReplayPool::start(1, snapshot_of(&moved)).expect("starting a replay pool");
        let moved_uffd = register_uffd(moved_uffd).expect("registering the userfaultfd");
        let other_uffd = register_uffd(other_uffd).expect("registering the userfaultfd");
        let (moved_gate, other_gate) = (
            Arc::new(ReplayGate::default()),
            Arc::new(ReplayGate::default()),
        );
        let mut moved_lane = pool
            .lane(moved_uffd.get_ref(), "moved", PAGE, &moved_gate)
            .expect("opening a lane");
        let mut other_lane = pool
            .lane(other_uffd.get_ref(), "other", PAGE, &other_gate)
            .expect("opening a lane");
        // Hold the moved clone's gate as its handler would while it reads the REMOVE, so the
        // pool's thread cannot copy either job before the generation has moved.
        let reading = moved_gate.reading();
        moved_lane
            .try_submit(one_page_job(&moved, 3, 0))
            .expect("room in an empty queue");
        other_lane
            .try_submit(one_page_job(&other, 3, 0))
            .expect("room in an empty queue");
        moved_gate.removed();
        drop(reading);
        let mut moved_state = moved.state();
        let mut other_state = other.state();
        let moved_ctx = moved.ctx_with_gate(&moved_gate);
        let other_ctx = other.ctx_with_gate(&other_gate);
        let (moved_tally, other_tally) = tokio::time::timeout(Duration::from_secs(120), async {
            let moved_tally = moved_lane
                .finish(&moved_ctx, &moved_uffd, &mut moved_state)
                .await
                .expect("finishing the moved lane");
            let other_tally = other_lane
                .finish(&other_ctx, &other_uffd, &mut other_state)
                .await
                .expect("finishing the other lane");
            (moved_tally, other_tally)
        })
        .await
        .expect("a lane never got an outcome for its job");
        assert_eq!(
            (moved_tally.requeued, moved_tally.populated),
            (1, 0),
            "the moved clone's job must come back stale and copy nothing"
        );
        assert_eq!(moved.resident_region_pages(), Vec::<usize>::new());
        assert_eq!(
            (other_tally.requeued, other_tally.populated),
            (0, PAGE as u64),
            "the other clone's job was planned under its own current generation"
        );
        assert_eq!(other.resident_region_pages(), vec![3]);
        assert_eq!(other.byte(3), 4);
        drop((moved_uffd, other_uffd));
        moved.unmap();
        other.unmap();
    }

    /// A clone whose replay ends with jobs still queued (its VMM exited, or its handler
    /// failed) takes them out of the pool: none of them is copied, its lane and the
    /// userfaultfd it duplicated go once the worker inside its job lets go, and that worker
    /// moves on to another clone's job at once. One pool thread held in a refused copy behind
    /// the first clone's unread REMOVE, its queue full behind it, then its lane is dropped
    /// and the second clone queues a job.
    #[tokio::test]
    async fn a_clone_that_exits_with_jobs_queued_leaves_the_pool_serving_others() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (gone, gone_uffd) =
            FaultAroundClone::with_features(0, 0, 16, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let (other, other_uffd) = FaultAroundClone::new(0, 0, 16);
        let pool = ReplayPool::start(1, snapshot_of(&gone)).expect("starting a replay pool");
        let gone_uffd = register_uffd(gone_uffd).expect("registering the userfaultfd");
        let other_uffd = register_uffd(other_uffd).expect("registering the userfaultfd");
        let gone_gate = Arc::new(ReplayGate::default());
        let other_gate = Arc::new(ReplayGate::default());
        let gone_ctx = gone.ctx_with_gate(&gone_gate);
        let mut gone_state = gone.state();
        let mut gone_lane = pool
            .lane(gone_uffd.get_ref(), "gone", PAGE, &gone_gate)
            .expect("opening a lane");
        let mut other_lane = pool
            .lane(other_uffd.get_ref(), "other", PAGE, &other_gate)
            .expect("opening a lane");
        let balloon = gone.inflate_queued(7);
        // The thread takes page 0 and retries its refused copy; pages 1 to 4 fill the queue.
        for page in 0..=ReplayWorkers::QUEUE_PER_WORKER {
            submit_when_room(&mut gone_lane, one_page_job(&gone, page, 0));
        }
        assert_eq!(
            pool.shared.lock().lanes[&gone_lane.lane.id].jobs.len(),
            ReplayWorkers::QUEUE_PER_WORKER,
            "the queue is full behind the job in the thread"
        );
        let lane = Arc::downgrade(&gone_lane.lane);
        let gone_id = gone_lane.lane.id;
        let dropped = std::time::Instant::now();
        drop(gone_lane);
        {
            let state = pool.shared.lock();
            assert!(
                !state.lanes.contains_key(&gone_id) && state.lanes.len() == 1,
                "the dropped lane and its queued jobs must leave the pool"
            );
        }
        other_lane
            .try_submit(one_page_job(&other, 2, 0))
            .expect("room in an empty queue");
        let mut other_state = other.state();
        let other_ctx = other.ctx_with_gate(&other_gate);
        let tally = tokio::time::timeout(
            Duration::from_secs(120),
            other_lane.finish(&other_ctx, &other_uffd, &mut other_state),
        )
        .await
        .expect("the other clone's job was never copied: the pool lost its thread")
        .expect("finishing the other lane");
        let took = dropped.elapsed();
        assert_eq!(tally.populated, PAGE as u64);
        assert_eq!(other.resident_region_pages(), vec![2]);
        assert!(
            took < MAX_PARKED_WAIT / 2,
            "the other clone's job waited {took:?}: the thread kept retrying a dropped clone's refused copy"
        );
        assert!(
            lane.upgrade().is_none(),
            "the dropped clone's lane, and its userfaultfd, outlived the job the thread was in"
        );
        // Read the REMOVE and let the balloon finish: nothing of the dropped clone's was copied.
        drain_if_readable(gone_uffd.get_ref(), &gone_ctx, &mut gone_state)
            .expect("reading the REMOVE");
        balloon.join().expect("the balloon thread");
        assert_eq!(
            gone.resident_region_pages(),
            Vec::<usize>::new(),
            "a dropped clone's job was copied"
        );
        drop((gone_uffd, other_uffd));
        gone.unmap();
        other.unmap();
    }

    /// A worker that finds one clone's VMM gone reports it on that clone's lane and keeps
    /// serving: a pool thread that exited there would leave every other clone waiting for a
    /// copy nobody makes. One pool thread, a job into an exited process, then a live clone's.
    #[tokio::test]
    async fn a_vm_gone_does_not_cost_the_pool_a_thread() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (live, live_uffd) = FaultAroundClone::new(0, 0, 8);
        let (gone_uffd, gone_addr) = uffd_of_an_exited_process();
        let pool = ReplayPool::start(1, snapshot_of(&live)).expect("starting a replay pool");
        let gone_uffd = register_uffd(gone_uffd).expect("registering the userfaultfd");
        let live_uffd = register_uffd(live_uffd).expect("registering the userfaultfd");
        let (gone_gate, live_gate) = (
            Arc::new(ReplayGate::default()),
            Arc::new(ReplayGate::default()),
        );
        let mut gone_lane = pool
            .lane(gone_uffd.get_ref(), "gone", PAGE, &gone_gate)
            .expect("opening a lane");
        let mut live_lane = pool
            .lane(live_uffd.get_ref(), "live", PAGE, &live_gate)
            .expect("opening a lane");
        gone_lane
            .try_submit(ReplayJob {
                runs: vec![ReplayRun {
                    host_addr: gone_addr,
                    file_offset: 0,
                    len: PAGE,
                }],
                generation: 0,
            })
            .expect("room in an empty queue");
        let gone_outcome = tokio::time::timeout(Duration::from_secs(120), gone_lane.results.recv())
            .await
            .expect("no outcome for the job into the exited process");
        assert!(
            matches!(gone_outcome, Some(ReplayOutcome::VmGone)),
            "a copy into an exited process is reported VmGone"
        );
        live_lane
            .try_submit(one_page_job(&live, 5, 0))
            .expect("room in an empty queue");
        let mut live_state = live.state();
        let live_ctx = live.ctx_with_gate(&live_gate);
        let tally = tokio::time::timeout(
            Duration::from_secs(120),
            live_lane.finish(&live_ctx, &live_uffd, &mut live_state),
        )
        .await
        .expect("the live clone's job was never copied: the pool lost its thread")
        .expect("finishing the live lane");
        assert_eq!(tally.populated, PAGE as u64);
        assert_eq!(live.resident_region_pages(), vec![5]);
        drop(gone_lane);
        drop((gone_uffd, live_uffd));
        live.unmap();
    }

    /// Workers take jobs round-robin between clones: a clone that queues one job after
    /// another clone queued four waits behind one of them, not all four. Taken here straight
    /// from a pool with no threads, so the order is the pool's alone.
    #[test]
    fn the_pool_takes_jobs_round_robin_between_clones() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (first, first_uffd) = FaultAroundClone::new(0, 0, 8);
        let (second, second_uffd) = FaultAroundClone::new(0, 0, 8);
        let pool = Arc::new(ReplayPool {
            shared: Arc::new(PoolShared {
                state: std::sync::Mutex::new(PoolState::default()),
                wake: std::sync::Condvar::new(),
                snapshot: snapshot_of(&first),
                lane_jobs: 8,
            }),
            handles: Vec::new(),
        });
        let gate = Arc::new(ReplayGate::default());
        let mut first_lane = pool
            .lane(&first_uffd, "first", PAGE, &gate)
            .expect("opening a lane");
        let mut second_lane = pool
            .lane(&second_uffd, "second", PAGE, &gate)
            .expect("opening a lane");
        for page in 0..4 {
            first_lane
                .try_submit(one_page_job(&first, page, 0))
                .expect("room");
        }
        second_lane
            .try_submit(one_page_job(&second, 0, 0))
            .expect("room");
        let order: Vec<&str> = (0..5)
            .map(|_| {
                let (lane, _) = pool.shared.next_job().expect("a queued job");
                if lane.id == first_lane.lane.id {
                    "first"
                } else {
                    "second"
                }
            })
            .collect();
        assert_eq!(
            order,
            ["first", "second", "first", "first", "first"],
            "the second clone's job must be taken right after the first clone's first job"
        );
        drop((first_lane, second_lane, first_uffd, second_uffd));
        first.unmap();
        second.unmap();
    }

    /// A job that panics is reported refused, its runs left to demand paging, and the thread
    /// takes the next job: a pool thread lost to a panic would leave every handler waiting for
    /// outcomes nobody sends.
    #[tokio::test]
    async fn a_panicking_job_is_reported_and_the_thread_stays() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (clone, uffd) = FaultAroundClone::new(0, 0, 8);
        let pool = ReplayPool::start(1, snapshot_of(&clone)).expect("starting a replay pool");
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let gate = Arc::new(ReplayGate::default());
        let mut lane = pool
            .lane(async_uffd.get_ref(), "panics", PAGE, &gate)
            .expect("opening a lane");
        lane.try_submit(ReplayJob {
            runs: vec![ReplayRun {
                host_addr: clone.region_addr(1),
                file_offset: PANICKING_RUN,
                len: PAGE,
            }],
            generation: 0,
        })
        .expect("room in an empty queue");
        lane.try_submit(one_page_job(&clone, 4, 0)).expect("room");
        let mut state = clone.state();
        let ctx = clone.ctx_with_gate(&gate);
        let tally = tokio::time::timeout(
            Duration::from_secs(120),
            lane.finish(&ctx, &async_uffd, &mut state),
        )
        .await
        .expect("the job after the panic was never copied: the pool lost its thread")
        .expect("finishing the lane");
        assert_eq!((tally.refused, tally.populated), (1, PAGE as u64));
        assert_eq!(clone.resident_region_pages(), vec![4]);
        drop(async_uffd);
        clone.unmap();
    }

    /// The gate keeps the handler's read apart from a worker's copy: `reading` waits for the
    /// copy in flight, and a copy that arrives while the handler reads waits for the read.
    #[test]
    fn the_gate_keeps_a_read_apart_from_a_copy_in_flight() {
        let gate = Arc::new(ReplayGate::default());
        // A worker holds the gate across a copy; the handler's read must wait for it.
        let (copying_tx, copying_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let worker = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                let copying = gate.copying();
                copying_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                drop(copying);
            })
        };
        copying_rx.recv().unwrap();
        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let handler = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                let reading = gate.reading();
                read_tx.send(std::time::Instant::now()).unwrap();
                std::thread::sleep(Duration::from_millis(50));
                drop(reading);
            })
        };
        assert!(
            read_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "the handler read while a copy was in flight"
        );
        let released = std::time::Instant::now();
        release_tx.send(()).unwrap();
        let read_at = read_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the read proceeds once the copy is done");
        assert!(
            read_at >= released,
            "the read came before the copy finished"
        );
        // While the handler reads, a worker's copy waits for the read to end.
        let copy_at = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                let copying = gate.copying();
                let at = std::time::Instant::now();
                drop(copying);
                at
            })
        }
        .join()
        .unwrap();
        assert!(
            copy_at.duration_since(read_at) >= Duration::from_millis(50),
            "a copy was made while the handler was reading"
        );
        worker.join().unwrap();
        handler.join().unwrap();
        assert_eq!(gate.copiers(), 0);
        assert!(!gate.is_reading());
    }

    fn thread_cpu_time() -> Duration {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid writable `timespec` for the calling thread's CPU clock.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        assert_eq!(rc, 0, "clock_gettime(CLOCK_THREAD_CPUTIME_ID) failed");
        Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    }

    /// Waiting on `ReplayGate::copying()` or `ReplayGate::reading()` must park the thread
    /// instead of spinning in user space while the holder is in a blocking syscall or sleep.
    /// Before this fix, spinning burned ~25-28 CPU-ms/start (13-14% of a 192-core host).
    #[test]
    fn replay_gate_parks_instead_of_spinning_under_contention() {
        let gate = Arc::new(ReplayGate::default());
        let hold = Duration::from_millis(120);

        // Direction 1: copier waits while handler holds `reading()`. Holder waits until the
        // contender sets `COPIERS_WAITING` before starting the 120 ms hold so scheduler delay
        // between threads cannot shrink the measured wait window.
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                let guard = gate.reading();
                tx.send(()).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut parked = false;
                while std::time::Instant::now() < deadline {
                    if gate.state.load(Ordering::Acquire) & ReplayGate::COPIERS_WAITING != 0 {
                        parked = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                if parked {
                    std::thread::sleep(hold);
                }
                drop(guard);
                assert!(parked, "copier never set COPIERS_WAITING within 5 s");
            })
        };
        rx.recv().unwrap();
        let cpu0 = thread_cpu_time();
        let wall0 = std::time::Instant::now();
        let c = gate.copying();
        let copier_wall = wall0.elapsed();
        let copier_cpu = thread_cpu_time().saturating_sub(cpu0);
        drop(c);
        reader.join().unwrap();
        assert!(
            copier_wall >= Duration::from_millis(100),
            "copier did not wait for the full hold ({copier_wall:?})"
        );
        assert!(
            copier_cpu < Duration::from_millis(20),
            "copier spun instead of parking: wall={copier_wall:?}, thread_cpu={copier_cpu:?}"
        );

        // Direction 2: handler waits in `reading()` while a copier holds `copying()`.
        let (tx2, rx2) = std::sync::mpsc::channel();
        let copier = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                let guard = gate.copying();
                tx2.send(()).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut parked = false;
                while std::time::Instant::now() < deadline {
                    if gate.state.load(Ordering::Acquire) & ReplayGate::READER_WAITING != 0 {
                        parked = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                if parked {
                    std::thread::sleep(hold);
                }
                drop(guard);
                assert!(parked, "reader never set READER_WAITING within 5 s");
            })
        };
        rx2.recv().unwrap();
        let cpu1 = thread_cpu_time();
        let wall1 = std::time::Instant::now();
        let r = gate.reading();
        let reader_wall = wall1.elapsed();
        let reader_cpu = thread_cpu_time().saturating_sub(cpu1);
        drop(r);
        copier.join().unwrap();
        assert!(
            reader_wall >= Duration::from_millis(100),
            "reader did not wait for the full hold ({reader_wall:?})"
        );
        assert!(
            reader_cpu < Duration::from_millis(20),
            "reader spun instead of parking: wall={reader_wall:?}, thread_cpu={reader_cpu:?}"
        );
    }

    /// Exhaustively verify mutual exclusion, deadlock freedom, and wake-bitset soundness of
    /// `ReplayGate`'s packed `AtomicU32` + `FUTEX_WAIT_BITSET_PRIVATE` state machine across
    /// every reachable atomic interleaving of 2 readers and 2 copiers (including ABA races on
    /// `COPIERS_WAITING` and preemptions between CAS and futex sleep/wake).
    #[test]
    fn prove_replay_gate_futex_protocol_exhaustively() {
        const READING: u32 = ReplayGate::READING;
        const READER_WAITING: u32 = ReplayGate::READER_WAITING;
        const COPIERS_WAITING: u32 = ReplayGate::COPIERS_WAITING;
        const COPIER_MASK: u32 = ReplayGate::COPIER_MASK;

        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        enum ReaderPc {
            Idle,
            WantReading,
            AboutToWaitCopierBit(u32),
            ParkedCopierBit,
            WaitCopiersZero,
            AboutToWaitReaderBit(u32),
            ParkedReaderBit,
            Holding,
            DropNeedsWake,
            Done,
        }

        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        enum CopierPc {
            Idle,
            WantCopying,
            AboutToWaitCopierBit(u32),
            ParkedCopierBit,
            Holding,
            DropNeedsWake,
            Done,
        }

        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        struct World {
            state: u32,
            readers: [ReaderPc; 2],
            copiers: [CopierPc; 2],
        }

        fn wake_copier_bit(w: &mut World) {
            for r in &mut w.readers {
                if *r == ReaderPc::ParkedCopierBit {
                    *r = ReaderPc::WantReading;
                }
            }
            for c in &mut w.copiers {
                if *c == CopierPc::ParkedCopierBit {
                    *c = CopierPc::WantCopying;
                }
            }
        }

        fn wake_reader_bit(w: &mut World) {
            for r in &mut w.readers {
                if *r == ReaderPc::ParkedReaderBit {
                    *r = ReaderPc::WaitCopiersZero;
                }
            }
        }

        fn step_reader(w: &World, i: usize) -> Option<World> {
            let mut n = *w;
            match w.readers[i] {
                ReaderPc::Idle => n.readers[i] = ReaderPc::WantReading,
                ReaderPc::WantReading => {
                    let s = n.state;
                    if s & READING == 0 {
                        n.state = s | READING;
                        n.readers[i] = ReaderPc::WaitCopiersZero;
                    } else if s & COPIERS_WAITING == 0 {
                        n.state = s | COPIERS_WAITING;
                        n.readers[i] = ReaderPc::AboutToWaitCopierBit(s | COPIERS_WAITING);
                    } else {
                        n.readers[i] = ReaderPc::AboutToWaitCopierBit(s);
                    }
                }
                ReaderPc::AboutToWaitCopierBit(exp) => {
                    if n.state == exp {
                        n.readers[i] = ReaderPc::ParkedCopierBit;
                    } else {
                        // Kernel returns EAGAIN immediately; caller loops.
                        n.readers[i] = ReaderPc::WantReading;
                    }
                }
                ReaderPc::WaitCopiersZero => {
                    let s = n.state;
                    if s & COPIER_MASK == 0 {
                        n.readers[i] = ReaderPc::Holding;
                    } else if s & READER_WAITING == 0 {
                        n.state = s | READER_WAITING;
                        n.readers[i] = ReaderPc::AboutToWaitReaderBit(s | READER_WAITING);
                    } else {
                        n.readers[i] = ReaderPc::AboutToWaitReaderBit(s);
                    }
                }
                ReaderPc::AboutToWaitReaderBit(exp) => {
                    if n.state == exp {
                        n.readers[i] = ReaderPc::ParkedReaderBit;
                    } else {
                        n.readers[i] = ReaderPc::WaitCopiersZero;
                    }
                }
                ReaderPc::Holding => {
                    let prev = n.state;
                    assert_eq!(prev & COPIER_MASK, 0, "copier entered while reader held");
                    n.state = prev & !(READING | READER_WAITING | COPIERS_WAITING);
                    if prev & COPIERS_WAITING != 0 {
                        n.readers[i] = ReaderPc::DropNeedsWake;
                    } else {
                        n.readers[i] = ReaderPc::Done;
                    }
                }
                ReaderPc::DropNeedsWake => {
                    wake_copier_bit(&mut n);
                    n.readers[i] = ReaderPc::Done;
                }
                ReaderPc::ParkedCopierBit | ReaderPc::ParkedReaderBit | ReaderPc::Done => {
                    return None;
                }
            }
            Some(n)
        }

        fn step_copier(w: &World, i: usize) -> Option<World> {
            let mut n = *w;
            match w.copiers[i] {
                CopierPc::Idle => n.copiers[i] = CopierPc::WantCopying,
                CopierPc::WantCopying => {
                    let s = n.state;
                    if s & READING == 0 {
                        n.state = s + 1;
                        n.copiers[i] = CopierPc::Holding;
                    } else if s & COPIERS_WAITING == 0 {
                        n.state = s | COPIERS_WAITING;
                        n.copiers[i] = CopierPc::AboutToWaitCopierBit(s | COPIERS_WAITING);
                    } else {
                        n.copiers[i] = CopierPc::AboutToWaitCopierBit(s);
                    }
                }
                CopierPc::AboutToWaitCopierBit(exp) => {
                    if n.state == exp {
                        n.copiers[i] = CopierPc::ParkedCopierBit;
                    } else {
                        n.copiers[i] = CopierPc::WantCopying;
                    }
                }
                CopierPc::Holding => {
                    let s = n.state;
                    assert!((s & COPIER_MASK) >= 1, "copier count underflow");
                    let wake_reader = (s & COPIER_MASK) == 1 && (s & READER_WAITING) != 0;
                    n.state = if wake_reader {
                        (s - 1) & !READER_WAITING
                    } else {
                        s - 1
                    };
                    n.copiers[i] = if wake_reader {
                        CopierPc::DropNeedsWake
                    } else {
                        CopierPc::Done
                    };
                }
                CopierPc::DropNeedsWake => {
                    wake_reader_bit(&mut n);
                    n.copiers[i] = CopierPc::Done;
                }
                CopierPc::ParkedCopierBit | CopierPc::Done => return None,
            }
            Some(n)
        }

        let start = World {
            state: 0,
            readers: [ReaderPc::Idle; 2],
            copiers: [CopierPc::Idle; 2],
        };
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![start];
        seen.insert(start);
        let mut transitions = 0usize;
        let mut saw_both_parked = false;
        let mut saw_all_done = false;

        while let Some(w) = stack.pop() {
            let active_readers = w
                .readers
                .iter()
                .filter(|r| matches!(r, ReaderPc::Holding))
                .count();
            let active_copiers = w
                .copiers
                .iter()
                .filter(|c| matches!(c, CopierPc::Holding))
                .count();
            assert!(active_readers <= 1, "two readers held gate: {w:?}");
            assert!(
                !(active_readers > 0 && active_copiers > 0),
                "reader and copier held gate together: {w:?}"
            );
            assert_eq!(
                (w.state & COPIER_MASK) as usize,
                active_copiers,
                "COPIER_MASK diverged from active copiers: {w:?}"
            );
            if w.readers.contains(&ReaderPc::ParkedReaderBit)
                && w.copiers.contains(&CopierPc::ParkedCopierBit)
            {
                saw_both_parked = true;
            }

            let mut nexts = Vec::with_capacity(4);
            for i in 0..2 {
                if let Some(n) = step_reader(&w, i) {
                    nexts.push(n);
                }
                if let Some(n) = step_copier(&w, i) {
                    nexts.push(n);
                }
            }
            let all_done = w.readers.iter().all(|r| *r == ReaderPc::Done)
                && w.copiers.iter().all(|c| *c == CopierPc::Done);
            if all_done {
                assert_eq!(
                    w.state, 0,
                    "state not zero when all threads finished: {w:?}"
                );
                saw_all_done = true;
            } else {
                assert!(
                    !nexts.is_empty(),
                    "DEADLOCK: no runnable thread before completion: {w:?}"
                );
            }
            for n in nexts {
                transitions += 1;
                if seen.insert(n) {
                    assert!(seen.len() < 250_000, "unexpected state explosion");
                    stack.push(n);
                }
            }
        }
        assert!(
            seen.len() >= 1_000,
            "too few states explored: {}",
            seen.len()
        );
        assert!(transitions >= 3_000);
        assert!(
            saw_both_parked,
            "search never reached simultaneous reader+copier parked state"
        );
        assert!(saw_all_done, "search never reached clean completion");
    }

    /// Multi-threaded stress test: 8 copiers and 2 readers contend heavily on one `ReplayGate`,
    /// asserting strict mutual exclusion on every entry and monotonic generation visibility.
    #[test]
    fn replay_gate_stress_mutual_exclusion_and_generation_visibility() {
        let gate = Arc::new(ReplayGate::default());
        let active_readers = Arc::new(AtomicUsize::new(0));
        let active_copiers = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();

        for _ in 0..2 {
            let gate = Arc::clone(&gate);
            let ar = Arc::clone(&active_readers);
            let ac = Arc::clone(&active_copiers);
            handles.push(std::thread::spawn(move || {
                for _ in 0..500 {
                    let g = gate.reading();
                    assert_eq!(ar.fetch_add(1, Ordering::SeqCst), 0);
                    assert_eq!(ac.load(Ordering::SeqCst), 0);
                    gate.removed();
                    std::thread::yield_now();
                    assert_eq!(ac.load(Ordering::SeqCst), 0);
                    assert_eq!(ar.fetch_sub(1, Ordering::SeqCst), 1);
                    drop(g);
                }
            }));
        }

        for _ in 0..8 {
            let gate = Arc::clone(&gate);
            let ar = Arc::clone(&active_readers);
            let ac = Arc::clone(&active_copiers);
            handles.push(std::thread::spawn(move || {
                let mut prev_gen = 0u64;
                for _ in 0..1_000 {
                    let g = gate.copying();
                    ac.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(ar.load(Ordering::SeqCst), 0);
                    let cur_gen = gate.generation();
                    assert!(cur_gen >= prev_gen);
                    prev_gen = cur_gen;
                    ac.fetch_sub(1, Ordering::SeqCst);
                    drop(g);
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(gate.copiers(), 0);
        assert!(!gate.is_reading());
        assert_eq!(gate.generation(), 1_000);
    }

    /// The handler reads events under the gate and a worker copies under it: pinned at the
    /// source, since the race the gate closes needs a preemption no test can schedule.
    #[test]
    fn events_are_read_and_runs_are_copied_under_the_gate() {
        let source = include_str!("server.rs");
        let drain = source
            .find("fn drain_events(")
            .expect("drain_events was renamed without updating this test");
        let drain = &source[drain..];
        let drain = &drain[..drain.find("\n}\n").expect("drain_events ends")];
        let gate = drain
            .find("ctx.gate.reading()")
            .expect("drain_events takes the gate");
        let read = drain
            .find("uffd.read_events(")
            .expect("drain_events reads events");
        assert!(gate < read, "the gate is taken before the read");
        let worker = source
            .find("fn copy_replay_job(")
            .expect("copy_replay_job was renamed without updating this test");
        let worker = &source[worker..];
        let worker = &worker[..worker.find("\n}\n").expect("copy_replay_job ends")];
        let copying = worker
            .find("lane.gate.copying()")
            .expect("the worker takes the job's clone's gate");
        let check = worker
            .find("job.generation != lane.gate.generation()")
            .expect("the worker checks the generation against the job's clone's gate");
        let copy = worker
            .find("populate_chunk_counted(")
            .expect("the worker copies");
        assert!(
            copying < check && check < copy,
            "the worker's gate hold must start before its generation check and span the copy"
        );
        let release = worker[copy..]
            .find("drop(copying)")
            .expect("the worker releases the gate after the copy");
        assert!(
            !worker[copy..copy + release].contains("gate.copying()"),
            "the gate is held once per copy"
        );
        // The replay loop drains behind a poll, so an empty queue costs the workers nothing.
        let segments = source
            .find("async fn replay_segments(")
            .expect("replay_segments was renamed without updating this test");
        let segments = &source[segments..];
        let segments = &segments[..segments.find("\n}\n").expect("replay_segments ends")];
        assert!(
            segments.contains("drain_if_readable(") && !segments.contains("drain_events("),
            "the replay loop drains through drain_if_readable"
        );
    }

    /// Replay finishes its lane on every path out: the loop runs in `replay_segments`, and
    /// `replay_working_set` finishes the lane whatever that returned, before it propagates the
    /// result. The Drop backstop takes whatever is still queued on the lane out of the pool.
    #[test]
    fn replay_finishes_its_workers_on_every_path() {
        let source = include_str!("server.rs");
        let start = source
            .find("async fn replay_working_set")
            .expect("replay_working_set was renamed without updating this test");
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").expect("replay_working_set ends")];
        let segments = body
            .find("replay_segments(")
            .expect("replay_working_set runs the loop through replay_segments");
        let finish = body
            .find(".finish(")
            .expect("replay_working_set finishes its workers");
        assert!(
            segments < finish,
            "the workers are finished after the loop ran"
        );
        let between = &body[segments..finish];
        assert!(
            !between.contains("return ") && !between.contains("?;"),
            "nothing returns between running the loop and finishing the workers: {between}"
        );
        assert!(
            source.contains("impl Drop for ReplayWorkers"),
            "ReplayWorkers has no Drop backstop"
        );
        // A replay error goes to the fail-closed kill, and an exited clone already stopped
        // faulting: in both cases the lane is dropped without finish's flush and outcome wait,
        // taking its queued jobs out of the pool.
        assert!(
            body.contains("if replay_should_finish_lane(&ran)") && body.contains("drop(workers)"),
            "a replay error or exit must drop the lane instead of finishing it"
        );
        // A job the handler holds across a wait is split again against the given-back pages
        // when the generation moved, never re-stamped with the new generation.
        let flush = source
            .find("    async fn flush(")
            .expect("ReplayWorkers::flush was renamed without updating this test");
        let flush = &source[flush..];
        let flush = &flush[..flush.find("\n    }\n").expect("flush ends")];
        assert!(
            !flush.contains(".generation = "),
            "flush re-stamps a job instead of re-planning it"
        );
        assert!(
            flush.contains("split_job_against_removed("),
            "flush must plan the held job again after a generation change"
        );
        // The runs of one dispatch_run call carry the generation read before they were
        // split, across every flush between them: a generation read after a flush would hide
        // the REMOVE that flush drained from the pieces still to come.
        let dispatch = source
            .find("    async fn dispatch_run(")
            .expect("ReplayWorkers::dispatch_run was renamed without updating this test");
        let dispatch = &source[dispatch..];
        let dispatch = &dispatch[..dispatch.find("\n    }\n").expect("dispatch_run ends")];
        assert_eq!(
            dispatch.matches("ctx.gate.generation()").count(),
            1,
            "dispatch_run reads the generation once"
        );
        // The runs are planned one at a time through the cursor, never collected: a dense
        // 128 GiB set is 2 M runs of 64 KiB, and a list of them is 48 MiB in the fault server.
        let cursor = dispatch
            .find("PlainRuns::new(")
            .expect("dispatch_run plans through the PlainRuns cursor");
        assert!(
            dispatch.find("ctx.gate.generation()").unwrap() < cursor,
            "the generation is read before the runs are planned"
        );
        assert!(
            !dispatch.contains("collect") && !dispatch.contains("Vec"),
            "dispatch_run must not collect the runs of a range"
        );
    }

    /// The splitter leaves out the pages the guest gave back, cuts the rest into chunks, and
    /// stamps every piece with the gate's current generation.
    #[test]
    fn split_against_removed_leaves_out_given_back_pages_and_cuts_chunks() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (clone, uffd) = FaultAroundClone::new(1, 0, 8);
        let ctx = clone.ctx();
        let mut removed = RemovedPages::default();
        // File pages 2 and 3 are given back.
        remember_removed(
            &ctx,
            &mut removed,
            clone.region_addr(2),
            clone.region_addr(4),
        );
        ctx.gate.removed();
        let collect = |removed: &RemovedPages, host: usize, offset: u64, len: usize| {
            plain_runs_collected(&ctx, removed, host, offset, len)
        };
        let pieces = collect(&removed, clone.region_addr(0), 0, 8 * PAGE);
        let spans: Vec<(u64, usize)> = pieces.iter().map(|p| (p.file_offset, p.len)).collect();
        assert_eq!(
            spans,
            vec![(0, 2 * PAGE), ((4 * PAGE) as u64, 4 * PAGE)],
            "the given-back pages must be left out and the rest kept whole"
        );
        // A long plain run is cut into copies of COPY_BYTES.
        let big = collect(&RemovedPages::default(), 0, 0, 5 * prefetch::CHUNK_BYTES);
        assert_eq!(
            big.len(),
            5 * prefetch::CHUNK_BYTES / ReplayWorkers::COPY_BYTES
        );
        assert!(big.iter().all(|p| p.len == ReplayWorkers::COPY_BYTES));
        drop(uffd);
        clone.unmap();
    }

    /// With `--uffd-replay-threads` above one, replay's copies run on the worker threads, and
    /// the clone ends up with exactly the recorded pages, each with the snapshot's bytes. The
    /// thread ids `populate_chunk_counted` saw are the evidence that the workers copied.
    #[tokio::test]
    async fn replay_copies_on_the_worker_threads_when_asked() {
        const PAGE: usize = FaultAroundClone::PAGE;
        // 2,048 single-page runs: 32 jobs of RUNS_PER_JOB, for 4 workers.
        const REGION_PAGES: usize = 64 * ReplayWorkers::RUNS_PER_JOB;
        let (mut clone, uffd) = FaultAroundClone::new(1, 0, REGION_PAGES);
        if let PageSource::Copy { replay, .. } = &mut clone.source {
            *replay = ReplayPoolSlot::new(4);
        }
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let gate = Arc::new(ReplayGate::default());
        {
            let ctx = clone.ctx_with_gate(&gate);
            assert_eq!(ctx.replay_pool().map(|pool| pool.threads()), Some(4));
            let mut state = clone.state();
            // Every other page of the region is recorded: single-page runs.
            let mut recorded = PageSet::empty((clone.file_pages * PAGE) as u64);
            for page in (0..REGION_PAGES).step_by(2) {
                recorded.insert_range((page * PAGE) as u64, PAGE as u64);
            }
            prefetch::populate_threads_seen().clear();
            let exited = replay_working_set(
                &ctx,
                &async_uffd,
                std::sync::Arc::new(recorded.by_first_touch()),
                &mut state,
            )
            .await
            .expect("replay")
                == Replay::Exited;
            assert!(!exited, "the clone is alive");
            assert_eq!(
                clone.resident_region_pages(),
                (0..REGION_PAGES).step_by(2).collect::<Vec<_>>(),
                "replay populated other than the recorded pages"
            );
            for page in (0..REGION_PAGES).step_by(2) {
                assert_eq!(clone.byte(page), (page + 1) as u8, "file page {page}");
            }
            // The record is process-wide; the ids of this server's pool threads pick its
            // copies out of it.
            let seen = prefetch::populate_threads_seen().ids();
            let workers = ctx
                .replay_pool()
                .expect("the server started its pool")
                .thread_ids();
            assert_eq!(workers.len(), 4, "the pool has the threads asked for");
            let on_workers = seen.iter().filter(|id| workers.contains(id)).count();
            assert!(
                on_workers >= 2,
                "the copies ran on {on_workers} worker thread(s) of {} (seen {} thread(s) in all); replay with 4 workers must use them",
                workers.len(),
                seen.len()
            );
            assert!(
                !seen.contains(&std::thread::current().id()),
                "the handler copied a run itself although it had workers"
            );
            assert_eq!(state.fault_count, 0, "nothing faulted");
        }
        drop(async_uffd);
        clone.unmap();
    }

    /// Speculation yields to a parked fault. A parked fault is retried between batches and
    /// fails the handler, which kills the clone, if it is still refused after
    /// MAX_PARKED_WAIT. A batch is up to 128 events, and with fault-around each of them could
    /// carry a populate of up to 2 MiB, so while anything is parked a demand fault gets its
    /// own page and nothing more.
    #[test]
    fn fault_around_waits_while_a_fault_is_parked() {
        let (clone, uffd) =
            FaultAroundClone::with_features(4, 0, 16, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let mut state = clone.state();
        // One event a read: the fault is read ahead of the event queued behind it.
        state.read_batch = 1;
        // Pages 0..4 hold the balloon's page, which the handler leaves unmapped. Every
        // assertion below is about the other three granules.
        let resident = |clone: &FaultAroundClone| -> Vec<usize> {
            clone
                .resident_region_pages()
                .into_iter()
                .filter(|page| *page >= 4)
                .collect()
        };

        // A balloon REMOVE is queued and unread, so the kernel refuses the first vCPU's
        // copy with a zero-progress EAGAIN and the handler parks it.
        let balloon = clone.inflate(&uffd, 0);
        let parked = FaultingReader::spawn(clone.region_addr(5));
        parked.wait_until_asleep();
        let outcome = drain_events(&uffd, &clone.ctx(), &mut state).expect("parking the fault");
        assert_eq!(outcome, DrainOutcome::QueueDrained);
        assert_eq!(
            state
                .parked_faults
                .by_page
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![clone.region_addr(5)]
        );
        // That drain read the REMOVE, so madvise returns and the kernel accepts copies again.
        assert_eq!(balloon.join().expect("balloon thread"), 0, "madvise");

        // A second vCPU faults while the first is still parked: its page, and only its page.
        assert_eq!(clone.touch(&uffd, &mut state, 9), 10);
        assert_eq!(
            resident(&clone),
            vec![9],
            "a granule was populated while a fault was parked"
        );
        assert!(!state.parked_faults.is_empty());

        let deadline = std::time::Instant::now() + MAX_PARKED_WAIT / 2;
        while !state.parked_faults.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the parked fault never resolved after the REMOVE event was read"
            );
            assert!(retry_parked_faults(&clone.ctx(), &uffd, &mut state).expect("retrying"));
            std::thread::sleep(PARKED_RETRY_DELAY);
        }
        let (got, _) = parked.finish("the parked vCPU is still asleep after its retry");
        assert_eq!(got, 6);
        assert_eq!(resident(&clone), vec![5, 9]);

        // Nothing is parked any more, so the next fault populates its granule.
        assert_eq!(clone.touch(&uffd, &mut state, 13), 14);
        assert_eq!(resident(&clone), vec![5, 9, 12, 13, 14, 15]);
        clone.unmap();
    }

    /// A demand fault whose copy finds the page already present lost a race to another
    /// populator, and that populator owns the range. Populating the granule as well would be
    /// up to 511 EEXIST ioctls on the fault path for nothing. The sleeper is still woken:
    /// that is `copy_page`'s EEXIST arm, which this leaves alone.
    #[test]
    fn a_demand_fault_that_found_its_page_present_populates_nothing() {
        let (clone, uffd) = FaultAroundClone::new(4, 0, 8);
        let mut state = clone.state();

        let vcpu = FaultingReader::spawn(clone.region_addr(5));
        vcpu.wait_until_asleep();
        // The winner installs the page without a wake, which stands in for a wake scan the
        // sleeper missed, as in `eexist_copy_resolution_wakes_the_stranded_faulter`.
        let winner = vec![0xA5u8; FaultAroundClone::PAGE];
        // SAFETY: `winner` outlives the ioctl and the target is one registered page.
        unsafe {
            uffd.copy(
                winner.as_ptr().cast(),
                clone.region_addr(5) as *mut libc::c_void,
                FaultAroundClone::PAGE,
                false,
            )
        }
        .expect("the winner's copy");

        let outcome = drain_events(&uffd, &clone.ctx(), &mut state).expect("serving the fault");
        assert_eq!(outcome, DrainOutcome::QueueDrained);
        let (got, _) = vcpu.finish("the vCPU is still asleep after its fault found EEXIST");
        assert_eq!(got, 0xA5, "the winner's bytes");
        assert_eq!(
            clone.resident_region_pages(),
            vec![5],
            "the granule was populated behind a fault that another populator had already served"
        );
        assert_eq!(state.fault_count, 1);
        assert_eq!(state.fault_around.granules, 0);
        clone.unmap();
    }

    // -------------------------------------------------------------------------
    // Pages a balloon gave back.
    // Against a real userfaultfd, through the production `drain_events` and
    // `retry_parked_faults`.
    // -------------------------------------------------------------------------

    /// Returns once thread `tid` sleeps inside `madvise`, which it does only after it has
    /// queued its REMOVE event.
    fn wait_until_its_remove_is_queued(tid: libc::pid_t) {
        let mut wchan = String::new();
        for _ in 0..5000 {
            wchan =
                std::fs::read_to_string(format!("/proc/self/task/{tid}/wchan")).unwrap_or_default();
            if wchan.trim().starts_with("userfaultfd_") {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("balloon thread {tid} never slept on its REMOVE event within 5s (wchan {wchan:?})");
    }

    /// Minor page faults this thread has taken so far.
    fn minor_faults_of_this_thread() -> libc::c_long {
        // SAFETY: an all-zero rusage is a valid value for getrusage to overwrite.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: getrusage writes only the struct it is given.
        let rc = unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut usage) };
        assert_eq!(rc, 0, "getrusage(RUSAGE_THREAD)");
        usage.ru_minflt
    }

    /// The balloon gives `region_page` back, and `madvise` has returned by the time this
    /// does, so the kernel has dropped the page.
    ///
    /// A second page, `blocker`, is given back by another thread at the same time, so
    /// `mmap_changing` is still raised when the first REMOVE is read and nothing the handler
    /// does then can put a page into the first range. One balloon thread cannot have two
    /// REMOVEs outstanding, because each `madvise` sleeps until its own event is read. The
    /// second thread stands in for the flag still being up right after a read, which on a
    /// real clone lasts until the thread inside `madvise` is scheduled again, and it makes
    /// what these tests see independent of scheduling.
    fn give_back(
        clone: &FaultAroundClone,
        uffd: &Uffd,
        state: &mut VmState,
        region_page: usize,
        blocker: usize,
    ) {
        let first = clone.inflate(uffd, region_page);
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let addr = clone.region_addr(blocker);
        let second = std::thread::spawn(move || {
            // SAFETY: gettid on the current thread.
            tid_tx.send(unsafe { libc::gettid() }).ok();
            // SAFETY: advising this test's own live mapping.
            unsafe {
                libc::madvise(
                    addr as *mut libc::c_void,
                    FaultAroundClone::PAGE,
                    libc::MADV_DONTNEED,
                )
            }
        });
        let tid = tid_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the second balloon thread's id");
        wait_until_its_remove_is_queued(tid);

        let outcome = drain_events(uffd, &clone.ctx(), state).expect("reading the REMOVE events");
        assert_eq!(outcome, DrainOutcome::QueueDrained);
        assert_eq!(first.join().expect("balloon thread"), 0, "madvise");
        assert_eq!(second.join().expect("balloon thread"), 0, "madvise");
    }

    /// A page the guest used, gave to its balloon, and uses again holds nothing the guest
    /// kept, so the second fault is answered with zeros. Filling it from the snapshot reads
    /// the file again for bytes nobody wants: on one 128 GiB clone whose balloon was raised
    /// three times, 5,022,079 faults (19.2 GiB) were such reads.
    #[test]
    fn a_page_the_balloon_gave_back_reads_zero_when_the_guest_uses_it_again() {
        let (clone, uffd) =
            FaultAroundClone::with_features(0, 0, 4, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let mut state = clone.state();

        assert_eq!(
            clone.touch(&uffd, &mut state, 1),
            2,
            "first use: the snapshot's page 1"
        );
        give_back(&clone, &uffd, &mut state, 1, 3);
        assert!(
            !clone.resident_region_pages().contains(&1),
            "the kernel dropped the page the balloon gave back"
        );

        assert_eq!(
            clone.touch(&uffd, &mut state, 1),
            0,
            "a page the balloon gave back must come back as zeros, not as the snapshot's bytes"
        );
        assert!(clone.resident_region_pages().contains(&1));
        clone.unmap();
    }

    /// A page given back before this clone ever fetched it is free memory too. Its first
    /// fault is answered with zeros, and it is not recorded: a later clone has no use for the
    /// snapshot's bytes there.
    #[test]
    fn a_page_given_back_before_it_was_fetched_reads_zero_and_is_not_recorded() {
        let (clone, uffd) =
            FaultAroundClone::with_features(0, 0, 4, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let mut state = clone.state();

        give_back(&clone, &uffd, &mut state, 2, 3);
        assert_eq!(
            clone.touch(&uffd, &mut state, 2),
            0,
            "zeros, not the snapshot's page 2"
        );
        assert_eq!(
            state.recorded.as_ref().expect("this clone records").len(),
            0,
            "a fault answered with zeros must not enter the recorded working set"
        );

        // A page the balloon never had is still served from the snapshot, and recorded.
        assert_eq!(clone.touch(&uffd, &mut state, 0), 1);
        assert_eq!(
            state.recorded.as_ref().expect("this clone records").len(),
            1
        );
        clone.unmap();
    }

    /// A fault on a given-back page that is parked behind another REMOVE is still answered
    /// with zeros when its retry goes through.
    #[test]
    fn a_parked_fault_on_a_given_back_page_is_answered_with_zeros() {
        let (clone, uffd) =
            FaultAroundClone::with_features(0, 0, 4, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let ctx = clone.ctx();
        let mut state = clone.state();
        // The kernel hands out pending faults before events, so one event per read takes
        // the fault ahead of the REMOVE below. A batched read could take both, record the
        // REMOVE first and answer the fault without parking it.
        state.read_batch = 1;
        give_back(&clone, &uffd, &mut state, 2, 3);

        // One more REMOVE, left unread: the kernel refuses every populate ioctl until the
        // event is read and the thread inside madvise has run again.
        let balloon = clone.inflate(&uffd, 0);
        let vcpu = FaultingReader::spawn(clone.region_addr(2));
        vcpu.wait_until_asleep();

        let outcome = drain_events(&uffd, &ctx, &mut state).expect("a refused fault is parked");
        assert_eq!(outcome, DrainOutcome::QueueDrained);
        assert_eq!(
            state
                .parked_faults
                .by_page
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![clone.region_addr(2)],
            "the fault is read ahead of the unread REMOVE, so its populate is refused"
        );

        let deadline = std::time::Instant::now() + MAX_PARKED_WAIT / 2;
        while !state.parked_faults.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the parked fault never resolved after the REMOVE event was read"
            );
            assert!(
                retry_parked_faults(&ctx, &uffd, &mut state).expect("retrying the parked fault"),
                "the clone is alive; a retry must not report it gone"
            );
            std::thread::sleep(PARKED_RETRY_DELAY);
        }
        let (got, _) = vcpu.finish("the vCPU is still asleep after its parked fault resolved");
        assert_eq!(
            got, 0,
            "a parked fault on a given-back page gets zeros, not the snapshot's bytes"
        );
        assert_eq!(balloon.join().expect("balloon thread"), 0, "madvise");
        clone.unmap();
    }

    /// With events read in batches, a fault and the REMOVE queued behind it come out of one
    /// read, and the gate is held until that REMOVE is recorded. Whether the fault's first
    /// fill is refused depends on whether the thread inside `madvise` has run again, so it
    /// may park; either way the fault ends answered with zeros, never with the snapshot.
    #[test]
    fn a_fault_read_with_the_remove_behind_it_is_answered_with_zeros() {
        let (clone, uffd) =
            FaultAroundClone::with_features(0, 0, 4, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let ctx = clone.ctx();
        let mut state = clone.state();
        assert_eq!(state.read_batch, READ_BATCH);

        let balloon = clone.inflate(&uffd, 2);
        let vcpu = FaultingReader::spawn(clone.region_addr(2));
        vcpu.wait_until_asleep();

        assert_eq!(
            drain_events(&uffd, &ctx, &mut state).expect("serving the fault"),
            DrainOutcome::QueueDrained
        );
        assert_eq!(state.given_back.events, 1, "one read took the REMOVE too");
        assert_eq!(balloon.join().expect("balloon thread"), 0, "madvise");
        let deadline = std::time::Instant::now() + MAX_PARKED_WAIT / 2;
        while !state.parked_faults.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the parked fault never resolved"
            );
            assert!(retry_parked_faults(&ctx, &uffd, &mut state).expect("retrying"));
            std::thread::sleep(PARKED_RETRY_DELAY);
        }
        let (got, _) = vcpu.finish("the vCPU is still asleep after its fault was answered");
        assert_eq!(got, 0, "a page given back is answered with zeros");
        assert_eq!(state.given_back.zero_filled, 1);
        clone.unmap();
    }

    /// The REMOVE that covers a page can be read after a fault on that page was parked. The
    /// set is asked at every retry, so that fault is answered with zeros too.
    #[test]
    fn a_fault_parked_before_its_remove_was_read_is_answered_with_zeros() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (clone, uffd) =
            FaultAroundClone::with_features(0, 0, 4, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let ctx = clone.ctx();
        let mut state = clone.state();
        // One event a read: the fault is read ahead of the event queued behind it.
        state.read_batch = 1;

        // The balloon gives page 2 back while a vCPU reads it. The REMOVE is queued first
        // and left unread, so the fault is read ahead of it and its populate is refused.
        let balloon = clone.inflate(&uffd, 2);
        let vcpu = FaultingReader::spawn(clone.region_addr(2));
        vcpu.wait_until_asleep();

        let outcome = drain_events(&uffd, &ctx, &mut state).expect("a refused fault is parked");
        assert_eq!(outcome, DrainOutcome::QueueDrained);
        assert_eq!(
            state
                .parked_faults
                .by_page
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![clone.region_addr(2)],
            "the fault is read ahead of the unread REMOVE, so its populate is refused"
        );
        assert!(
            zero_answer(&ctx, &state.removed, 2 * PAGE) == Some(ZeroReason::GivenBack),
            "the same drain read the REMOVE after it parked the fault"
        );
        assert_eq!(state.given_back.zero_filled, 0);

        // madvise returns once the kernel has dropped the page. A fill accepted before that
        // would be dropped with it.
        assert_eq!(balloon.join().expect("balloon thread"), 0, "madvise");

        let deadline = std::time::Instant::now() + MAX_PARKED_WAIT / 2;
        while !state.parked_faults.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the parked fault never resolved after the REMOVE event was read"
            );
            assert!(
                retry_parked_faults(&ctx, &uffd, &mut state).expect("retrying the parked fault"),
                "the clone is alive; a retry must not report it gone"
            );
            std::thread::sleep(PARKED_RETRY_DELAY);
        }
        let (got, _) = vcpu.finish("the vCPU is still asleep after its parked fault resolved");
        assert_eq!(
            got, 0,
            "a fault parked before its REMOVE was read gets zeros, not the snapshot's bytes"
        );
        assert_eq!(state.given_back.zero_filled, 1);
        assert!(
            zero_answer(&ctx, &state.removed, 2 * PAGE) == Some(ZeroReason::GivenBack),
            "a filled page stays in the set"
        );
        clone.unmap();
    }

    /// Fault-around steps over a page the balloon gave back. The page is the guest's free
    /// memory, so it stays missing until the guest touches it, and that touch reads zeros.
    #[test]
    fn fault_around_steps_over_a_page_the_balloon_gave_back() {
        const PAGE: usize = FaultAroundClone::PAGE;
        // Granules of four pages: pages 0..4 are one granule, and page 6 is in the next.
        let (clone, uffd) =
            FaultAroundClone::with_features(4, 0, 8, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let ctx = clone.ctx();
        let mut state = clone.state();
        give_back(&clone, &uffd, &mut state, 2, 6);

        assert_eq!(
            clone.touch(&uffd, &mut state, 0),
            1,
            "page 0 comes from the snapshot"
        );
        assert_eq!(
            clone.resident_region_pages(),
            vec![0, 1, 3],
            "fault-around populates the granule around page 0 except the given-back page 2"
        );
        assert!(
            zero_answer(&ctx, &state.removed, 2 * PAGE) == Some(ZeroReason::GivenBack),
            "page 2 is still given back"
        );
        assert_eq!(clone.byte(1), 2, "page 1 holds the snapshot's bytes");
        assert_eq!(clone.byte(3), 4, "page 3 holds the snapshot's bytes");

        assert_eq!(
            clone.touch(&uffd, &mut state, 2),
            0,
            "the guest's own touch of the given-back page reads zeros"
        );
        assert_eq!(state.given_back.zero_filled, 1);
        assert_eq!(clone.resident_guard_pages(), 0);
        clone.unmap();
    }

    /// Replay steps over a recorded page the balloon has given back since the recording.
    /// The guest threw its contents away, so the snapshot's bytes are not put back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replay_steps_over_a_page_the_balloon_gave_back() {
        const PAGE: usize = BalloonedCopyClone::PAGE;
        let (clone, uffd) = BalloonedCopyClone::new(16);
        let ctx = clone.ctx();
        let mut state = BalloonedCopyClone::state();
        // The balloon gave pages 5 and 6 back before replay reached them, and the whole of a
        // second recorded run, pages 10 and 11.
        remember_removed(&ctx, &mut state.removed, clone.page(5), clone.page(7));
        remember_removed(&ctx, &mut state.removed, clone.page(10), clone.page(12));
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let mut recorded = PageSet::empty(clone.mem_size as u64);
        recorded.insert_range((4 * PAGE) as u64, (4 * PAGE) as u64);
        recorded.insert_range((10 * PAGE) as u64, (2 * PAGE) as u64);

        let exited = replay_working_set(
            &ctx,
            &async_uffd,
            std::sync::Arc::new(recorded.by_first_touch()),
            &mut state,
        )
        .await
        .expect("replay")
            == Replay::Exited;
        assert!(!exited, "no clone exit was reported");
        assert_eq!(
            resident_pages(clone.base, 16),
            vec![4, 7],
            "replay populates the recorded pages 4..8 except the given-back pages 5 and 6, and \
             none of the recorded run 10..12, which is wholly given back"
        );
        // SAFETY: page 4 of this test's own mapping, which the line above showed resident.
        let first = unsafe { std::ptr::read_volatile(clone.page(4) as *const u8) };
        assert_eq!(first, 5, "page 4 holds the snapshot's bytes");
        assert_eq!(
            state.removed.marked, 4,
            "replay takes nothing out of the set"
        );
    }

    /// `run_at` answers for the granule at an offset and says how far that answer holds.
    #[test]
    fn the_removed_set_reports_runs_of_given_back_and_kept_granules() {
        const PAGE: usize = 4096;
        let mut removed = RemovedPages::default();
        assert_eq!(
            removed.run_at(0, 10 * PAGE, PAGE),
            (false, 10 * PAGE),
            "an empty set keeps everything"
        );
        removed.insert_range(2 * PAGE, 3 * PAGE, PAGE, 256 * PAGE);
        assert_eq!(removed.run_at(0, 10 * PAGE, PAGE), (false, 2 * PAGE));
        assert_eq!(removed.run_at(2 * PAGE, 8 * PAGE, PAGE), (true, 3 * PAGE));
        assert_eq!(
            removed.run_at(3 * PAGE, PAGE, PAGE),
            (true, PAGE),
            "no further than it was asked"
        );
        assert_eq!(removed.run_at(5 * PAGE, 5 * PAGE, PAGE), (false, 5 * PAGE));

        // A run that crosses a word of the bitmap.
        removed.insert_range(62 * PAGE, 4 * PAGE, PAGE, 256 * PAGE);
        assert_eq!(
            removed.run_at(60 * PAGE, 10 * PAGE, PAGE),
            (false, 2 * PAGE)
        );
        assert_eq!(removed.run_at(62 * PAGE, 10 * PAGE, PAGE), (true, 4 * PAGE));
        assert_eq!(removed.run_at(66 * PAGE, 4 * PAGE, PAGE), (false, 4 * PAGE));

        // Once anything is in the set an answer covers at most one chunk. A populate call
        // takes no more, and a longer answer is scanned again for every chunk of the run.
        let mut far = RemovedPages::default();
        far.insert_range(0, PAGE, PAGE, 1 << 30);
        assert_eq!(
            far.run_at(PAGE, (1 << 30) - PAGE, PAGE),
            (false, prefetch::CHUNK_BYTES),
            "a kept run is answered one chunk at a time"
        );

        let mut huge = RemovedPages::default();
        huge.insert_range(HUGE_PAGE_2M, HUGE_PAGE_2M, HUGE_PAGE_2M, 8 * HUGE_PAGE_2M);
        assert_eq!(
            huge.run_at(0, 4 * HUGE_PAGE_2M, HUGE_PAGE_2M),
            (false, HUGE_PAGE_2M)
        );
        assert_eq!(
            huge.run_at(HUGE_PAGE_2M, 3 * HUGE_PAGE_2M, HUGE_PAGE_2M),
            (true, HUGE_PAGE_2M)
        );
    }

    /// A fault answered with zeros gets no fault-around: it was free memory the guest is
    /// using again, and the snapshot's bytes around it are not wanted.
    #[test]
    fn a_fault_answered_with_zeros_gets_no_fault_around() {
        let (clone, uffd) =
            FaultAroundClone::with_features(4, 0, 8, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let mut state = clone.state();

        // Page 5 is in the granule of pages 4 to 7. The blocker, page 1, is in the other one.
        give_back(&clone, &uffd, &mut state, 5, 1);
        assert_eq!(clone.touch(&uffd, &mut state, 5), 0);
        let around: Vec<usize> = clone
            .resident_region_pages()
            .into_iter()
            .filter(|page| (4..8).contains(page))
            .collect();
        assert_eq!(
            around,
            vec![5],
            "nothing around a zero-filled page is populated from the snapshot"
        );
        assert_eq!(state.fault_around.granules, 0);
        assert_eq!(clone.resident_guard_pages(), 0);
        clone.unmap();
    }

    /// The thread inside `madvise` lowers `mmap_changing` once its REMOVE has been read and
    /// drops the range's pages after that. A fault served in between gets its zero page,
    /// and the drop then takes that page away again. The handler sees no second REMOVE for
    /// it, so the page has to stay in the set after its fill, or its next fault is answered
    /// from the snapshot.
    ///
    /// The second `madvise` below stands for that late drop: the test reads its REMOVE off
    /// the userfaultfd itself, so the handler's state never sees it.
    #[test]
    fn a_given_back_page_dropped_again_after_its_fill_still_reads_zero() {
        let (clone, uffd) =
            FaultAroundClone::with_features(0, 2, 6, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let mut state = clone.state();

        give_back(&clone, &uffd, &mut state, 4, 0);
        assert_eq!(clone.touch(&uffd, &mut state, 4), 0);
        assert_eq!(clone.resident_region_pages(), vec![4]);

        let late_drop = clone.inflate(&uffd, 4);
        match uffd.read_event().expect("reading the stand-in REMOVE") {
            Some(Event::Remove { .. }) => {}
            other => panic!("expected a REMOVE event, got {other:?}"),
        }
        assert_eq!(late_drop.join().expect("balloon thread"), 0, "madvise");
        assert_eq!(clone.resident_region_pages(), Vec::<usize>::new());

        assert_eq!(
            clone.touch(&uffd, &mut state, 4),
            0,
            "a page the balloon gave back is not served from the snapshot again"
        );
        assert_eq!(state.given_back.zero_filled, 2);
        clone.unmap();
    }

    /// After a give-back the pages are missing and stay missing until a fault. The range is
    /// remembered by file offset, the exit line's counters see it, and a page stays in the
    /// set after the fault that fills it.
    #[test]
    fn a_range_the_balloon_gave_back_stays_remembered_after_a_fault_fills_it() {
        const PAGE: usize = FaultAroundClone::PAGE;
        // The region starts at file page 2, so region pages 0, 1, 4 and 5 are file pages 2, 3, 6 and 7.
        let (clone, uffd) =
            FaultAroundClone::with_features(0, 2, 6, userfaultfd::FeatureFlags::EVENT_REMOVE);
        let ctx = clone.ctx();
        let mut state = clone.state();

        give_back(&clone, &uffd, &mut state, 1, 0);
        give_back(&clone, &uffd, &mut state, 4, 5);

        assert_eq!(
            clone.resident_region_pages(),
            Vec::<usize>::new(),
            "a given-back page stays missing until a fault fills it"
        );
        assert_eq!(state.given_back.events, 4);
        assert_eq!(state.given_back.bytes, 4 * PAGE as u64);
        assert_eq!(state.removed.marked, 4);
        for file_page in [2, 3, 6, 7] {
            assert!(
                zero_answer(&ctx, &state.removed, file_page * PAGE) == Some(ZeroReason::GivenBack),
                "file page {file_page} was given back"
            );
        }
        assert!(zero_answer(&ctx, &state.removed, 4 * PAGE) != Some(ZeroReason::GivenBack));
        assert!(zero_answer(&ctx, &state.removed, 5 * PAGE) != Some(ZeroReason::GivenBack));
        assert!(
            zero_answer(&ctx, &state.removed, PAGE) != Some(ZeroReason::GivenBack),
            "region page 1 is file page 3, not file page 1"
        );

        assert_eq!(clone.touch(&uffd, &mut state, 4), 0);
        assert_eq!(state.given_back.zero_filled, 1);
        assert_eq!(state.removed.marked, 4, "a filled page stays in the set");
        assert!(zero_answer(&ctx, &state.removed, 6 * PAGE) == Some(ZeroReason::GivenBack));

        // The page is the kernel's zero page, so the write that follows is the kernel's own
        // copy-on-write fault and reaches no handler. It is made on another thread: a write
        // whose fault reached the server would never return, as nothing serves it here.
        let faults = FaultingWriter::spawn(clone.region_addr(4), 0x5A)
            .finish_within(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("the write to the zero page reached the server"));
        assert_eq!(
            faults, 1,
            "the write to the zero page is one copy-on-write fault"
        );
        assert_eq!(clone.byte(4), 0x5A);
        clone.unmap();
    }

    /// The set holds whole granules inside the memory image, counts each once, and costs
    /// nothing until a range is given back.
    #[test]
    fn the_removed_set_holds_whole_granules_inside_the_image() {
        const K4: usize = 4096;
        let mem = 16 * K4;
        let mut set = RemovedPages::default();
        assert!(!set.contains(0, K4));
        assert!(set.bits.is_empty(), "an empty set allocates nothing");

        set.insert_range(2 * K4, 3 * K4, K4, mem);
        assert_eq!(set.marked, 3);
        assert!(!set.contains(K4, K4));
        assert!(set.contains(2 * K4, K4) && set.contains(4 * K4, K4));
        assert!(!set.contains(5 * K4, K4));

        // A granule given back twice is in the set once.
        set.insert_range(4 * K4, 2 * K4, K4, mem);
        assert_eq!(set.marked, 4);

        // A range that runs past the image is clipped to it.
        set.insert_range(14 * K4, 8 * K4, K4, mem);
        assert_eq!(set.marked, 6);
        assert!(!set.contains(16 * K4, K4));

        // A range that covers several words of the set marks every granule of it once.
        let mut wide = RemovedPages::default();
        wide.insert_range(30 * K4, 200 * K4, K4, 1024 * K4);
        assert_eq!(wide.marked, 200);
        assert!(!wide.contains(29 * K4, K4) && wide.contains(30 * K4, K4));
        assert!(wide.contains(229 * K4, K4) && !wide.contains(230 * K4, K4));
        wide.insert_range(0, 64 * K4, K4, 1024 * K4);
        assert_eq!(wide.marked, 230);

        // A granule the range only partly covers is left out. With 2 MiB granules a 4 KiB
        // range marks nothing, and a range from the middle of one granule to the end of the
        // next marks only the second.
        let image = 8 * HUGE_PAGE_2M;
        let mut huge = RemovedPages::default();
        huge.insert_range(HUGE_PAGE_2M + K4, K4, HUGE_PAGE_2M, image);
        assert_eq!(huge.marked, 0);
        huge.insert_range(
            HUGE_PAGE_2M / 2,
            HUGE_PAGE_2M + HUGE_PAGE_2M / 2,
            HUGE_PAGE_2M,
            image,
        );
        assert_eq!(huge.marked, 1);
        assert!(huge.contains(HUGE_PAGE_2M, HUGE_PAGE_2M));
        assert!(!huge.contains(0, HUGE_PAGE_2M));
    }

    /// A removed range is turned into file offsets region by region: two regions that are
    /// neighbours in the clone's address space need not be neighbours in the file.
    #[test]
    fn a_removed_range_is_remembered_by_file_offset_in_every_region_it_crosses() {
        const PAGE: usize = 4096;
        const BASE: usize = 0x10_0000;
        let mmap = memmap2::MmapMut::map_anon(64 * PAGE)
            .expect("mapping a snapshot")
            .make_read_only()
            .expect("sealing the snapshot");
        let source = PageSource::Copy {
            mmap: Arc::new(mmap),
            fault_around: 0,
            replay: ReplayPoolSlot::new(1),
            faults: FaultPoolSlot::default(),
            holes: FileHoles::default(),
            nv2: false,
            residency: true,
            written: None,
            track: None,
        };
        // Region A is four pages that hold file pages 8 to 11. Region B follows it in the
        // address space and holds file pages 40 to 43. Only the arithmetic is under test:
        // nothing is mapped at these addresses.
        let mappings = [
            GuestRegionUffdMapping {
                base_host_virt_addr: BASE as u64,
                size: 4 * PAGE,
                offset: (8 * PAGE) as u64,
                page_size: PAGE,
            },
            GuestRegionUffdMapping {
                base_host_virt_addr: (BASE + 4 * PAGE) as u64,
                size: 4 * PAGE,
                offset: (40 * PAGE) as u64,
                page_size: PAGE,
            },
        ];
        let ctx = VmContext {
            vm_id: "two-regions",
            mappings: &mappings,
            source: &source,
            page_size: PAGE,
            page_mask: !(PAGE - 1),
            mem_size: 64 * PAGE,
            gate: test_gate(),
        };
        let mut removed = RemovedPages::default();

        // The last two pages of A and the first page of B.
        let bytes = remember_removed(&ctx, &mut removed, BASE + 2 * PAGE, BASE + 5 * PAGE);
        assert_eq!(bytes, 3 * PAGE);
        for file_page in [10, 11, 40] {
            assert!(
                zero_answer(&ctx, &removed, file_page * PAGE) == Some(ZeroReason::GivenBack),
                "file page {file_page} was given back"
            );
        }
        for file_page in [2, 3, 9, 12, 41] {
            assert!(
                zero_answer(&ctx, &removed, file_page * PAGE) != Some(ZeroReason::GivenBack),
                "file page {file_page} was not given back"
            );
        }
        assert_eq!(removed.marked, 3);

        // A range outside every region is remembered nowhere.
        assert_eq!(
            remember_removed(&ctx, &mut removed, BASE + 64 * PAGE, BASE + 65 * PAGE),
            0
        );
        assert_eq!(removed.marked, 3);
    }

    // -------------------------------------------------------------------------
    // Holes in the memory file, in COPY mode.
    // -------------------------------------------------------------------------

    use crate::uffd::holes::memfd_with_pages;

    /// Mark `file_pages` of a COPY source's memory file as holes in its published map, as the
    /// server's map of a sparse file does, publishing an empty map first when there is none.
    /// The test snapshots hold data there, so a fault served from the mapping instead of the
    /// map reads that data and not zeros.
    fn mark_holes(source: &mut PageSource, file_pages: &[usize]) {
        const PAGE: usize = 4096;
        let PageSource::Copy { mmap, holes, .. } = source else {
            panic!("only a COPY source maps the holes of its memory file");
        };
        holes.publish(Some(HoleMap::new(mmap.len())));
        let map = holes
            .0
            .get_mut()
            .and_then(Option::as_mut)
            .expect("a published map");
        for page in file_pages {
            map.insert(page * PAGE, PAGE);
        }
    }

    /// Give a COPY source a write set naming `file_pages` of its memory file.
    fn give_write_set(source: &mut PageSource, file_pages: &[usize]) {
        const PAGE: u64 = 4096;
        let PageSource::Copy { written, .. } = source else {
            panic!("only a COPY source replays holes");
        };
        let text: String = file_pages
            .iter()
            .map(|page| format!("{} {PAGE}\n", *page as u64 * PAGE))
            .collect();
        *written = Some(Arc::new(WrittenPages::parse(&text).expect("a write set")));
    }

    /// Serve a COPY source as a server whose clones run with `--enable-nv2` does.
    fn serve_as_nv2(source: &mut PageSource) {
        let PageSource::Copy { nv2, .. } = source else {
            panic!("only copy mode serves NV2 clones");
        };
        *nv2 = true;
    }

    /// Whether the page at `addr` is present, and whether it is exclusively mapped, from
    /// `/proc/self/pagemap`. The kernel's zero page is present and never exclusive, because it
    /// is no process's page. A private copy is both.
    fn pagemap_flags(addr: usize) -> (bool, bool) {
        use std::os::unix::fs::FileExt;
        const PRESENT: u64 = 1 << 63;
        const EXCLUSIVE: u64 = 1 << 56;
        let mut entry = [0u8; 8];
        File::open("/proc/self/pagemap")
            .expect("opening /proc/self/pagemap")
            .read_exact_at(&mut entry, (addr as u64 / host_page_size()) * 8)
            .expect("reading a pagemap entry");
        let entry = u64::from_le_bytes(entry);
        (entry & PRESENT != 0, entry & EXCLUSIVE != 0)
    }

    /// The 4 KiB at `addr`. Only for a page the test has already shown to be resident:
    /// reading a missing one faults with nothing left to serve it.
    fn resident_bytes(addr: usize) -> Vec<u8> {
        // SAFETY: a resident page of a live mapping this test owns.
        unsafe { std::slice::from_raw_parts(addr as *const u8, 4096) }.to_vec()
    }

    /// Holes that were handed to the kernel ([`crate::uffd::handover`]).
    mod handed_over {
        use super::*;

        const PAGE: usize = BalloonedCopyClone::PAGE;
        /// The clone's pages. The hole is `HOLE`, and everything else is data.
        const PAGES: usize = 520;
        const HOLE: std::ops::Range<usize> = 4..516;

        fn clone_with_a_long_hole() -> (BalloonedCopyClone, Uffd) {
            let (mut clone, uffd) = BalloonedCopyClone::new(PAGES);
            mark_holes(&mut clone.source, &HOLE.collect::<Vec<_>>());
            (clone, uffd)
        }

        fn waiting() -> VmState {
            VmState {
                hand_over: HandOverState::Waiting,
                ..BalloonedCopyClone::state()
            }
        }

        /// Hand the clone's hole over, and return when it is.
        fn hand_over(ctx: &VmContext<'_>, uffd: &Uffd) -> VmState {
            let mut state = waiting();
            state.hand_over_free_memory(ctx, uffd);
            match std::mem::replace(&mut state.hand_over, HandOverState::Not) {
                HandOverState::Started(thread) => thread.join(),
                _ => panic!("the hole was not handed over"),
            }
            state
        }

        fn unread_event(uffd: &Uffd) -> Option<Event> {
            uffd.read_event().expect("reading the userfaultfd")
        }

        #[test]
        fn a_touch_of_free_memory_never_reaches_the_server_and_its_neighbours_do() {
            let (clone, uffd) = clone_with_a_long_hole();
            let gate = Arc::new(ReplayGate::default());
            let ctx = VmContext {
                gate: &gate,
                ..clone.ctx()
            };
            let mut state = hand_over(&ctx, &uffd);

            for page in [HOLE.start, HOLE.end - 1] {
                FaultingWriter::spawn(clone.page(page), 7).finish("a write waits for the server");
            }
            let read = FaultingReader::spawn(clone.page(HOLE.start + 1));
            assert_eq!(read.finish("a read waits for the server").0, 0);
            assert!(unread_event(&uffd).is_none());

            for page in [HOLE.start - 1, HOLE.end] {
                let vcpu = FaultingReader::spawn(clone.page(page));
                wait_for_uffd_event(&uffd, "a fault on data");
                drain_events(&uffd, &ctx, &mut state).expect("serving");
                let (got, _) = vcpu.finish("a fault on data was not answered");
                assert_eq!(
                    got,
                    (page + 1) as u8,
                    "page {page} has the snapshot's bytes"
                );
            }
            assert_eq!(state.fault_count, 2);
            clone.unmap();
        }

        /// The state that `UFFDIO_UNREGISTER` can leave behind when a fault is under way during
        /// the call: a thread asleep on a page that is not registered any more, with its event
        /// queued. The window for it is microseconds, and the call wakes a thread that sleeps
        /// already, so the test makes the same state by mapping fresh memory over the page.
        fn left_asleep<T: Send + 'static>(
            address: usize,
            vcpu: FaultingThread<T>,
        ) -> FaultingThread<T> {
            vcpu.wait_until_asleep();
            let at = address as *mut libc::c_void;
            // SAFETY: MAP_FIXED over one page of this test's own mapping.
            let mapped = unsafe {
                libc::mmap(
                    at,
                    PAGE,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                    -1,
                    0,
                )
            };
            assert_eq!(mapped, at, "{}", std::io::Error::last_os_error());
            match vcpu.finish_within(Duration::from_millis(50)) {
                Ok(_) => panic!("the thread woke by itself, so this test would show nothing"),
                Err(vcpu) => vcpu,
            }
        }

        /// The VMM can touch a page of the hole before the hand-over has taken it. The server
        /// answers that fault like one on a short hole, and the exit line counts it apart, so
        /// that a fault on a long hole after the hand-over still shows. On the handler and on a
        /// fault worker.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_fault_on_the_hole_is_counted_by_whether_the_hand_over_had_ended() {
            for on_worker in [false, true] {
                let (clone, uffd) = clone_with_a_long_hole();
                let (base, mem_size, mappings) = (clone.base, clone.mem_size, clone.mappings);
                let source = Arc::new(clone.source);
                let gate = Arc::new(ReplayGate::default());
                let ctx = VmContext {
                    vm_id: "counted",
                    mappings: &mappings,
                    source: &source,
                    page_size: PAGE,
                    page_mask: !(PAGE - 1),
                    mem_size,
                    gate: &gate,
                };
                let mut state = waiting();
                if on_worker {
                    state.fault_workers = FaultWorkers::start(&uffd, &source, &ctx, None);
                    assert!(state.fault_workers.is_some());
                }
                let touch = |state: &mut VmState, page: usize| {
                    let vcpu = FaultingReader::spawn(base + page * PAGE);
                    while !vcpu.thread.is_finished() {
                        drain_events(&uffd, &ctx, state).expect("serving");
                    }
                    assert_eq!(vcpu.finish("the fault was served").0, 0);
                };

                touch(&mut state, HOLE.start);
                let (hand_over, release) = HandOver::held();
                state.hand_over = HandOverState::Started(hand_over);
                touch(&mut state, HOLE.start + 1);
                drop(release);
                while state.hand_over.running() {
                    std::thread::yield_now();
                }
                // The hand-over has ended and took nothing.
                touch(&mut state, HOLE.start + 2);

                let retired = state.retire_fault_workers();
                assert_eq!(
                    retired.map_or(0, |workers| workers.answered),
                    3 * u64::from(on_worker)
                );
                assert_eq!(
                    (state.hole_zero_filled, state.routing.holes_before_hand_over),
                    (3, 2),
                    "all, before the hand-over had ended; on a worker: {on_worker}"
                );
                drop(state);
                // SAFETY: this test's own mapping, with no thread left that uses it.
                unsafe { libc::munmap(base as *mut libc::c_void, mem_size) };
            }
        }

        /// Whoever reads the event of a thread that was left asleep wakes it: nothing else can.
        /// A read is answered with `UFFDIO_ZEROPAGE` and a write with `UFFDIO_COPY`, on the
        /// handler or on a fault worker.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_thread_that_was_left_asleep_is_woken() {
            for on_worker in [false, true] {
                let (clone, uffd) = clone_with_a_long_hole();
                let (base, mem_size, mappings) = (clone.base, clone.mem_size, clone.mappings);
                let source = Arc::new(clone.source);
                let gate = Arc::new(ReplayGate::default());
                let ctx = VmContext {
                    vm_id: "left-asleep",
                    mappings: &mappings,
                    source: &source,
                    page_size: PAGE,
                    page_mask: !(PAGE - 1),
                    mem_size,
                    gate: &gate,
                };
                let mut state = hand_over(&ctx, &uffd);
                if on_worker {
                    state.fault_workers = FaultWorkers::start(&uffd, &source, &ctx, None);
                    assert!(state.fault_workers.is_some());
                }

                // The hole is registered again for these two, so that they fall asleep.
                let read = base + HOLE.start * PAGE;
                uffd.register(read as *mut libc::c_void, 2 * PAGE)
                    .expect("registering");
                let reader = left_asleep(read, FaultingReader::spawn(read));
                let writer = left_asleep(read + PAGE, FaultingWriter::spawn(read + PAGE, 7));
                drain_events(&uffd, &ctx, &mut state).expect("serving");
                let reader = reader.finish_within(Duration::from_secs(5));
                let writer = writer.finish_within(Duration::from_secs(5));
                let woken = (reader.is_ok(), writer.is_ok());
                // Before a failure: a thread that sleeps in the kernel would outlive the test.
                uffd.wake(read as *mut libc::c_void, 2 * PAGE)
                    .expect("waking");
                assert_eq!(
                    woken,
                    (true, true),
                    "reader, writer; on a worker: {on_worker}"
                );
                assert_eq!(reader.ok().map(|(byte, _)| byte), Some(0));
                drop(state);
                // SAFETY: this test's own mapping, with no thread left that uses it.
                unsafe { libc::munmap(base as *mut libc::c_void, mem_size) };
            }
        }

        /// A page outside the userfaultfd that nobody took out of it has lost what the guest
        /// kept there: the kernel would answer it with zeros.
        #[test]
        fn a_page_that_left_the_userfaultfd_without_being_handed_over_fails_the_clone() {
            let (clone, uffd) = clone_with_a_long_hole();
            let gate = Arc::new(ReplayGate::default());
            let ctx = VmContext {
                gate: &gate,
                ..clone.ctx()
            };
            let mut state = hand_over(&ctx, &uffd);
            let data = clone.page(HOLE.end);
            let vcpu = left_asleep(data, FaultingReader::spawn(data));

            let served = drain_events(&uffd, &ctx, &mut state);
            uffd.wake(data as *mut libc::c_void, PAGE).expect("waking");
            vcpu.finish("the thread is asleep");
            assert!(served.is_err());
            clone.unmap();
        }

        /// A balloon gives back a range that reaches from data into the hole and out of it. The
        /// server hears about the data only, and all of it reads zeros afterwards.
        #[test]
        fn a_range_given_back_across_the_hole_reads_zeros() {
            let (clone, uffd) = clone_with_a_long_hole();
            let gate = Arc::new(ReplayGate::default());
            let ctx = VmContext {
                gate: &gate,
                ..clone.ctx()
            };
            let mut state = hand_over(&ctx, &uffd);
            for page in [HOLE.start, HOLE.end - 1] {
                FaultingWriter::spawn(clone.page(page), 7).finish("a write waits for the server");
            }

            let (from, len) = (clone.page(HOLE.start - 1), (HOLE.len() + 2) * PAGE);
            let balloon = std::thread::spawn(move || {
                // SAFETY: advising this test's own live mapping.
                unsafe { libc::madvise(from as *mut libc::c_void, len, libc::MADV_DONTNEED) }
            });
            while !balloon.is_finished() {
                drain_events(&uffd, &ctx, &mut state).expect("serving");
            }
            assert_eq!(balloon.join().expect("the balloon"), 0);
            assert_eq!(
                state.given_back.bytes,
                2 * PAGE as u64,
                "the pages beside the hole"
            );

            for page in [HOLE.start - 1, HOLE.start, HOLE.end - 1, HOLE.end] {
                let vcpu = FaultingReader::spawn(clone.page(page));
                while !vcpu.thread.is_finished() {
                    drain_events(&uffd, &ctx, &mut state).expect("serving");
                }
                assert_eq!(vcpu.finish("the fault was served").0, 0, "page {page}");
            }
            clone.unmap();
        }

        /// Two clones of one snapshot, with a page of data and a page of the hole each: what one
        /// writes the other does not see, and the snapshot keeps its bytes.
        #[test]
        fn two_clones_of_one_snapshot_stay_apart() {
            let (a, a_uffd) = clone_with_a_long_hole();
            let (b, b_uffd) = clone_with_a_long_hole();
            let gates = [
                Arc::new(ReplayGate::default()),
                Arc::new(ReplayGate::default()),
            ];
            let pages = [HOLE.start - 1, HOLE.start];
            let mut clones: Vec<_> = [(&a, &a_uffd), (&b, &b_uffd)]
                .into_iter()
                .zip(&gates)
                .map(|((clone, uffd), gate)| {
                    let ctx = VmContext {
                        gate,
                        source: &a.source,
                        ..clone.ctx()
                    };
                    let state = hand_over(&ctx, uffd);
                    (clone, uffd, ctx, state)
                })
                .collect();
            for (value, (clone, uffd, ctx, state)) in (0xA1..).zip(&mut clones) {
                for page in pages {
                    let vcpu = FaultingWriter::spawn(clone.page(page), value);
                    while !vcpu.thread.is_finished() {
                        drain_events(uffd, ctx, state).expect("serving");
                    }
                    vcpu.finish("the fault was served");
                }
            }
            for page in pages {
                let first = |clone: &BalloonedCopyClone| resident_bytes(clone.page(page))[0];
                assert_eq!((first(&a), first(&b)), (0xA1, 0xA2), "page {page}");
            }
            let PageSource::Copy { mmap, .. } = &a.source else {
                unreachable!()
            };
            assert_eq!(
                mmap[pages[0] * PAGE],
                pages[0] as u8 + 1,
                "the snapshot's byte"
            );
            assert_eq!(resident_bytes(b.page(pages[1]))[1..], [0; PAGE - 1]);
            drop(clones);
            a.unmap();
            b.unmap();
        }

        /// Replay copies nothing while the hand-over is under way, and a fault is answered.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn replay_waits_for_the_hand_over_and_answers_faults_meanwhile() {
            let (clone, uffd) = clone_with_a_long_hole();
            let gate = Arc::new(ReplayGate::default());
            let ctx = VmContext {
                gate: &gate,
                ..clone.ctx()
            };
            let mut state = waiting();
            let (hand_over, release) = HandOver::held();
            state.hand_over = HandOverState::Started(hand_over);
            let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
            let mut recorded = PageSet::empty(clone.mem_size as u64);
            recorded.insert_range(0, PAGE as u64);
            let recorded = Arc::new(recorded.by_first_touch());
            let vcpu = FaultingReader::spawn(clone.page(1));

            let mut replay = Box::pin(replay_working_set(&ctx, &async_uffd, recorded, &mut state));
            while !vcpu.thread.is_finished() {
                let ended = tokio::time::timeout(Duration::from_millis(5), replay.as_mut()).await;
                assert!(ended.is_err(), "replay ended during the hand-over");
            }
            vcpu.finish("the fault was served");
            assert_eq!(
                resident_pages(clone.base, PAGES),
                [1],
                "only the fault's page"
            );
            drop(release);
            replay.await.expect("replaying");
            assert_eq!(resident_pages(clone.base, PAGES), [0, 1]);
            drop(async_uffd);
            clone.unmap();
        }

        /// Replay installs the recorded pages on both sides of the hole and nothing in it, also
        /// when the run was planned before the hole was known.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn replay_installs_what_is_recorded_around_the_hole_and_nothing_in_it() {
            for hole_is_known in [true, false] {
                let (clone, uffd) = clone_with_a_long_hole();
                let gate = Arc::new(ReplayGate::default());
                let ctx = VmContext {
                    gate: &gate,
                    ..clone.ctx()
                };
                let mut state = hand_over(&ctx, &uffd);
                let unknown;
                let ctx = if hole_is_known {
                    ctx
                } else {
                    unknown = BalloonedCopyClone::new(PAGES);
                    VmContext {
                        source: &unknown.0.source,
                        ..ctx
                    }
                };
                let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
                let mut recorded = PageSet::empty(clone.mem_size as u64);
                recorded.insert_range(2 * PAGE as u64, (PAGES - 3) as u64 * PAGE as u64);
                let recorded = std::sync::Arc::new(recorded.by_first_touch());

                let outcome = replay_working_set(&ctx, &async_uffd, recorded, &mut state).await;
                assert_eq!(
                    outcome.expect("replay"),
                    Replay::Finished {
                        refused_segments: 0,
                        filled_holes_mapped: 0
                    }
                );
                assert_eq!(
                    resident_pages(clone.base, PAGES),
                    [2, 3, 516, 517, 518],
                    "the hole is known: {hole_is_known}"
                );
                drop(async_uffd);
                clone.unmap();
            }
        }

        /// Clones whose holes stay: on arm64 a nested one pays for each copy-on-write of the
        /// kernel's zero page with all of its stage-2 mappings, and a probe's writes are counted
        /// by the server.
        #[test]
        fn a_nested_clone_and_a_tracked_clone_keep_their_holes() {
            for tracked in [false, true] {
                let (mut clone, uffd) = clone_with_a_long_hole();
                match &mut clone.source {
                    PageSource::Copy { track, .. } if tracked => {
                        *track = Some(WriteTracker::new(clone.mem_size as u64));
                    }
                    source => serve_as_nv2(source),
                }
                let gate = Arc::new(ReplayGate::default());
                let ctx = VmContext {
                    gate: &gate,
                    ..clone.ctx()
                };
                let mut state = waiting();
                state.hand_over_free_memory(&ctx, &uffd);
                assert!(matches!(state.hand_over, HandOverState::Not));
                assert!(gate.handed_over.get().is_none());
                clone.unmap();
            }
        }
    }

    /// A hole in the memory file reads as zeros, so a fault on one is answered with zeros and
    /// not with whatever the mapping holds there. It is recorded like any other fault: a later
    /// clone touches the same page, and its replay fills a recorded hole with zeros. A page
    /// outside the holes is served from the snapshot and recorded as before.
    #[test]
    fn a_fault_on_a_snapshot_hole_reads_zero_and_is_recorded() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (mut clone, uffd) = FaultAroundClone::new(0, 0, 4);
        mark_holes(&mut clone.source, &[2]);
        let mut state = clone.state();
        let recorded = |state: &VmState| -> Vec<(u64, u64)> {
            state
                .recorded
                .as_ref()
                .expect("this clone records")
                .runs()
                .map(|run| (run.offset, run.len))
                .collect()
        };

        assert_eq!(
            clone.touch(&uffd, &mut state, 2),
            0,
            "a fault on a hole must read zeros, not the mapping's byte 3"
        );
        assert_eq!(
            recorded(&state),
            vec![(2 * PAGE as u64, PAGE as u64)],
            "a fault on a hole must enter the recorded working set"
        );
        assert_eq!(state.hole_zero_filled, 1);
        assert_eq!(
            state.given_back.zero_filled, 0,
            "a hole is not memory the balloon gave back"
        );

        assert_eq!(
            clone.touch(&uffd, &mut state, 0),
            1,
            "a page outside the holes comes from the snapshot"
        );
        assert_eq!(
            recorded(&state),
            vec![(0, PAGE as u64), (2 * PAGE as u64, PAGE as u64)]
        );
        assert_eq!(state.hole_zero_filled, 1);
        clone.unmap();
    }

    /// A fault on a hole that is parked behind an unread REMOVE is still answered with zeros
    /// when its retry goes through: the retry asks the same question the first attempt did.
    #[test]
    fn a_parked_fault_on_a_snapshot_hole_is_answered_with_zeros() {
        let (mut clone, uffd) =
            FaultAroundClone::with_features(0, 0, 4, userfaultfd::FeatureFlags::EVENT_REMOVE);
        mark_holes(&mut clone.source, &[2]);
        let ctx = clone.ctx();
        let mut state = clone.state();
        // One event a read: the fault is read ahead of the event queued behind it.
        state.read_batch = 1;

        // A REMOVE left unread: the kernel refuses every populate ioctl until the event is
        // read and the thread inside madvise has run again.
        let balloon = clone.inflate(&uffd, 0);
        let vcpu = FaultingReader::spawn(clone.region_addr(2));
        vcpu.wait_until_asleep();

        let outcome = drain_events(&uffd, &ctx, &mut state).expect("a refused fault is parked");
        assert_eq!(outcome, DrainOutcome::QueueDrained);
        assert_eq!(
            state
                .parked_faults
                .by_page
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![clone.region_addr(2)],
            "the fault is read ahead of the unread REMOVE, so its answer is refused"
        );

        let deadline = std::time::Instant::now() + MAX_PARKED_WAIT / 2;
        while !state.parked_faults.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the parked fault never resolved after the REMOVE event was read"
            );
            assert!(
                retry_parked_faults(&ctx, &uffd, &mut state).expect("retrying the parked fault"),
                "the clone is alive; a retry must not report it gone"
            );
            std::thread::sleep(PARKED_RETRY_DELAY);
        }
        let (got, _) = vcpu.finish("the vCPU is still asleep after its parked fault resolved");
        assert_eq!(
            got, 0,
            "a parked fault on a hole gets zeros, not the snapshot's bytes"
        );
        assert_eq!(state.hole_zero_filled, 1);
        assert_eq!(state.given_back.zero_filled, 0);
        assert_eq!(balloon.join().expect("balloon thread"), 0, "madvise");
        clone.unmap();
    }

    /// Set by [`hold_until_released`] once a thread is inside it.
    static HELD_IN_HANDLER: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    /// Lets the thread inside [`hold_until_released`] return.
    static RELEASE_HANDLER: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    /// A SIGUSR1 handler that keeps its thread inside it until [`RELEASE_HANDLER`] is set. A
    /// thread asleep in a userfault that receives the signal leaves the fault, runs this, and
    /// runs its faulting instruction again only once released.
    extern "C" fn hold_until_released(_signal: libc::c_int) {
        HELD_IN_HANDLER.store(true, std::sync::atomic::Ordering::SeqCst);
        while !RELEASE_HANDLER.load(std::sync::atomic::Ordering::SeqCst) {
            std::hint::spin_loop();
        }
    }

    /// A write fault on a hole is answered with a private page of zeros, mapped writable, and
    /// not with the kernel's zero page. On the zero page the guest's write would fault again
    /// at once for the kernel's copy-on-write. It holds for a fault that was parked and is
    /// answered by a retry, which carries the fault's write flag.
    ///
    /// Once a write has run, a private page of zeros and the zero page plus its copy-on-write
    /// both leave a private page, so the test looks before the write runs again. The fault is
    /// parked behind an unread REMOVE, then the writer is taken out of its fault into a
    /// SIGUSR1 handler that holds it, and the retry answers the fault while nothing waits on
    /// it. The page is then exclusive only if the answer was a private copy. Released, the
    /// writer stores again. Its fault count is not asserted: delivering the signal can fault
    /// on the thread's fresh stack, so the count does not isolate the store.
    #[test]
    fn a_parked_write_fault_on_a_snapshot_hole_gets_a_private_page_of_zeros() {
        // SAFETY: an all-zero sigaction is valid; the handler only touches atomics.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = hold_until_released as extern "C" fn(libc::c_int) as usize;
        // SAFETY: installing a handler for SIGUSR1, which nothing else in this test uses.
        let rc = unsafe { libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()) };
        assert_eq!(rc, 0, "sigaction: {}", std::io::Error::last_os_error());

        let (mut clone, uffd) =
            FaultAroundClone::with_features(0, 0, 4, userfaultfd::FeatureFlags::EVENT_REMOVE);
        mark_holes(&mut clone.source, &[2]);
        let ctx = clone.ctx();
        let mut state = clone.state();
        // One event a read: the fault is read ahead of the event queued behind it.
        state.read_batch = 1;

        let balloon = clone.inflate(&uffd, 0);
        let writer = FaultingWriter::spawn(clone.region_addr(2), 0x5A);
        writer.wait_until_asleep();
        let outcome = drain_events(&uffd, &ctx, &mut state).expect("a refused fault is parked");
        assert_eq!(outcome, DrainOutcome::QueueDrained);
        let parked: Vec<(usize, bool)> = state
            .parked_faults
            .by_page
            .iter()
            .map(|(page, parked)| (*page, parked.write))
            .collect();
        assert_eq!(
            parked,
            vec![(clone.region_addr(2), true)],
            "the write fault is parked behind the unread REMOVE, as a write"
        );

        // Out of its fault: the event is read, so the fault stays parked and unanswered.
        // SAFETY: tgkill to a thread of this process.
        let rc =
            unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), writer.tid, libc::SIGUSR1) };
        assert_eq!(rc, 0, "tgkill: {}", std::io::Error::last_os_error());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !HELD_IN_HANDLER.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the writer never left its fault for the signal handler"
            );
            std::thread::yield_now();
        }

        let deadline = std::time::Instant::now() + MAX_PARKED_WAIT / 2;
        while !state.parked_faults.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the parked fault never resolved after the REMOVE event was read"
            );
            assert!(
                retry_parked_faults(&ctx, &uffd, &mut state).expect("retrying the parked fault"),
                "the clone is alive; a retry must not report it gone"
            );
            std::thread::sleep(PARKED_RETRY_DELAY);
        }
        let answered = pagemap_flags(clone.region_addr(2));
        let bytes = resident_bytes(clone.region_addr(2));

        RELEASE_HANDLER.store(true, std::sync::atomic::Ordering::SeqCst);
        writer.finish("the writer never returned from its signal handler");
        assert_eq!(balloon.join().expect("balloon thread"), 0, "madvise");

        assert_eq!(
            answered,
            (true, true),
            "a parked write fault on a hole must get a private page of zeros, not the kernel's \
             zero page its write would fault on again"
        );
        assert!(bytes.iter().all(|byte| *byte == 0), "the answer is zeros");
        assert_eq!(clone.byte(2), 0x5A);
        assert_eq!(state.hole_zero_filled, 1);
        clone.unmap();
    }

    /// A write fault on a hole gets a private page of zeros, mapped writable, and a read fault
    /// on a hole the kernel's shared zero page. Once the write has run, its end state cannot
    /// tell a private copy from the zero page plus the kernel's copy-on-write, which leaves a
    /// private page too: [`a_parked_write_fault_on_a_snapshot_hole_gets_a_private_page_of_zeros`]
    /// looks at the page before the write runs again. This one runs the copy of zeros at the
    /// host's base page on the direct path, and checks what it leaves.
    #[test]
    fn a_write_fault_on_a_snapshot_hole_gets_a_private_page_and_a_read_the_zero_page() {
        let (mut clone, uffd) = FaultAroundClone::new(0, 0, 4);
        mark_holes(&mut clone.source, &[1, 2]);
        let mut state = clone.state();

        assert_eq!(clone.touch(&uffd, &mut state, 1), 0, "page 1 is a hole");
        assert_eq!(
            pagemap_flags(clone.region_addr(1)),
            (true, false),
            "a read fault on a hole maps the kernel's zero page"
        );

        let writer = FaultingWriter::spawn(clone.region_addr(2), 0x5A);
        writer.wait_until_asleep();
        let outcome = drain_events(&uffd, &clone.ctx(), &mut state).expect("serving the fault");
        assert_eq!(outcome, DrainOutcome::QueueDrained);
        writer.finish("the writer is still asleep after its fault was served");
        assert_eq!(
            pagemap_flags(clone.region_addr(2)),
            (true, true),
            "the written page is the clone's own"
        );
        let bytes = resident_bytes(clone.region_addr(2));
        assert_eq!(bytes[0], 0x5A, "the write landed");
        assert!(
            bytes[1..].iter().all(|byte| *byte == 0),
            "the rest of the page is zeros, not the snapshot's byte 3"
        );
        assert_eq!(state.hole_zero_filled, 2);
        clone.unmap();
    }

    /// An NV2 clone's guest writes the pages it reads sooner or later, and on arm64 the
    /// copy-on-write of the kernel's zero page drops every nested stage-2 mapping. So every
    /// zero answer of an NV2 clone is a private page of zeros, for a read fault on a hole and
    /// on a page the balloon gave back alike, and the write that follows takes no fault.
    #[test]
    fn an_nv2_clone_answers_every_zero_fault_with_a_private_page() {
        let (mut clone, uffd) =
            FaultAroundClone::with_features(0, 0, 4, userfaultfd::FeatureFlags::EVENT_REMOVE);
        mark_holes(&mut clone.source, &[2]);
        serve_as_nv2(&mut clone.source);
        let mut state = clone.state();
        give_back(&clone, &uffd, &mut state, 1, 3);

        assert_eq!(
            clone.touch(&uffd, &mut state, 1),
            0,
            "page 1 was given back"
        );
        assert_eq!(
            pagemap_flags(clone.region_addr(1)),
            (true, true),
            "an NV2 clone's read fault on a given-back page must get a private page of zeros"
        );
        assert_eq!(clone.touch(&uffd, &mut state, 2), 0, "page 2 is a hole");
        assert_eq!(
            pagemap_flags(clone.region_addr(2)),
            (true, true),
            "an NV2 clone's read fault on a hole must get a private page of zeros"
        );
        assert!(resident_bytes(clone.region_addr(2))
            .iter()
            .all(|byte| *byte == 0));
        assert_eq!(state.given_back.zero_filled, 1);
        assert_eq!(state.hole_zero_filled, 1);

        let faults = FaultingWriter::spawn(clone.region_addr(2), 0x5A)
            .finish("a write to a page this clone owns cannot reach the server");
        assert_eq!(
            faults, 0,
            "the page is mapped writable, so its write takes no fault"
        );
        clone.unmap();
    }

    /// Replay fills a recorded page that is a hole in the memory file without reading the
    /// file: an earlier clone touched it, so this one should not fault for it. On ordinary
    /// memory it maps the kernel's shared zero page there, as a read fault on the hole would,
    /// so a replaying clone holds no memory for zeros an earlier clone only read, and a later
    /// write is the kernel's own copy-on-write. An NV2 clone gets private pages of zeros
    /// ([`VmContext::zero_fill`]). A recorded page the balloon has given back is stepped over
    /// as before. Here a given-back page and a hole meet, and a second recorded run is all
    /// holes. The source has no write set (a generation from before the create's probe, or one
    /// whose create recorded none), so every recorded hole of an ordinary clone gets the zero
    /// page.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replay_maps_recorded_snapshot_holes_to_the_zero_page_and_nv2_gets_private_zeros() {
        const PAGE: usize = BalloonedCopyClone::PAGE;
        for nv2 in [false, true] {
            let (mut clone, uffd) = BalloonedCopyClone::new(16);
            mark_holes(&mut clone.source, &[6, 10, 11]);
            if nv2 {
                serve_as_nv2(&mut clone.source);
            }
            let ctx = clone.ctx();
            let mut state = BalloonedCopyClone::state();
            remember_removed(&ctx, &mut state.removed, clone.page(5), clone.page(6));
            let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
            let mut recorded = PageSet::empty(clone.mem_size as u64);
            recorded.insert_range((4 * PAGE) as u64, (5 * PAGE) as u64);
            recorded.insert_range((10 * PAGE) as u64, (2 * PAGE) as u64);

            let outcome = replay_working_set(
                &ctx,
                &async_uffd,
                std::sync::Arc::new(recorded.by_first_touch()),
                &mut state,
            )
            .await
            .expect("replay");
            assert_eq!(
                outcome,
                Replay::Finished {
                    refused_segments: 0,
                    filled_holes_mapped: 0,
                },
                "nv2={nv2}"
            );
            assert_eq!(
                resident_pages(clone.base, 16),
                vec![4, 6, 7, 8, 10, 11],
                "nv2={nv2}: replay populates the recorded pages 4..9 except the given-back page \
                 5, and the recorded run 10..12 of holes"
            );
            let (kind, want) = if nv2 {
                ("a private page of zeros", (true, true))
            } else {
                ("the kernel's zero page", (true, false))
            };
            for page in [6, 10, 11] {
                assert_eq!(
                    pagemap_flags(clone.page(page)),
                    want,
                    "nv2={nv2}: replay must fill the recorded hole at page {page} with {kind}"
                );
                assert!(
                    resident_bytes(clone.page(page))
                        .iter()
                        .all(|byte| *byte == 0),
                    "nv2={nv2}: replay fills the hole at page {page} with zeros, not the \
                     snapshot's bytes"
                );
            }
            // SAFETY: pages of this test's own mapping, which the line above showed resident.
            let bytes = unsafe {
                [
                    std::ptr::read_volatile(clone.page(4) as *const u8),
                    std::ptr::read_volatile(clone.page(7) as *const u8),
                    std::ptr::read_volatile(clone.page(8) as *const u8),
                ]
            };
            assert_eq!(
                bytes,
                [5, 8, 9],
                "nv2={nv2}: pages 4, 7 and 8 hold the snapshot's bytes"
            );
            assert_eq!(state.fault_count, 0, "nv2={nv2}: nothing faulted");

            // A write to a replayed hole never reaches the server: on the zero page it is the
            // kernel's copy-on-write, and an NV2 clone's page is its own already.
            FaultingWriter::spawn(clone.page(10), 0x5A)
                .finish("a write to a replayed hole reached the server, which nothing runs here");
            // SAFETY: a resident page of this test's own mapping.
            let written = unsafe { std::ptr::read_volatile(clone.page(10) as *const u8) };
            assert_eq!(written, 0x5A, "nv2={nv2}");
            drop(async_uffd);
            clone.unmap();
        }
    }

    /// A recorded hole the generation's write set names is written soon after restore, so
    /// replay gives it private zeros: a write to the zero page would be a copy-on-write whose
    /// stage-2 unmap flushes the VM's TLB. A recorded hole the set does not name keeps the zero
    /// page. Holes 6, 10 and 11 are recorded and the set names 10 alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replay_gives_the_write_sets_recorded_holes_private_zeros() {
        const PAGE: usize = BalloonedCopyClone::PAGE;
        let (mut clone, uffd) = BalloonedCopyClone::new(16);
        mark_holes(&mut clone.source, &[6, 10, 11]);
        give_write_set(&mut clone.source, &[10, 13]);
        let ctx = clone.ctx();
        let mut state = BalloonedCopyClone::state();
        let async_uffd = register_uffd(uffd).expect("registering the userfaultfd");
        let mut recorded = PageSet::empty(clone.mem_size as u64);
        recorded.insert_range((4 * PAGE) as u64, (5 * PAGE) as u64);
        recorded.insert_range((10 * PAGE) as u64, (2 * PAGE) as u64);

        let outcome = replay_working_set(
            &ctx,
            &async_uffd,
            std::sync::Arc::new(recorded.by_first_touch()),
            &mut state,
        )
        .await
        .expect("replay");
        assert_eq!(
            outcome,
            Replay::Finished {
                refused_segments: 0,
                filled_holes_mapped: 0,
            }
        );
        assert_eq!(resident_pages(clone.base, 16), vec![4, 5, 6, 7, 8, 10, 11]);
        assert_eq!(
            pagemap_flags(clone.page(10)),
            (true, true),
            "the recorded hole the write set names gets a private page of zeros"
        );
        for page in [6, 11] {
            assert_eq!(
                pagemap_flags(clone.page(page)),
                (true, false),
                "the recorded hole at page {page}, which the write set does not name, gets the \
                 kernel's zero page"
            );
        }
        for page in [6, 10, 11] {
            assert!(resident_bytes(clone.page(page))
                .iter()
                .all(|byte| *byte == 0));
        }
        assert_eq!(state.fault_count, 0, "nothing faulted");
        drop(async_uffd);
        clone.unmap();
    }

    /// The write set splits a run of holes where a range of it begins or ends.
    #[test]
    fn the_write_set_splits_a_hole_run_at_its_edges() {
        const P: usize = 4096;
        let set = WrittenPages::parse(&format!("{} {}\n{} {}\n", 6 * P, P, 2 * P, 2 * P)).unwrap();
        assert_eq!(set.run_at(0, 8 * P, P), (false, 2 * P));
        assert_eq!(set.run_at(2 * P, 6 * P, P), (true, 2 * P));
        assert_eq!(set.run_at(3 * P, P, P), (true, P));
        assert_eq!(set.run_at(4 * P, 4 * P, P), (false, 2 * P));
        assert_eq!(set.run_at(6 * P, 2 * P, P), (true, P));
        assert_eq!(set.run_at(7 * P, 4 * P, P), (false, 4 * P));
        assert!(WrittenPages::parse("4096\n").is_err());
    }

    /// The serve reads the set a restore of the generation would populate: none without a
    /// sidecar, the provisional one its create recorded, and none for a sidecar it cannot
    /// parse, so every recorded hole then gets the zero page.
    #[test]
    fn the_serve_reads_the_generations_write_set() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory.bin");
        let config = dir.path().join("config.json");
        std::fs::write(&memory, vec![0u8; 16 * 4096]).unwrap();
        std::fs::write(&config, b"{}").unwrap();
        assert!(WrittenPages::of_generation(&memory, &config).is_none());
        let target =
            crate::storage::write_set::Target::at_restore(dir.path(), &memory, &config).unwrap();
        std::fs::write(target.provisional(), "40960 8192\n4096 4096\n").unwrap();
        let set = WrittenPages::of_generation(&memory, &config).expect("the provisional set");
        assert_eq!(set.0, vec![(4096, 8192), (40960, 49152)]);
        std::fs::write(target.provisional(), "40960\n").unwrap();
        assert!(WrittenPages::of_generation(&memory, &config).is_none());
    }

    /// Fault-around steps over a hole in the memory file inside another fault's granule. The
    /// guest's own touch of the hole then reads zeros.
    #[test]
    fn fault_around_steps_over_snapshot_holes() {
        const PAGE: usize = FaultAroundClone::PAGE;
        // Granules of four pages: pages 0..4 are one granule.
        let (mut clone, uffd) = FaultAroundClone::new(4, 0, 8);
        mark_holes(&mut clone.source, &[2]);
        let mut state = clone.state();

        assert_eq!(
            clone.touch(&uffd, &mut state, 0),
            1,
            "page 0 comes from the snapshot"
        );
        assert_eq!(
            clone.resident_region_pages(),
            vec![0, 1, 3],
            "fault-around populates the granule around page 0 except the hole at page 2"
        );
        assert_eq!(state.fault_around.extra_bytes, 2 * PAGE as u64);
        assert_eq!(
            clone.touch(&uffd, &mut state, 2),
            0,
            "the guest's own touch of the hole reads zeros"
        );
        assert_eq!(state.hole_zero_filled, 1);
        assert_eq!(clone.resident_guard_pages(), 0);
        clone.unmap();
    }

    /// A fault on a hole is answered with zeros, and fault-around then populates the rest of
    /// its granule from the snapshot, as after any other demand fault. Only a page the balloon
    /// gave back turns fault-around off for its fault, because the guest is reusing free
    /// memory there. A hole among data is a page of zeros and says nothing about its
    /// neighbours.
    #[test]
    fn fault_around_runs_after_a_fault_on_a_snapshot_hole() {
        const PAGE: usize = FaultAroundClone::PAGE;
        // Granules of four pages: pages 0..4 are one granule.
        let (mut clone, uffd) = FaultAroundClone::new(4, 0, 8);
        mark_holes(&mut clone.source, &[2]);
        let mut state = clone.state();

        assert_eq!(clone.touch(&uffd, &mut state, 2), 0, "page 2 is a hole");
        assert_eq!(
            clone.resident_region_pages(),
            vec![0, 1, 2, 3],
            "fault-around populates the granule around the hole at page 2"
        );
        for page in [0, 1, 3] {
            assert_eq!(
                clone.byte(page),
                page as u8 + 1,
                "page {page} holds the snapshot's bytes"
            );
        }
        assert_eq!(state.fault_around.extra_bytes, 3 * PAGE as u64);
        assert_eq!(state.hole_zero_filled, 1);
        assert_eq!(clone.resident_guard_pages(), 0);
        clone.unmap();
    }

    /// On memory whose page is the host's base page, a read fault answered with zeros maps
    /// the kernel's shared zero page, for a hole and for a page the balloon gave back alike,
    /// so free memory the guest reads costs the clone none. The guest's first write to such a
    /// page is the kernel's own copy-on-write fault: no event reaches the server, and the page
    /// becomes the clone's.
    #[test]
    fn a_zero_answer_to_a_read_maps_the_kernels_zero_page() {
        let (mut clone, uffd) =
            FaultAroundClone::with_features(0, 0, 5, userfaultfd::FeatureFlags::EVENT_REMOVE);
        mark_holes(&mut clone.source, &[2]);
        let mut state = clone.state();
        give_back(&clone, &uffd, &mut state, 1, 3);

        assert_eq!(
            clone.touch(&uffd, &mut state, 0),
            1,
            "page 0 comes from the snapshot"
        );
        // Control: a private copy reads as exclusive, so the instrument tells the two apart.
        assert_eq!(
            pagemap_flags(clone.region_addr(0)),
            (true, true),
            "the snapshot's page is a private copy"
        );
        assert_eq!(
            clone.touch(&uffd, &mut state, 1),
            0,
            "page 1 was given back"
        );
        assert_eq!(
            pagemap_flags(clone.region_addr(1)),
            (true, false),
            "the given-back page must map the kernel's zero page, not a private copy of zeros"
        );
        assert_eq!(clone.touch(&uffd, &mut state, 2), 0, "page 2 is a hole");
        assert_eq!(
            pagemap_flags(clone.region_addr(2)),
            (true, false),
            "the hole must map the kernel's zero page, not a private copy of zeros"
        );
        assert_eq!(state.given_back.zero_filled, 1);
        assert_eq!(state.hole_zero_filled, 1);

        // Control: a write whose fault reaches the server sleeps in the kernel until the server
        // answers it, so a write that returns on its own never reached the server.
        let blocked = FaultingWriter::spawn(clone.region_addr(4), 0x11);
        blocked.wait_until_asleep();
        let outcome = drain_events(&uffd, &clone.ctx(), &mut state).expect("serving the fault");
        assert_eq!(outcome, DrainOutcome::QueueDrained);
        blocked.finish("the write to page 4 is still blocked after its fault was served");

        let faults = FaultingWriter::spawn(clone.region_addr(2), 0x5A)
            .finish_within(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("the write to the zero page reached the server"));
        assert_eq!(
            faults, 1,
            "the write to the zero page is one copy-on-write fault in the kernel"
        );
        assert_eq!(clone.byte(2), 0x5A);
        assert_eq!(
            pagemap_flags(clone.region_addr(2)),
            (true, true),
            "after the write the page is the clone's own"
        );
        clone.unmap();
    }

    /// The context of a clone served from `source` whose page is `page_size`.
    fn zero_fill_ctx(source: &PageSource, page_size: usize) -> VmContext<'_> {
        VmContext {
            vm_id: "zero-fill",
            mappings: &[],
            source,
            page_size,
            page_mask: !(page_size - 1),
            mem_size: HUGE_PAGE_2M,
            gate: test_gate(),
        }
    }

    /// A zero answer is the kernel's zero page only for a read fault on ordinary memory. A
    /// write fault, any fault of an NV2 clone, hugetlb memory, and a clone whose
    /// `UFFDIO_ZEROPAGE` has been refused with EINVAL get a private copy of zeros. The harness
    /// has no memory on which `UFFDIO_ZEROPAGE` fails with EINVAL and the copy that answers it
    /// instead succeeds: hugetlb memory refuses both at a 4 KiB granule, and at its own page
    /// size it never asks for the zero page. So this tests the decision.
    #[test]
    fn a_zero_answer_is_the_zero_page_only_for_a_read_on_ordinary_memory() {
        let source = |nv2: bool| PageSource::Copy {
            mmap: Arc::new(
                memmap2::MmapMut::map_anon(HUGE_PAGE_2M)
                    .expect("mapping a snapshot")
                    .make_read_only()
                    .expect("sealing the snapshot"),
            ),
            fault_around: 0,
            replay: ReplayPoolSlot::new(1),
            faults: FaultPoolSlot::default(),
            holes: FileHoles::default(),
            nv2,
            residency: true,
            written: None,
            track: None,
        };
        let (plain, nv2) = (source(false), source(true));
        let base = usize::try_from(host_page_size()).expect("a host page size");

        let cases = [
            (
                "a read on ordinary memory",
                &plain,
                base,
                false,
                false,
                ZeroFill::SharedZeroPage,
            ),
            ("a write", &plain, base, true, false, ZeroFill::PrivateCopy),
            (
                "a read by an NV2 clone",
                &nv2,
                base,
                false,
                false,
                ZeroFill::PrivateCopy,
            ),
            (
                "a read on hugetlb memory",
                &plain,
                HUGE_PAGE_2M,
                false,
                false,
                ZeroFill::PrivateCopy,
            ),
            (
                "a read after a refused UFFDIO_ZEROPAGE",
                &plain,
                base,
                false,
                true,
                ZeroFill::PrivateCopy,
            ),
        ];
        for (case, source, page_size, write, refused, want) in cases {
            assert_eq!(
                zero_fill_ctx(source, page_size).zero_fill(write, refused),
                want,
                "{case}"
            );
        }

        let ordinary = zero_fill_ctx(&plain, base);
        assert!(matches!(
            ordinary.resolution(Some(ZeroFill::SharedZeroPage)),
            Resolution::ZeroPage
        ));
        assert!(matches!(
            ordinary.resolution(Some(ZeroFill::PrivateCopy)),
            Resolution::CopyZeros
        ));
        assert!(matches!(
            ordinary.resolution(None),
            Resolution::CopySnapshot(_)
        ));
        assert_eq!(
            ordinary.resolution(Some(ZeroFill::SharedZeroPage)).ioctl(),
            "UFFDIO_ZEROPAGE"
        );
        assert_eq!(
            ordinary.resolution(Some(ZeroFill::PrivateCopy)).ioctl(),
            "UFFDIO_COPY"
        );
    }

    /// The hole walk runs on an open file description of its own, so the served descriptor's
    /// file offset stays where it was, however long the walk takes.
    #[test]
    fn the_hole_walk_leaves_the_served_file_offset_alone() {
        let page = usize::try_from(host_page_size()).expect("a host page size");
        let memfd = memfd_with_pages(c"fcvm-holes-offset", 8, &[(0, 0xAB), (3, 0xCD)]);
        // SAFETY: lseek on a descriptor this test owns.
        let set = unsafe { libc::lseek(memfd.as_raw_fd(), 5, libc::SEEK_SET) };
        assert_eq!(set, 5, "control: the served descriptor's offset is set");
        let walk = open_for_hole_walk(&memfd).expect("opening the memory file again");
        let holes = HoleMap::from_file(&walk, 8 * page).expect("mapping the holes");
        assert_eq!(
            holes.bytes(),
            6 * page,
            "control: the walk mapped the holes"
        );
        // SAFETY: lseek on a descriptor this test owns; SEEK_CUR with 0 moves nothing.
        let offset = unsafe { libc::lseek(memfd.as_raw_fd(), 0, libc::SEEK_CUR) };
        assert_eq!(
            offset, 5,
            "the walk must not move the served descriptor's file offset"
        );
    }

    /// `bind` makes the socket exist and accept connects before `run` is ever polled, which is
    /// what a published ready record promises (#2388). A later `run` serves on that socket
    /// instead of binding a second one.
    #[tokio::test]
    async fn a_bound_server_accepts_a_connect_before_run_is_polled() {
        let memfd = memfd_with_pages(c"fcvm-bind-first", 4, &[(0, 0xAB)]);
        let image = PathBuf::from(format!("/proc/self/fd/{}", memfd.as_raw_fd()));
        let dir = tempfile::tempdir().expect("a socket directory");
        let server = UffdServer::new(
            "bindfirst".to_string(),
            &image,
            &dir.path().join("config.json"),
            &dir.path().join("snapshot.lock"),
            SocketAt::Shared(dir.path()),
            ServeShape {
                backing: UffdBacking::Copy,
                prefetch: Prefetch::Off,
                record_window: Duration::ZERO,
                fault_around: FaultAround::OFF,
                replay_threads: ReplayThreads::ONE,
                replay_limit: ReplayLimit::NONE,
                working_set_key: WorkingSetKey::UNKEYED,
                nv2: false,
                track_writes: None,
            },
        )
        .await
        .expect("serving the memfd");
        assert!(
            !server.socket_path().exists(),
            "nothing binds the socket in new"
        );

        server.bind().expect("binding");
        server.bind().expect("binding twice is a no-op");
        assert!(server.socket_path().exists(), "bind makes the socket");
        // The stand-in connects now, before `run` exists: it only gets in if the socket is
        // bound and listening. It stays alive until `run` has returned, so an accept of its
        // connection pins a live process.
        let mut vmm = connect_stand_in_vmm(server.socket_path());

        let cancel = tokio_util::sync::CancellationToken::new();
        let server = Arc::new(server);
        let running = tokio::spawn({
            let server = Arc::clone(&server);
            let cancel = cancel.clone();
            async move { server.run(cancel).await }
        });
        cancel.cancel();
        running
            .await
            .expect("the run task joins")
            .expect("run serves on the bound socket");
        vmm.kill().ok();
        vmm.wait().ok();
    }

    /// A COPY-mode server maps the holes of its memory file once `run` has bound its socket,
    /// not in `new`, so a memory file of millions of data runs does not delay the bind, and
    /// it publishes the map whole for its clones to share through the page source. The memory
    /// file here is a memfd reached through /proc, whose holes are exactly the pages never
    /// written, on any host filesystem.
    #[tokio::test]
    async fn a_copy_mode_server_maps_the_holes_of_its_memory_file_after_it_binds() {
        let page = usize::try_from(host_page_size()).expect("a host page size");
        let memfd = memfd_with_pages(c"fcvm-served-holes", 16, &[(0, 0xAB), (9, 0xAB)]);
        let image = PathBuf::from(format!("/proc/self/fd/{}", memfd.as_raw_fd()));
        let dir = tempfile::tempdir().expect("a socket directory");
        let server = Arc::new(
            UffdServer::new(
                "holes".to_string(),
                &image,
                &dir.path().join("config.json"),
                &dir.path().join("snapshot.lock"),
                SocketAt::Shared(dir.path()),
                ServeShape {
                    backing: UffdBacking::Copy,
                    prefetch: Prefetch::Off,
                    record_window: Duration::ZERO,
                    fault_around: FaultAround::OFF,
                    replay_threads: ReplayThreads::ONE,
                    replay_limit: ReplayLimit::NONE,
                    working_set_key: WorkingSetKey::UNKEYED,
                    nv2: false,
                    track_writes: None,
                },
            )
            .await
            .expect("serving the memfd"),
        );
        let PageSource::Copy { holes, .. } = &*server.source else {
            panic!("a copy-mode server has a COPY page source");
        };
        assert_eq!(
            holes.state(),
            "building",
            "the map must not be built before the server binds its socket"
        );

        let cancel = tokio_util::sync::CancellationToken::new();
        let running = tokio::spawn({
            let server = Arc::clone(&server);
            let cancel = cancel.clone();
            async move { server.run(cancel).await }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while holes.state() == "building" {
            assert!(
                std::time::Instant::now() < deadline,
                "the server never published the hole map"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(
            server.socket_path().exists(),
            "the socket is bound by the time the map is published"
        );
        let map = holes.published().expect("the map is published, not failed");
        let hole_pages: Vec<usize> = (0..16)
            .filter(|index| map.covers(index * page, page))
            .collect();
        let want: Vec<usize> = (1..9).chain(10..16).collect();
        assert_eq!(
            hole_pages, want,
            "the server must map every page of its memory file that was never written"
        );
        cancel.cancel();
        running
            .await
            .expect("the server task")
            .expect("the server ran");
    }

    /// Until the server publishes its hole map, a fault on a hole of the memory file is served
    /// from the file, which reads the hole as zeros: the answer is correct and only the saving
    /// waits for the map. Once the map is published, a fault on a hole is a zero answer and
    /// the file is not read. The snapshot here is a memfd with real holes.
    #[test]
    fn a_fault_before_the_hole_map_is_published_is_served_from_the_file() {
        const PAGE: usize = FaultAroundClone::PAGE;
        let (mut clone, uffd) = FaultAroundClone::new(0, 0, 4);
        // File pages 0 and 1 hold data, and the rest are holes.
        let memfd = memfd_with_pages(
            c"fcvm-holes-unpublished",
            clone.file_pages,
            &[(0, 0xAB), (1, 0xCD)],
        );
        // SAFETY: a read-only mapping of a memfd this test owns.
        let mmap = unsafe { MmapOptions::new().len(clone.file_pages * PAGE).map(&memfd) }
            .expect("mapping the memfd");
        clone.source = PageSource::Copy {
            mmap: Arc::new(mmap),
            fault_around: 0,
            replay: ReplayPoolSlot::new(1),
            faults: FaultPoolSlot::default(),
            holes: FileHoles::default(),
            nv2: false,
            residency: true,
            written: None,
            track: None,
        };
        let mut state = clone.state();

        assert_eq!(
            clone.touch(&uffd, &mut state, 2),
            0,
            "the file reads its hole as zeros"
        );
        assert_eq!(
            state.hole_zero_filled, 0,
            "before the map is published, a fault on a hole must be served from the file"
        );
        assert_eq!(
            pagemap_flags(clone.region_addr(2)),
            (true, true),
            "a page served from the file is a private copy"
        );

        let PageSource::Copy { holes, .. } = &clone.source else {
            unreachable!("the source set above is COPY");
        };
        holes.publish(Some(
            HoleMap::from_file(&memfd, clone.file_pages * PAGE).expect("mapping the memfd's holes"),
        ));
        assert_eq!(clone.touch(&uffd, &mut state, 3), 0);
        assert_eq!(
            state.hole_zero_filled, 1,
            "once the map is published, a fault on a hole must be answered with zeros"
        );
        assert_eq!(
            pagemap_flags(clone.region_addr(3)),
            (true, false),
            "a read fault answered with zeros maps the kernel's zero page"
        );
        assert_eq!(
            clone.touch(&uffd, &mut state, 1),
            0xCD,
            "a page of data is still served from the file"
        );
        assert_eq!(state.hole_zero_filled, 1);
        clone.unmap();
    }
}
