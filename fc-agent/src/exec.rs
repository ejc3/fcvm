use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use exec_proto::ExecRequest;
use tokio::sync::Notify;

use crate::vsock;

/// Overall deadline for the pre-execution handshake (request line, ACK write,
/// GO line). A connection orphaned by a snapshot pause (the host's bytes were
/// lost in the vsock transport reset) stalls one of these phases; the deadline
/// bounds it — the connection is closed and its blocking thread reclaimed,
/// never leaked, and nothing executes. Generous vs. the sub-millisecond happy
/// path, tight vs. the previous forever-block.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Run the exec server. Sends ready signal when listening.
///
/// The `rebind_signal` + `rebind_needed` handle vsock transport reset after
/// snapshot restore. When Firecracker creates a snapshot and restores, the vsock
/// transport is reset (VIRTIO_VSOCK_EVENT_TRANSPORT_RESET). The listener's AsyncFd
/// epoll registration becomes stale — accept() hangs forever because tokio never
/// delivers readability events for incoming connections. On signal, re-registers
/// the epoll via `VsockListener::re_register()` (extracts fd, re-wraps in new
/// AsyncFd) without closing or rebinding the socket. Falls back to full rebind
/// if re-register fails.
///
/// CRITICAL: We use both a `Notify` (to wake up the select loop) and an `AtomicBool`
/// flag (to persist the rebind request). `tokio::select!` polls all branches
/// concurrently — if both `accept()` and `notified()` return Ready simultaneously,
/// `select!` picks one and drops the other. The `Notified` future consumes the
/// permit during `poll()`, so if `accept()` wins, the notification is permanently
/// lost and `re_register()` never runs. The `AtomicBool` flag survives this race:
/// it's checked at the top of each loop iteration, catching any lost notifications.
pub async fn run_server(
    ready_tx: tokio::sync::oneshot::Sender<()>,
    rebind_signal: Arc<Notify>,
    rebind_needed: Arc<AtomicBool>,
    rebind_done: Arc<AtomicBool>,
    rebind_done_notify: Arc<Notify>,
) {
    eprintln!(
        "[fc-agent] starting exec server on vsock port {}",
        vsock::EXEC_PORT
    );

    let mut listener = match vsock::VsockListener::bind(vsock::EXEC_PORT) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[fc-agent] ERROR: failed to bind exec server: {}", e);
            return;
        }
    };

    eprintln!(
        "[fc-agent] exec server listening on vsock port {}",
        vsock::EXEC_PORT
    );

    tokio::task::yield_now().await;
    let _ = ready_tx.send(());

    loop {
        // Single rebind path: the AtomicBool flag is the source of truth, the Notify
        // below is only a wakeup. When both accept() and notified() are Ready
        // simultaneously, select! picks one and drops the other — if accept() wins,
        // the Notified permit may already be consumed, but the flag persists and is
        // handled here on the next iteration. Performing the rebind only here also
        // guarantees one rebind request produces exactly one rebind_done notification.
        if rebind_needed.swap(false, Ordering::AcqRel) {
            eprintln!(
                "[fc-agent] exec server: vsock transport reset (flag), re-registering listener"
            );
            listener = do_re_register(listener).await;
            rebind_done.store(true, Ordering::Release);
            rebind_done_notify.notify_one();
        }

        tokio::select! {
            result = listener.accept() => {
                match result {
                    Ok(client_fd) => {
                        // Diagnostic for #617: confirms accept() actually fired after a
                        // restore. If a restored-VM exec hangs and this line is absent
                        // from the log while "re-registered" is present, the
                        // re-registered listener is not delivering readiness for new
                        // connections (vs. the hang being downstream in handle_connection).
                        crate::console::line_for_host(format_args!(
                            "[fc-agent] exec server: accepted connection on vsock port {}",
                            vsock::EXEC_PORT
                        ));
                        tokio::spawn(handle_connection(client_fd));
                    }
                    Err(e) => {
                        eprintln!("[fc-agent] exec server accept error: {}", e);
                        // Persistent errors (e.g. a broken listener fd) would
                        // otherwise spin this select loop with no await point.
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                }
            }
            _ = rebind_signal.notified() => {
                // Wake-up only — the top-of-loop flag check performs the re-register.
                // Handling the rebind here as well would double-handle a single request
                // when accept() readiness raced the notification (the flag check wins,
                // then the stored permit fires this arm), producing a second
                // rebind_done notification with no waiter. That stale permit would let
                // a LATER restore proceed before its listener re-register completed.
            }
        }
    }
}

/// Re-register or rebind the vsock listener after transport reset.
///
/// Does not return until a working listener exists. Failures are not fatal: this runs
/// in a spawned task, so a panic here would only kill the exec-server task while the
/// rest of fc-agent kept running with no exec listener at all. Instead, bind failures
/// are logged loudly (visible on the serial console) and retried with backoff — if the
/// vsock device recovers, the exec server recovers with it.
async fn do_re_register(listener: vsock::VsockListener) -> vsock::VsockListener {
    match listener.re_register() {
        Ok(l) => {
            eprintln!(
                "[fc-agent] exec server: re-registered on vsock port {}",
                vsock::EXEC_PORT
            );
            l
        }
        Err(e) => {
            // re_register consumed the listener; socket is closed.
            eprintln!(
                "[fc-agent] exec server: re-register failed: {}, trying full rebind",
                e
            );
            let mut retries: u32 = 0;
            loop {
                match vsock::VsockListener::bind(vsock::EXEC_PORT) {
                    Ok(l) => {
                        eprintln!(
                            "[fc-agent] exec server: re-bound to vsock port {}",
                            vsock::EXEC_PORT
                        );
                        return l;
                    }
                    Err(e2) => {
                        retries += 1;
                        // Fast retries for the first ~5s (transient EADDRINUSE while
                        // pre-snapshot connections drain), then back off to 1s and log
                        // periodically so a broken vsock device stays visible without
                        // flooding the console.
                        let delay_ms = if retries < 50 { 100 } else { 1000 };
                        if retries <= 50 || retries.is_multiple_of(30) {
                            eprintln!(
                                "[fc-agent] ERROR: exec re-bind failed (attempt {}): {}, exec unavailable, retrying in {}ms",
                                retries, e2, delay_ms
                            );
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    }
                }
            }
        }
    }
}

/// Why a line read failed (used for handshake diagnostics).
#[derive(Debug, PartialEq, Eq)]
enum LineReadError {
    /// The overall handshake deadline passed before a full line arrived.
    TimedOut,
    /// The peer closed the connection (EOF).
    Closed,
    /// The line exceeded the length cap.
    TooLong,
    /// read()/poll() failed.
    Failed,
}

/// Read one `\n`-terminated line from `fd` (byte-by-byte, so no bytes past the
/// terminating newline are ever consumed), polling for readability so the read
/// is bounded by `deadline` instead of blocking forever. Does NOT close the fd.
fn read_line_bounded(fd: i32, deadline: Instant, max_len: usize) -> Result<Vec<u8>, LineReadError> {
    let mut line: Vec<u8> = Vec::new();
    let mut buf = [0u8; 1];
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(LineReadError::TimedOut);
        };
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc == 0 {
            return Err(LineReadError::TimedOut);
        }
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(LineReadError::Failed);
        }
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, 1) };
        if n < 0 {
            match std::io::Error::last_os_error().kind() {
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock => continue,
                _ => return Err(LineReadError::Failed),
            }
        }
        if n == 0 {
            return Err(LineReadError::Closed);
        }
        if buf[0] == b'\n' {
            return Ok(line);
        }
        if line.len() >= max_len {
            return Err(LineReadError::TooLong);
        }
        line.push(buf[0]);
    }
}

/// Write `line` + `\n` to `fd`, polling for writability so the write is bounded
/// by `deadline`. Returns false on error/timeout. Does NOT close the fd.
fn write_line_bounded(fd: i32, deadline: Instant, line: &str) -> bool {
    let bytes = format!("{}\n", line);
    let buf = bytes.as_bytes();
    let mut written = 0;
    while written < buf.len() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc == 0 {
            return false;
        }
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        let n = unsafe {
            libc::write(
                fd,
                buf[written..].as_ptr() as *const libc::c_void,
                buf.len() - written,
            )
        };
        if n < 0 {
            match std::io::Error::last_os_error().kind() {
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock => continue,
                _ => return false,
            }
        }
        if n == 0 {
            return false;
        }
        written += n as usize;
    }
    true
}

/// Read the request line and complete the three-phase handshake
/// (request → ACK → GO), all bounded by `timeout`. See exec_proto::HANDSHAKE_ACK.
///
/// Phase 1 — read the request line under the deadline. A connection orphaned by
/// a snapshot pause (host bytes lost in the vsock transport reset) stalls here;
/// it is closed and its thread reclaimed instead of blocking forever.
///
/// Phase 2 — after consuming the FULL request line (parsed, non-empty command),
/// write an ACK line. Nothing has executed yet: a client that never sees ACK
/// may safely resend its request on a fresh connection.
///
/// Phase 3 — read one GO line under the deadline. ONLY after consuming GO may
/// execution start. If any phase errors or times out, the connection is closed
/// WITHOUT executing — this is what makes the client's resend provably unable
/// to double-execute.
///
/// The request is accumulated as raw bytes and parsed as UTF-8 JSON. The host
/// serializes ExecRequest with serde_json::to_string, which emits non-ASCII
/// characters as raw UTF-8 — decoding byte-by-byte (Latin-1) would silently corrupt
/// multi-byte arguments and paths.
///
/// Returns the request and the still-open connection once GO is consumed. Every
/// other path returns None and closes the connection by dropping it.
fn read_request_and_handshake(conn: OwnedFd, timeout: Duration) -> Option<(ExecRequest, OwnedFd)> {
    const MAX_EXEC_LINE_LENGTH: usize = 1_048_576;
    /// GO is 2 bytes; anything longer is a protocol violation.
    const MAX_GO_LINE_LENGTH: usize = 16;

    // failpoint: hold after accept, before consuming the request line — forces the
    // client's 3s ACK timeout and exercises reconnect+resend against a REAL agent
    // (not a mock). Sync hit(): this fn runs inside spawn_blocking.
    failpoint::hit("exec.post_accept_pre_read");

    let fd = conn.as_raw_fd();
    let deadline = Instant::now() + timeout;

    // Phase 1: request line.
    let line = match read_line_bounded(fd, deadline, MAX_EXEC_LINE_LENGTH) {
        Ok(line) => line,
        Err(reason) => {
            match reason {
                LineReadError::TimedOut => {
                    eprintln!(
                        "[fc-agent] exec handshake: no request line within {:?} \
                         (connection likely orphaned by a snapshot pause); closing without executing",
                        timeout
                    );
                }
                LineReadError::TooLong => {
                    // A pre-ACK Error line makes the client fail deterministically
                    // (Rejected); a silent close would read as no-ACK and trigger
                    // futile resends of the same oversized request.
                    write_line_bounded(
                        fd,
                        deadline,
                        &exec_proto::rejection_line(&format!(
                            "Request line exceeds {} bytes",
                            MAX_EXEC_LINE_LENGTH
                        )),
                    );
                }
                LineReadError::Closed | LineReadError::Failed => {}
            }
            return None;
        }
    };

    let request: ExecRequest = match serde_json::from_slice(&line) {
        Ok(r) => r,
        Err(e) => {
            write_line_bounded(
                fd,
                deadline,
                &exec_proto::rejection_line(&format!("Invalid request: {}", e)),
            );
            return None;
        }
    };

    if request.command.is_empty() {
        write_line_bounded(fd, deadline, &exec_proto::rejection_line("Empty command"));
        return None;
    }

    // Phase 2: ACK — the request is fully consumed and will execute iff GO arrives.
    if !write_line_bounded(fd, deadline, exec_proto::HANDSHAKE_ACK) {
        return None;
    }

    // failpoint: hold after the ACK write and BEFORE go_deadline is computed, so a
    // hold delays the GO read without eating its 2s floor (Instant::now() below is
    // taken after the hold) — makes "GO races a snapshot pause after ACK" testable.
    failpoint::hit("exec.post_ack_pre_go");

    // Phase 3: GO — only after consuming this may execution start. A request
    // that arrived slowly can leave the shared deadline nearly exhausted here;
    // the client sends GO immediately after ACK, so give this read a small
    // fresh floor instead of expiring spuriously (which would surface a loud
    // post-GO error on the client for a command that never ran).
    let go_deadline = deadline.max(Instant::now() + Duration::from_secs(2));
    match read_line_bounded(fd, go_deadline, MAX_GO_LINE_LENGTH) {
        Ok(go) if go == exec_proto::HANDSHAKE_GO.as_bytes() => Some((request, conn)),
        Ok(other) => {
            eprintln!(
                "[fc-agent] exec handshake: expected GO, got {:?}; closing without executing",
                String::from_utf8_lossy(&other)
            );
            None
        }
        Err(reason) => {
            eprintln!(
                "[fc-agent] exec handshake: ACK sent but no GO ({:?}) \
                 (connection likely orphaned by a snapshot pause); closing without executing",
                reason
            );
            None
        }
    }
}

/// While set, the server runs one command and refuses every other: the source's resume
/// one-shot. An fc-agent that starts while a snapshot's boundary is owed opens its exec
/// server before anything else of its boot (`agent::run`), because the host's resume is
/// the only thing that may open the gate and it arrives over exec. Nothing else may run
/// that early: the health monitor's `podman inspect` would run against storage setup
/// that this boot has not finished.
static RESUME_ONLY: AtomicBool = AtomicBool::new(false);

/// Serve nothing but the source's resume one-shot, from now until [`serve_everything`].
pub fn serve_only_the_boundary_resume() {
    RESUME_ONLY.store(true, Ordering::Release);
}

/// The boot is far enough along for any command.
pub fn serve_everything() {
    RESUME_ONLY.store(false, Ordering::Release);
}

/// The boundary resumes this server is running, from before the one-shot starts until its
/// result has been written to the host.
static RESUMES_RUNNING: AtomicUsize = AtomicUsize::new(0);

/// Counts one boundary resume in [`RESUMES_RUNNING`] for as long as it lives.
struct ResumeRunning;

impl ResumeRunning {
    fn start() -> Self {
        RESUMES_RUNNING.fetch_add(1, Ordering::AcqRel);
        ResumeRunning
    }
}

impl Drop for ResumeRunning {
    fn drop(&mut self) {
        RESUMES_RUNNING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Wait, at most `bound`, until no boundary resume is running here. The one-shot opens the
/// gate before it finishes, and the host reads its result from the reply: an agent that
/// powers the VM off once the gate is open must first let that reply go out.
pub async fn wait_for_the_boundary_resumes(bound: Duration) -> bool {
    let deadline = Instant::now() + bound;
    while RESUMES_RUNNING.load(Ordering::Acquire) != 0 {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

/// What a client whose command is refused while the server runs the resume alone is sent.
fn refusal_frame() -> Vec<u8> {
    exec_proto::Message::Error(
        "fc-agent is restarting in the middle of a snapshot of this VM and runs nothing but \
         that snapshot's resume until its boot has set up container storage; try again"
            .to_string(),
    )
    .encode()
}

/// What a client is sent whose command went to the ready session and may or may not have
/// run.
fn lost_frame(reason: &str) -> Vec<u8> {
    exec_proto::Message::Error(format!(
        "the command was sent to the ready exec session and whether it ran is not known \
         ({reason}); it was not run again"
    ))
    .encode()
}

/// Whether `request` is the host's `fc-agent --resume-snapshot-network`, run in the guest.
fn is_the_boundary_resume(request: &ExecRequest) -> bool {
    !request.in_container
        && request
            .command
            .first()
            .is_some_and(|program| program.ends_with("/fc-agent"))
        && request.command.get(1).map(String::as_str) == Some("--resume-snapshot-network")
}

async fn handle_connection(client_fd: OwnedFd) {
    // Read the request line and run the ACK/GO handshake in spawn_blocking
    // (blocking byte-by-byte I/O, bounded by HANDSHAKE_TIMEOUT). The task owns
    // the connection, so a task that panics or is dropped unstarted closes it.
    let parsed = tokio::task::spawn_blocking(move || {
        read_request_and_handshake(client_fd, HANDSHAKE_TIMEOUT)
    })
    .await;

    let (request, conn) = match parsed {
        Ok(Some(handshaken)) => handshaken,
        Ok(None) => return, // closed, timed out, or invalid (conn already dropped)
        Err(_) => return,   // task panicked or was cancelled (conn dropped with it)
    };

    if RESUME_ONLY.load(Ordering::Acquire) && !is_the_boundary_resume(&request) {
        eprintln!(
            "[fc-agent] exec refused: only the snapshot boundary's resume runs before this \
             boot has set up container storage ({:?})",
            request.command.first()
        );
        // The client is past its handshake and reads frames: tell it why, or `fcvm exec`
        // ends with a closed connection and nothing to print.
        use std::io::Write;
        let _ = std::fs::File::from(conn).write_all(&refusal_frame());
        return;
    }

    if crate::ready::enabled() && needs_no_podman(&request) {
        let id = direct_container().await.map(|(_, id)| id);
        let env = container_env(&request);
        match crate::ready::claim(&request, id.as_deref(), &env).await {
            crate::ready::Claim::Started(spawned) => {
                let mut spec = session_spec(&request);
                // crun is the command's parent, and no monitor: as for a direct exec.
                spec.kill_on_disconnect = false;
                spec.record_in = None;
                crate::tty::run_started(conn, spec, *spawned).await;
                return;
            }
            crate::ready::Claim::Lost(reason) => {
                eprintln!("[fc-agent] exec: the ready session is lost: {reason}");
                use std::io::Write;
                let _ = std::fs::File::from(conn).write_all(&lost_frame(&reason));
                return;
            }
            crate::ready::Claim::AsUsual => {}
        }
    }

    // Kept until the session ends: it removes the files crun reads.
    let direct = direct_exec(&request).await;
    let mut spec = session_spec(&request);
    if let Some(direct) = &direct {
        spec.argv = direct.argv(spec.argv);
        spec.kill_on_disconnect = false;
    }
    let _running = is_the_boundary_resume(&request).then(ResumeRunning::start);
    crate::tty::run_session(conn, spec).await;
}

/// Whether `request` can run as `crun exec` without a podman client: a plain command, with
/// or without stdin. podman keeps what it does itself, a terminal, a session that outlives
/// its client, looking a user up in the image and `--privileged`'s capabilities, and an
/// environment entry with no value, which it resolves.
fn needs_no_podman(request: &ExecRequest) -> bool {
    request.in_container
        && !request.command.is_empty()
        && !request.tty
        && !request.detach
        && !request.privileged
        && request.user.is_none()
        && request.env.iter().all(|entry| entry.contains('='))
}

/// Whether `id` is the container `podman exec --latest` would pick, when that is known
/// without asking podman: no other is in podman's storage, which has a directory for each
/// container, started or not, with its bundle inside.
fn only_container(crun_root: &std::path::Path, id: &str) -> bool {
    let others = || -> Option<bool> {
        let status = std::fs::read(crun_root.join(id).join("status")).ok()?;
        let status: serde_json::Value = serde_json::from_slice(&status).ok()?;
        let own = std::path::Path::new(status["bundle"].as_str()?).parent()?;
        if own.file_name()? != id {
            return None;
        }
        let mut names = std::fs::read_dir(own.parent()?).ok()?;
        Some(names.any(|entry| {
            entry.map_or(true, |entry| {
                let name = entry.file_name();
                name != id && name.to_str().is_some_and(crate::container::is_container_id)
            })
        }))
    };
    others() == Some(false)
}

/// Whether the container's user is still who it was at its start, which is when crun's config
/// took the ids and groups a direct exec gives its command. podman looks them up in the
/// container's own files for each exec, so a file that has changed since keeps podman. The
/// change time is compared because a process in the container cannot set it.
fn users_unchanged(crun_root: &std::path::Path, id: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let unchanged = || -> Option<bool> {
        let path = crun_root.join(id).join("config.json");
        let started = std::fs::metadata(&path).ok()?;
        let config: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
        let etc = std::path::Path::new(config["root"]["path"].as_str()?).join("etc");
        // A link would lead out of the container's files.
        if !std::fs::symlink_metadata(&etc).ok()?.is_dir() {
            return None;
        }
        for name in ["passwd", "group"] {
            let file = std::fs::symlink_metadata(etc.join(name)).ok()?;
            if !file.is_file()
                || (file.ctime(), file.ctime_nsec()) >= (started.mtime(), started.mtime_nsec())
            {
                return None;
            }
        }
        Some(true)
    };
    unchanged() == Some(true)
}

/// Runs `crun exec`: $1 is crun's log, $2 its state root, $3 the process file, $4 the
/// container, and the rest is the `podman exec` of the same command. When crun cannot start
/// the command it exits 255 with the reason in its log, and nothing of the command has run,
/// so podman is asked instead and its status is the answer. A command that itself exits 255
/// leaves the log empty.
///
/// crun also writes that reason to stderr, the command's own, where it cannot be held back:
/// so what is dropped is podman's `Error: crun: <reason>: OCI ...` line, which repeats it.
/// The filter runs only for the reasons crun gives when the program or directory is not
/// usable. podman may still start the command then, if the container has changed since crun
/// looked, so the filter holds nothing back: it writes what each read gives it at once, less
/// that line. podman writes the line in one call, so it arrives whole.
const DIRECT_EXEC_SCRIPT: &str = r#"log=$1 root=$2 process=$3 id=$4; shift 4
crun --log "$log" --log-level error --root "$root" exec --process "$process" "$id"
status=$?
[ $status = 255 ] && [ -s "$log" ] || exit $status
case $(cat "$log") in
*'executable file `'*|*'exists but it is not'*|*'chdir to `'*|*'chdir `'*) ;;
*) exec "$@" ;;
esac
exec 3>&1
status=$({ { "$@" 2>&1 >&3 3>&- 4>&-; echo $? >&4; } |
    perl -e '
    my $start = 1;
    while (sysread(STDIN, my $in, 65536)) {
        # What is put in front says whether the read began a line, and is taken off again.
        my $out = ($start ? "\n" : " ") . $in;
        $start = substr($in, -1) eq "\n";
        $out =~ s/(?<=\n)Error: crun: [^\n]*: OCI [^\n]*\n//g;
        substr($out, 0, 1) = "";
        while (length $out) {
            my $n = syswrite(STDERR, $out) // exit 1;
            substr($out, 0, $n) = "";
        }
    }' >&2 3>&- 4>&-; } 4>&1)
exit $status"#;

/// A container command that runs as `crun exec`, which is the last step of `podman exec`,
/// and the files that takes. They are removed when this is dropped.
///
/// podman's client, its database and its monitor process take 90 ms around a 3 ms
/// `crun exec` (`echo` in a 2 vCPU guest). crun is given the process podman makes for a
/// session ([`crate::snapshot_network::write_session_process`]).
struct DirectExec {
    crun_root: std::path::PathBuf,
    id: String,
    process: std::path::PathBuf,
    log: std::path::PathBuf,
}

impl DirectExec {
    fn argv(&self, podman: Vec<String>) -> Vec<String> {
        let path = |path: &std::path::Path| path.to_string_lossy().into_owned();
        let mut argv = ["sh", "-c", DIRECT_EXEC_SCRIPT, "sh"]
            .map(str::to_string)
            .to_vec();
        argv.extend([path(&self.log), path(&self.crun_root), path(&self.process)]);
        argv.push(self.id.clone());
        argv.extend(podman);
        argv
    }
}

impl Drop for DirectExec {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.process);
        let _ = std::fs::remove_file(&self.log);
    }
}

/// The container crun may run a plain command in as `podman exec` would: root's, the only
/// one, its users unchanged since its start.
async fn direct_container() -> Option<(&'static crate::container::ContainerRuntime, String)> {
    if !crate::container::podman_cmd_prefix().is_empty() {
        return None;
    }
    let (runtime, id) = crate::healthcheck::container_id().await.ok()?;
    (only_container(&runtime.crun_root, &id) && users_unchanged(&runtime.crun_root, &id))
        .then_some((runtime, id))
}

/// `request` as a `crun exec`, or None when podman has to run it: the request needs podman,
/// the container is another user's or not the only one, its users have changed, or its state
/// cannot be read.
async fn direct_exec(request: &ExecRequest) -> Option<DirectExec> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if !needs_no_podman(request) {
        return None;
    }
    let (runtime, id) = direct_container().await?;
    let name = format!("exec-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let process = crate::snapshot_network::write_session_process(
        runtime,
        &id,
        &request.command,
        request.workdir.as_deref(),
        &container_env(request),
        &format!("{name}.json"),
    )
    .await
    .inspect_err(|e| eprintln!("[fc-agent] exec: podman runs this command: {e:#}"))
    .ok()?;
    let direct = DirectExec {
        crun_root: runtime.crun_root.clone(),
        id,
        log: process.with_extension("log"),
        process,
    };
    // An agent that died in a session of the same number leaves its log.
    let _ = std::fs::remove_file(&direct.log);
    Some(direct)
}

/// What a container command's environment gets on top of the container's, as `KEY=VALUE`.
/// The request's entries come last, so they win over the proxy settings.
fn container_env(request: &ExecRequest) -> Vec<String> {
    crate::system::read_proxy_settings()
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .chain(request.env.iter().cloned())
        .collect()
}

/// Turn a request into the command fc-agent runs for it.
///
/// A container exec runs `podman exec` with the same -i and -t the client
/// asked for, so podman attaches the container process the same way. A plain one
/// runs as `crun exec` instead ([`direct_exec`]), with this command behind it.
fn session_spec(request: &ExecRequest) -> crate::tty::SessionSpec {
    let (argv, env) = if request.in_container {
        let mut argv: Vec<String> = crate::container::podman_cmd_prefix().to_vec();
        argv.extend(["podman".to_string(), "exec".to_string()]);
        if request.interactive {
            argv.push("-i".to_string());
        }
        if request.tty {
            argv.push("-t".to_string());
        } else if request.interactive {
            // Without a terminal stdin is data: podman's detach keys, Ctrl-P Ctrl-Q, would
            // end the session there with exit 0 and drop the rest.
            argv.extend(["--detach-keys".to_string(), String::new()]);
        }
        if request.detach {
            argv.push("-d".to_string());
        }
        if request.privileged {
            argv.push("--privileged".to_string());
        }
        if let Some(workdir) = &request.workdir {
            argv.extend(["-w".to_string(), workdir.clone()]);
        }
        if let Some(user) = &request.user {
            argv.extend(["-u".to_string(), user.clone()]);
        }
        for entry in container_env(request) {
            argv.extend(["-e".to_string(), entry]);
        }
        argv.push("--latest".to_string());
        argv.extend(request.command.iter().cloned());
        (argv, Vec::new())
    } else {
        let mut env = crate::system::read_proxy_settings();
        env.extend(request.env.iter().map(|entry| {
            let (key, value) = entry.split_once('=').unwrap_or((entry, ""));
            (key.to_string(), value.to_string())
        }));
        (request.command.clone(), env)
    };
    // In a container, podman applies the directory, the user and the detach.
    // For a guest command fc-agent does.
    let guest = !request.in_container;
    crate::tty::SessionSpec {
        argv,
        env,
        // A detached command keeps nothing attached here. For a container,
        // `-d -t` went to podman above, which gives the command its own TTY;
        // for a guest command fc-agent does the same.
        tty: request.tty && !(request.detach && request.in_container),
        interactive: request.interactive && !request.detach,
        size: request.tty_size,
        raw_pty: request.in_container,
        workdir: request.workdir.clone().filter(|_| guest),
        user: request.user.clone().filter(|_| guest),
        detach: request.detach && guest,
        kill_on_disconnect: true,
        log_end: true,
        cgroup: None,
        record_in: (!exec_proto::outlives_its_agent(request.in_container, &request.command))
            .then_some(crate::exec_record::DIR),
    }
}

// TIER 0 protocol-interleaving fuzz: systematic peer-death enumeration for the
// ACK/GO handshake (kept in its own file — see exec_fuzz_tests.rs).
#[cfg(test)]
#[path = "exec_fuzz_tests.rs"]
mod exec_fuzz_tests;

#[cfg(test)]
mod tests {

    use super::*;

    /// The wait for the boundary's resumes does not end while one is counted, and ends as
    /// soon as none is; a resume is counted from before its one-shot starts until its
    /// session has written its result (`handle_connection`). No other test may count a
    /// resume: the count is the process's.
    #[tokio::test]
    async fn the_wait_for_the_boundary_resumes_lasts_while_one_runs() {
        let running = ResumeRunning::start();
        assert!(!wait_for_the_boundary_resumes(Duration::ZERO).await);
        drop(running);
        assert!(wait_for_the_boundary_resumes(Duration::from_secs(120)).await);

        let source = include_str!("exec.rs");
        let handle = &source[source.find("async fn handle_connection(").unwrap()..];
        let handle = &handle[..handle.find("\n}\n").unwrap()];
        let squeezed = handle.replace(char::is_whitespace, "");
        assert!(
            squeezed.ends_with(
                "let_running=is_the_boundary_resume(&request).then(ResumeRunning::start);\
                 crate::tty::run_session(conn,spec).await;"
            ),
            "handle_connection does not count the boundary's resume across its whole session, \
             as its last two statements"
        );
    }

    fn request(command: &[&str], in_container: bool) -> ExecRequest {
        ExecRequest {
            command: command.iter().map(|arg| arg.to_string()).collect(),
            in_container,
            ..Default::default()
        }
    }

    /// What an exec server that was opened early for an owed snapshot boundary runs: the
    /// host's resume one-shot in the guest, and nothing else.
    #[test]
    fn only_the_boundary_resume_is_the_boundary_resume() {
        let resume = ["/usr/local/bin/fc-agent", "--resume-snapshot-network"];
        assert!(is_the_boundary_resume(&request(&resume, false)));
        assert!(is_the_boundary_resume(&request(
            &[resume[0], resume[1], "--host-time-ns", "1"],
            false
        )));
        assert!(!is_the_boundary_resume(&request(&resume, true)));
        assert!(!is_the_boundary_resume(&request(
            &[resume[0], "--prepare-snapshot-network"],
            false
        )));
        assert!(!is_the_boundary_resume(&request(
            &["podman", "inspect"],
            false
        )));
        assert!(!is_the_boundary_resume(&request(
            &["sh", "-c", "fc-agent --resume-snapshot-network"],
            false
        )));
        assert!(!is_the_boundary_resume(&request(&[], false)));
        // A refused client is sent the reason as the protocol's error frame, which the
        // host's exec prints (`read_exec_frames`).
        let frame = refusal_frame();
        match exec_proto::Message::read_from(&mut frame.as_slice()).unwrap() {
            exec_proto::Message::Error(reason) => assert!(reason.contains("snapshot")),
            other => panic!("the refusal is {other:?}"),
        }
        let source = include_str!("exec.rs");
        let handle = &source[source.find("async fn handle_connection(").unwrap()..];
        assert!(handle[..handle.find("crate::tty::run_session(").unwrap()]
            .contains("write_all(&refusal_frame())"));
        // What the host sends is that command.
        let host = include_str!("../../src/commands/common.rs");
        assert!(host.contains("const FC_AGENT_PATH: &str = \"/usr/local/bin/fc-agent\";"));
        assert!(host.contains("\"--resume-snapshot-network\""));
    }

    /// The part of a container exec's argv that follows `podman exec`.
    fn podman_exec_args(spec: &crate::tty::SessionSpec) -> Vec<&str> {
        let exec = spec
            .argv
            .iter()
            .position(|arg| arg == "exec")
            .expect("argv runs podman exec");
        assert_eq!(spec.argv[exec - 1], "podman");
        spec.argv[exec + 1..].iter().map(String::as_str).collect()
    }

    /// A guest command is recorded for the agent started after this one to end, unless its
    /// own protocol covers an agent's death (#2305).
    #[test]
    fn a_guest_command_is_recorded_unless_it_outlives_its_agent() {
        let recorded = |command: &[&str]| session_spec(&request(command, false)).record_in;
        assert_eq!(recorded(&["sleep", "6000"]), Some(crate::exec_record::DIR));
        assert_eq!(
            recorded(&["/usr/local/bin/fc-agent", "--resume-snapshot-network"]),
            None
        );
        let thaw = format!("{}fsfreeze --unfreeze /", exec_proto::OUTLIVES_ITS_AGENT);
        assert_eq!(recorded(&["sh", "-c", &thaw]), None);
    }

    #[test]
    fn a_detached_guest_command_keeps_its_tty() {
        // fc-agent starts a guest command itself, so it allocates the terminal
        // that podman would. A detached command takes no stdin either way.
        let spec = session_spec(&ExecRequest {
            command: vec!["true".to_string()],
            in_container: false,
            interactive: true,
            tty: true,
            detach: true,
            ..Default::default()
        });
        assert!(spec.detach && spec.tty && !spec.interactive);
    }

    #[test]
    fn a_container_exec_hands_every_flag_to_podman() {
        let mut request = request(&["id", "-u"], true);
        request.interactive = true;
        request.tty = true;
        request.privileged = true;
        request.workdir = Some("/tmp".to_string());
        request.user = Some("nobody:users".to_string());
        request.env = vec!["A=1".to_string(), "B=two words".to_string()];

        let spec = session_spec(&request);
        let args = podman_exec_args(&spec);
        for flag in ["-i", "-t", "--privileged"] {
            assert!(args.contains(&flag), "{flag} missing from {args:?}");
        }
        let pair = |flag: &str, value: &str| args.windows(2).any(|w| w == [flag, value]);
        assert!(pair("-w", "/tmp") && pair("-u", "nobody:users"), "{args:?}");
        assert!(pair("-e", "A=1") && pair("-e", "B=two words"), "{args:?}");
        // The command comes last, after --latest, so its own flags stay its own.
        assert_eq!(&args[args.len() - 3..], ["--latest", "id", "-u"]);
        // podman applies these; fc-agent must not apply them to the podman client.
        assert!(spec.workdir.is_none() && spec.user.is_none() && !spec.detach);
        assert!(spec.tty && spec.interactive && spec.raw_pty);
    }

    /// The commands that skip podman, and each thing that keeps one on it.
    #[test]
    fn only_a_plain_container_command_skips_podman() {
        let plain = request(&["echo", "ok"], true);
        assert!(needs_no_podman(&plain));
        let with = |change: fn(&mut ExecRequest)| {
            let mut request = request(&["echo", "ok"], true);
            change(&mut request);
            needs_no_podman(&request)
        };
        assert!(with(|r| r.interactive = true));
        assert!(with(|r| r.workdir = Some("/tmp".to_string())));
        assert!(with(|r| r.env = vec!["A=1".to_string()]));
        assert!(!with(|r| r.tty = true));
        assert!(!with(|r| r.detach = true));
        assert!(!with(|r| r.privileged = true));
        assert!(!with(|r| r.user = Some("nobody".to_string())));
        assert!(!with(|r| r.env = vec!["BARE".to_string()]));
        assert!(!with(|r| r.command.clear()));
        assert!(!with(|r| r.in_container = false));
    }

    /// `--latest` names the newest container, so with a second one podman has to choose, also
    /// one that was created and never started, which crun knows nothing of.
    #[test]
    fn a_second_container_keeps_the_command_on_podman() {
        let dir = tempfile::tempdir().unwrap();
        let (crun, storage) = (
            dir.path().join("crun"),
            dir.path().join("overlay-containers"),
        );
        let (ours, other) = ("a".repeat(64), "b".repeat(64));
        assert!(!only_container(&crun, &ours));
        std::fs::create_dir_all(crun.join(&ours)).unwrap();
        // crun's own, in the state root of every container it has started, and podman's.
        std::fs::create_dir(crun.join(".cache")).unwrap();
        std::fs::create_dir_all(storage.join(&ours)).unwrap();
        std::fs::write(storage.join("containers.json"), "[]").unwrap();
        assert!(!only_container(&crun, &ours), "without crun's status");
        let status = serde_json::json!({ "bundle": storage.join(&ours).join("userdata") });
        std::fs::write(crun.join(&ours).join("status"), status.to_string()).unwrap();
        assert!(only_container(&crun, &ours));
        assert!(!only_container(&crun, &other));
        std::fs::create_dir(storage.join(&other)).unwrap();
        assert!(!only_container(&crun, &ours), "with one never started");
    }

    /// podman takes the user's ids and groups from the container's files at each exec, and
    /// crun's config has those of the start.
    #[test]
    fn a_change_to_the_users_keeps_the_command_on_podman() {
        let dir = tempfile::tempdir().unwrap();
        let (crun, id) = (dir.path().join("crun"), "a".repeat(64));
        let (etc, config) = (dir.path().join("merged/etc"), crun.join(&id));
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let start = |after: Duration| {
            let root = serde_json::json!({"root": {"path": dir.path().join("merged")}});
            std::fs::write(config.join("config.json"), root.to_string()).unwrap();
            let file = std::fs::File::options()
                .write(true)
                .open(config.join("config.json"))
                .unwrap();
            let changed = std::fs::metadata(etc.join("group")).unwrap();
            file.set_modified(changed.modified().unwrap() + after)
                .unwrap();
        };
        std::fs::write(etc.join("passwd"), "app:x:1000:1000::/:/bin/sh\n").unwrap();
        std::fs::write(etc.join("group"), "app:x:1000:\n").unwrap();
        start(Duration::from_secs(1));
        assert!(users_unchanged(&crun, &id));
        start(Duration::ZERO);
        assert!(!users_unchanged(&crun, &id), "changed since the start");
        start(Duration::from_secs(1));
        std::fs::remove_file(etc.join("passwd")).unwrap();
        assert!(!users_unchanged(&crun, &id), "without a passwd");
        std::os::unix::fs::symlink("group", etc.join("passwd")).unwrap();
        assert!(!users_unchanged(&crun, &id), "a link");
        assert!(!users_unchanged(&crun, &"b".repeat(64)));
    }

    /// The script with a stand-in crun: the command's own status and output pass through,
    /// 255 included, and podman runs only when crun logged why nothing started.
    #[test]
    fn podman_answers_only_for_a_command_crun_could_not_start() {
        use std::os::unix::fs::PermissionsExt;
        let run = |crun: &str| {
            let dir = tempfile::tempdir().unwrap();
            let fake = dir.path().join("crun");
            std::fs::write(&fake, format!("#!/bin/sh\n{crun}\n")).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            let direct = DirectExec {
                crun_root: "/run/crun".into(),
                id: "abab".to_string(),
                process: dir.path().join("exec-0.json"),
                log: dir.path().join("exec-0.log"),
            };
            std::fs::write(&direct.process, "{}").unwrap();
            let podman = [
                "sh",
                "-c",
                "echo podman \"$1\"; exit 127",
                "sh",
                "two words",
            ];
            let argv = direct.argv(podman.map(str::to_string).to_vec());
            let path = format!("{}:/usr/bin:/bin", dir.path().display());
            let output = std::process::Command::new("/bin/sh")
                .args(&argv[1..])
                .env("PATH", path)
                .output()
                .unwrap();
            let files = [direct.process.clone(), direct.log.clone()];
            drop(direct);
            assert!(
                files.iter().all(|file| !file.exists()),
                "{files:?} are left"
            );
            (
                output.status.code(),
                String::from_utf8(output.stdout).unwrap(),
            )
        };
        assert_eq!(run("echo out; exit 7"), (Some(7), "out\n".to_string()));
        assert_eq!(run("exit 255"), (Some(255), String::new()));
        // $2 is the log: crun is run as `crun --log LOG ...`.
        assert_eq!(
            run("echo 'executable file not found' > \"$2\"; exit 255"),
            (Some(127), "podman two words\n".to_string())
        );
        assert_eq!(
            run("echo warned > \"$2\"; exit 3"),
            (Some(3), String::new())
        );
    }

    /// crun writes why it could not start a command to stderr as well as to its log, and
    /// podman's error line says it again. The user gets crun's line, once, with whatever else
    /// podman says, and podman's status.
    #[test]
    fn the_reason_a_command_cannot_start_reaches_stderr_once() {
        use std::os::unix::fs::PermissionsExt;
        let run = |reason: &str, podman: &str| {
            let dir = tempfile::tempdir().unwrap();
            let fake = dir.path().join("crun");
            // $2 is the log.
            std::fs::write(
                &fake,
                format!("#!/bin/sh\necho '{reason}' >&2\necho '{reason}' > \"$2\"\nexit 255\n"),
            )
            .unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            let direct = DirectExec {
                crun_root: "/run/crun".into(),
                id: "abab".to_string(),
                process: dir.path().join("exec-0.json"),
                log: dir.path().join("exec-0.log"),
            };
            let argv = direct.argv(["sh", "-c", podman].map(str::to_string).to_vec());
            let output = std::process::Command::new("/bin/sh")
                .args(&argv[1..])
                .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                .output()
                .unwrap();
            (
                output.status.code(),
                String::from_utf8(output.stdout).unwrap(),
                String::from_utf8(output.stderr).unwrap(),
            )
        };
        for reason in [
            "executable file `x` not found in $PATH",
            "the path `/etc/passwd` exists but it is not executable",
            "chdir to `/nope`: No such file or directory",
        ] {
            let podman = "echo 'level=warning msg=kept' >&2; echo out; \
                          echo 'Error: crun: repeated: OCI runtime error' >&2; exit 126";
            assert_eq!(
                run(reason, podman),
                (
                    Some(126),
                    "out\n".to_string(),
                    format!("{reason}\nlevel=warning msg=kept\n")
                )
            );
        }
        // Any other reason: podman may well start the command, so its stderr is its own,
        // an unfinished line included.
        assert_eq!(
            run("cannot join the cgroup", "printf 'prompt> ' >&2; exit 0"),
            (
                Some(0),
                String::new(),
                "cannot join the cgroup\nprompt> ".to_string()
            )
        );
    }

    /// podman can start what crun could not, when the container gets the program or directory
    /// between the two attempts. A prompt it writes then arrives as written, while the command
    /// waits for its answer.
    #[test]
    fn a_prompt_from_a_command_podman_starts_is_not_held() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("crun");
        // $2 is the log.
        std::fs::write(
            &fake,
            "#!/bin/sh\necho 'executable file `x` not found in $PATH' > \"$2\"\nexit 255\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let direct = DirectExec {
            crun_root: "/run/crun".into(),
            id: "abab".to_string(),
            process: dir.path().join("exec-0.json"),
            log: dir.path().join("exec-0.log"),
        };
        let podman =
            "printf 'Error: not from crun\\nprompt> ' >&2; read x; printf 'got %s' \"$x\" >&2";
        let argv = direct.argv(["sh", "-c", podman].map(str::to_string).to_vec());
        let mut child = std::process::Command::new("/bin/sh")
            .args(&argv[1..])
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (seen, prompt) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let expected = b"Error: not from crun\nprompt> ";
            let mut start = vec![0; expected.len()];
            stderr.read_exact(&mut start).unwrap();
            seen.send(start).unwrap();
            let mut rest = String::new();
            stderr.read_to_string(&mut rest).unwrap();
            rest
        });
        let start = prompt
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the unfinished stderr line never arrived while the command waited");
        assert_eq!(start, b"Error: not from crun\nprompt> ");
        child.stdin.take().unwrap().write_all(b"yes\n").unwrap();
        assert_eq!(reader.join().unwrap(), "got yes");
        assert_eq!(child.wait().unwrap().code(), Some(0));
    }

    #[test]
    fn a_detached_container_exec_keeps_its_tty_flag_but_attaches_nothing() {
        let mut request = request(&["sleep", "30"], true);
        request.detach = true;
        request.tty = true;
        let spec = session_spec(&request);
        let args = podman_exec_args(&spec);
        assert!(args.contains(&"-d") && args.contains(&"-t"), "{args:?}");
        assert!(!spec.tty && !spec.interactive && !spec.detach);
    }

    #[test]
    fn a_guest_command_is_run_as_given_and_fc_agent_applies_the_flags() {
        let mut request = request(&["id", "-u"], false);
        request.workdir = Some("/tmp".to_string());
        request.user = Some("nobody".to_string());
        request.detach = true;
        request.env = vec!["A=1".to_string(), "EQ=a=b".to_string(), "BARE".to_string()];

        let spec = session_spec(&request);
        assert_eq!(spec.argv, ["id", "-u"]);
        assert_eq!(spec.workdir.as_deref(), Some("/tmp"));
        assert_eq!(spec.user.as_deref(), Some("nobody"));
        assert!(spec.detach && !spec.raw_pty);
        let env = |key: &str| {
            spec.env
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(env("A"), Some("1"));
        assert_eq!(env("EQ"), Some("a=b"), "only the first = separates");
        assert_eq!(env("BARE"), Some(""));
    }
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    /// A connected pair: the server end as the OwnedFd the handshake consumes,
    /// the client end as a stream the test drives.
    fn socketpair() -> (OwnedFd, UnixStream) {
        let (server, client) = UnixStream::pair().expect("socketpair failed");
        (OwnedFd::from(server), client)
    }

    /// Read everything from the client end until EOF. A reset (the agent closed
    /// with client bytes still unread) ends the read the same way; bytes already
    /// received are kept.
    fn read_to_eof(client: &mut UnixStream) -> Vec<u8> {
        let mut out = Vec::new();
        let _ = client.read_to_end(&mut out);
        out
    }

    /// Send `data` over a socketpair (with a pre-buffered GO line so the
    /// handshake can complete) and parse it with read_request_and_handshake.
    fn parse_request(data: &[u8]) -> Option<ExecRequest> {
        let (server, mut client) = socketpair();
        client.write_all(data).expect("write request");
        client
            .write_all(format!("{}\n", exec_proto::HANDSHAKE_GO).as_bytes())
            .expect("write GO");
        read_request_and_handshake(server, Duration::from_secs(5)).map(|(request, _conn)| request)
    }

    #[test]
    fn test_parse_request_preserves_utf8_args() {
        // The host serializes ExecRequest with serde_json::to_string, which emits
        // non-ASCII characters as raw UTF-8 bytes — they must round-trip intact.
        let json = "{\"command\":[\"touch\",\"/data/héllo wörld.txt\"]}\n";
        let request = parse_request(json.as_bytes()).expect("request should parse");
        assert_eq!(request.command, vec!["touch", "/data/héllo wörld.txt"]);
        assert!(!request.in_container);
        assert!(!request.tty);
    }

    #[test]
    fn test_parse_request_ascii() {
        let json = "{\"command\":[\"echo\",\"hello\"],\"in_container\":true}\n";
        let request = parse_request(json.as_bytes()).expect("request should parse");
        assert_eq!(request.command, vec!["echo", "hello"]);
        assert!(request.in_container);
    }

    #[test]
    fn test_parse_request_rejects_invalid_json() {
        assert!(parse_request(b"not json\n").is_none());
    }

    /// Protocol-faithful happy path: the client sends the request, waits for the
    /// ACK line, then sends GO — the server returns the request only after GO.
    #[test]
    fn test_handshake_ack_then_go() {
        let (server, mut client) = socketpair();

        let client = std::thread::spawn(move || {
            client
                .write_all(b"{\"command\":[\"true\"],\"in_container\":false}\n")
                .expect("write request");
            // Wait for the full ACK line before sending GO.
            let mut ack = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                client
                    .read_exact(&mut byte)
                    .expect("server closed before ACK");
                if byte[0] == b'\n' {
                    break;
                }
                ack.push(byte[0]);
            }
            assert_eq!(ack, exec_proto::HANDSHAKE_ACK.as_bytes());
            client
                .write_all(format!("{}\n", exec_proto::HANDSHAKE_GO).as_bytes())
                .expect("write GO");
            client
        });

        let (request, _conn) = read_request_and_handshake(server, Duration::from_secs(5))
            .expect("handshake should complete");
        assert_eq!(request.command, vec!["true"]);
        client.join().unwrap();
    }

    /// No GO after ACK (the snapshot-pause orphan shape): the server must time
    /// out, close the connection, and never hand the request to execution. The
    /// client must observe exactly ACK then EOF — no Exit/Error response, which
    /// is the proof nothing executed.
    #[test]
    fn test_handshake_no_go_times_out_without_executing() {
        let (server, mut client) = socketpair();
        client
            .write_all(b"{\"command\":[\"true\"],\"in_container\":false}\n")
            .expect("write request");

        let start = Instant::now();
        let result = read_request_and_handshake(server, Duration::from_millis(200));
        assert!(result.is_none(), "handshake without GO must not execute");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timeout must be bounded (thread reclaimed), took {:?}",
            start.elapsed()
        );

        // Server closed the fd; the client sees the ACK it sent, then clean EOF.
        let seen = read_to_eof(&mut client);
        assert_eq!(
            seen,
            format!("{}\n", exec_proto::HANDSHAKE_ACK).into_bytes()
        );
    }

    /// No request line at all (connection accepted, host bytes lost in a vsock
    /// reset): bounded timeout, no ACK, fd closed, thread reclaimed.
    #[test]
    fn test_handshake_request_timeout_is_bounded() {
        let (server, mut client) = socketpair();

        let start = Instant::now();
        let result = read_request_and_handshake(server, Duration::from_millis(200));
        assert!(result.is_none());
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "orphaned connection must be reclaimed quickly, took {:?}",
            start.elapsed()
        );

        // No ACK was ever written — the request was never consumed.
        let seen = read_to_eof(&mut client);
        assert!(seen.is_empty(), "no bytes expected, got {:?}", seen);
    }

    /// The blocking handshake task owns the connection, so a task that never runs
    /// (spawn_blocking on a runtime that is shutting down drops it unstarted)
    /// still closes the fd instead of leaking it.
    #[test]
    fn handshake_task_dropped_unstarted_closes_connection() {
        use std::future::Future;

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        rt.shutdown_background();
        let _enter = handle.enter();

        let (server, mut client) = socketpair();
        // A child another thread forks holds a copy of the server end until its exec, and
        // the client sees EOF only when the last copy closes: this one closes 50 ms after
        // the task drops its own.
        let child_copy = server.try_clone().unwrap();
        let mut conn = std::pin::pin!(handle_connection(server));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        // One poll reaches spawn_blocking, which drops the task unstarted because
        // the pool is shut down; the join then resolves to a cancellation error.
        let _ = conn.as_mut().poll(&mut cx);
        let exec = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(child_copy);
        });

        // EOF is awaited, with a guard against a connection that is never closed.
        // RED WITH A NONBLOCKING READ: WouldBlock while the copy was open.
        client
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        let mut byte = [0u8; 1];
        match client.read(&mut byte) {
            Ok(0) => {}
            other => panic!("connection left open after the handshake task was dropped: {other:?}"),
        }
        exec.join().unwrap();
    }

    /// Client vanishes after the request (EOF before GO): close without executing.
    #[test]
    fn test_handshake_client_close_before_go() {
        let (server, mut client) = socketpair();
        client
            .write_all(b"{\"command\":[\"true\"],\"in_container\":false}\n")
            .expect("write request");
        drop(client);

        let result = read_request_and_handshake(server, Duration::from_secs(5));
        assert!(result.is_none(), "EOF before GO must not execute");
    }
}
