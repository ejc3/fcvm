use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::types::{CacheRequest, CacheVerdict, LogLine, SharedCacheVerdict};
use crate::stdio::{self, Stream};

/// Upper bound on waiting for fc-agent to close the cache handshake connection.
///
/// The close is the guest's acknowledgement of the ack (see the drain in
/// [`run_status_listener`]); it follows the guest's read within microseconds.
/// This only bounds the case where no close is coming at all — the ack was
/// suppressed because the VM is being replaced, or the VM died — so the drain
/// releases the connection instead of holding it for the process's lifetime.
const CACHE_ACK_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

// The frame shape and budget live in exec-proto, shared with the fc-agent
// producer, so the two binaries cannot drift: the producer drops telemetry
// that would overflow the budget this consumer enforces.
use exec_proto::{
    RESTORE_COMPLETE_MAX_FRAME_BYTES as RESTORE_COMPLETION_MAX_FRAME_BYTES,
    RESTORE_COMPLETE_PREFIX as RESTORE_COMPLETION_PREFIX,
};
/// How long the host reads the ACK after it accepts the connection. Firecracker connects
/// the host's listener when it sees the guest's request, before the guest's connect
/// returns, so this has to cover the guest's whole connect and write deadlines (#1080).
const RESTORE_COMPLETION_READ_TIMEOUT: std::time::Duration =
    exec_proto::RESTORE_COMPLETE_CONNECT_TIMEOUT
        .saturating_add(exec_proto::RESTORE_COMPLETE_WRITE_TIMEOUT)
        .saturating_add(std::time::Duration::from_secs(5));

/// Listen for fc-agent status messages on the status vsock port.
///
/// Firecracker forwards guest vsock connections to Unix sockets with format:
/// `{uds_path}_{port}` - so we listen on vsock.sock_4999 for port 4999.
///
/// Messages:
/// - "ready\n" / "ready:healthcheck\n" - podman reports the container running (the
///   second: its image defines a HEALTHCHECK). Recorded in the container-ready file the
///   health monitor reads, and `container_started` wakes the monitor.
/// - "health:starting\n" / "health:healthy\n" / "health:unhealthy\n" - what fc-agent's
///   HEALTHCHECK runs say, at each change and after a restore. Recorded in the
///   container-health file, and the monitor is woken.
/// - "exit:{code}\n" - Container exited, write exit code to file
/// - "cache-ready:{digest}\n" - The guest's (re-sendable) ask: "what am I?".
///   Answered from `cache_verdict` with "cache-ack" / "cache-restored" /
///   "cache-doomed"; a Pending verdict forwards a CacheRequest to the run loop
///   and keepalives ("cache-wait") until it decides. The guest re-asks on a
///   fresh connection whenever a snapshot boundary severs a session, so the
///   verdict must answer REPEAT asks idempotently — never re-trigger work.
/// - "reboot\n" - Guest is rebooting; set the reboot flag and stay alive so the
///   relaunched fc-agent's fresh status connections are accepted (the listener must
///   NOT exit or remove its socket, unlike the "exit:" path).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_status_listener(
    socket_path: &str,
    runtime_dir: &std::path::Path,
    vm_id: &str,
    cache_tx: Option<mpsc::Sender<CacheRequest>>,
    cache_verdict: SharedCacheVerdict,
    reboot_requested: Arc<std::sync::atomic::AtomicBool>,
    container_exited: Arc<std::sync::atomic::AtomicBool>,
    container_started: Arc<tokio::sync::Notify>,
) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::oneshot;

    // Remove stale socket if it exists
    let _ = std::fs::remove_file(socket_path);

    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("binding status listener to {}", socket_path))?;

    info!(socket = %socket_path, "Status listener started");

    let exit_file = runtime_dir.join("container-exit");
    // Cache-close drains must not block the accept loop, but they remain children of this
    // listener. Dropping the JoinSet on listener shutdown aborts every outstanding drain,
    // which makes a joined status-listener handle proof that no detached socket task remains.
    let mut cache_close_drains = tokio::task::JoinSet::new();

    // Accept connections for the lifetime of the VM ("cache-ready", "ready",
    // "exit:", "reboot", host-side "drain" probes). No idle timeout: a VM can run
    // for days before its only end-of-life message arrives, and losing the
    // listener (plus its socket) would silently break reboot-in-place and exit
    // reporting. The run loop's cleanup aborts this task.
    loop {
        while let Some(result) = cache_close_drains.try_join_next() {
            if let Err(error) = result {
                warn!(vm_id = %vm_id, error = %error, "cache-close drain task failed");
            }
        }
        let (stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                warn!(vm_id = %vm_id, error = %e, "Error accepting status connection");
                continue;
            }
        };

        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();

        loop {
            line.clear();
            let read_result = tokio::time::timeout(
                std::time::Duration::from_secs(300),
                reader.read_line(&mut line),
            )
            .await;

            let bytes = match read_result {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(e)) => {
                    warn!(vm_id = %vm_id, error = %e, "Error reading status connection");
                    break;
                }
                Err(_) => {
                    warn!(
                        vm_id = %vm_id,
                        "Timed out waiting for status message on status connection"
                    );
                    break;
                }
            };

            if bytes == 0 {
                break;
            }

            let msg = line.trim();
            if msg.is_empty() {
                continue;
            }

            if let Some(crate::health::ContainerStart::Running { healthcheck }) =
                crate::health::ContainerStart::from_message(msg)
            {
                let dir = runtime_dir.to_path_buf();
                crate::utils::off_thread(move || {
                    crate::health::write_container_start(&dir, healthcheck)
                })
                .await??;
                container_started.notify_one();
                info!(vm_id = %vm_id, healthcheck, "Container ready notification received");
            } else if let Some(health) = crate::health::health_message(msg) {
                let dir = runtime_dir.to_path_buf();
                crate::utils::off_thread(move || {
                    crate::health::write_container_health(&dir, health)
                })
                .await??;
                container_started.notify_one();
                info!(vm_id = %vm_id, health, "Container health notification received");
            } else if let Some(code_str) = msg.strip_prefix("exit:") {
                // Write exit code to file
                // Not a wake-up for the health monitor: an exit can come just before a
                // guest reboot, and a monitor that saw it at once would persist Stopped
                // and end, leaving the relaunched VM with no health monitor. It is read
                // at the monitor's next poll, as before.
                let (file, code) = (exit_file.clone(), format!("{code_str}\n"));
                crate::utils::off_thread(move || std::fs::write(file, code))
                    .await?
                    .with_context(|| format!("writing exit file: {:?}", exit_file))?;
                info!(
                    vm_id = %vm_id,
                    exit_code = %code_str,
                    "Container exit notification received"
                );
                // Signal the run loop, then KEEP ACCEPTING. A guest reboot can race
                // with a container exit (systemd stops the container, fc-agent sends
                // "exit:", THEN the reboot-notify unit sends "reboot" — both before
                // the firecracker reset). Exiting here would close the socket and
                // lose the trailing "reboot". The run loop owns termination; cleanup
                // aborts this task.
                container_exited.store(true, std::sync::atomic::Ordering::Release);
                break;
            } else if msg == "drain" {
                // Host-side probe (wait_for_reboot_decision): connections are
                // processed in accept order, so acking proves every message the
                // guest sent before the Firecracker exit has been handled — the
                // reboot/exit flags are authoritative once the ack is read.
                if let Err(e) = write_half.write_all(b"drain-ack\n").await {
                    warn!(vm_id = %vm_id, error = %e, "Failed to ack drain probe");
                }
                let _ = write_half.flush().await;
                break;
            } else if msg == "reboot" {
                // Guest is rebooting (systemd system-shutdown hook fired with verb
                // "reboot"). Record the intent so run_vm_loop relaunches Firecracker
                // in place when the child exits, then break to re-accept — the
                // relaunched fc-agent will open fresh cache-ready/ready connections.
                // Do NOT set exit_received and do NOT remove the socket.
                reboot_requested.store(true, std::sync::atomic::Ordering::Release);
                info!(vm_id = %vm_id, "Reboot notification received — VM will relaunch in place");
                break;
            } else if let Some(digest) = msg.strip_prefix("cache-ready:") {
                // The guest's ask: first ask on a fresh boot, or a RE-ask after
                // a snapshot boundary severed its previous session.
                info!(vm_id = %vm_id, digest = %digest, "Cache-ready notification received");

                // The verb this ask is answered with; None = say nothing (the
                // process is dying mid-decision — the guest keeps asking until
                // the teardown kills it, which is the correct outcome).
                let verb_for = |verdict: CacheVerdict| -> Option<&'static [u8]> {
                    match verdict {
                        CacheVerdict::Continue => Some(b"cache-ack\n".as_slice()),
                        CacheVerdict::Restored => Some(b"cache-restored\n".as_slice()),
                        CacheVerdict::Doomed => Some(b"cache-doomed\n".as_slice()),
                        CacheVerdict::Pending => None,
                    }
                };
                let standing = *cache_verdict.lock().unwrap();
                let mut answer = verb_for(standing);
                if standing != CacheVerdict::Pending {
                    info!(
                        vm_id = %vm_id,
                        verdict = ?standing,
                        "Answering cache-ready from standing verdict"
                    );
                }

                if standing == CacheVerdict::Pending {
                    if let Some(tx) = cache_tx.as_ref() {
                        // Create oneshot channel for ack
                        let (ack_tx, ack_rx) = oneshot::channel();

                        // Send cache request to main task
                        let request = CacheRequest {
                            digest: digest.to_string(),
                            ack_tx,
                        };

                        if tx.send(request).await.is_ok() {
                            // Wait for the main task to complete cache creation — no
                            // overall timeout (the host is responsible for completing),
                            // but emit a "cache-wait" keepalive every 5s. Under the
                            // SnapshotEnabled matrix the snapshot path queues on the
                            // global 10-permit snapshot semaphore BEFORE pausing the
                            // VM, so the guest keeps running with its fixed 30s
                            // cache-ack deadline ticking; without a liveness signal
                            // the guest abandons a perfectly alive handshake
                            // (CacheResult::Failed) and launches the container out of
                            // step with the host's pause (#627). The guest extends its
                            // deadline on each keepalive. While the VM is paused the
                            // bytes just queue in the socket and are drained on resume.
                            //
                            // The select also DRAINS the guest's 500ms liveness probe
                            // bytes ("\n" writes) as they arrive: leaving them unread
                            // would turn our eventual close into a vsock RST that can
                            // flush the guest's receive buffer before it reads the
                            // cache-ack, misclassifying a cold start as a warm restore
                            // (the failure mode documented in fc-agent's read path).
                            // This loop only waits for the oneshot to RESOLVE
                            // (Ok or Err). Either way the decision itself is read
                            // from the verdict cell afterwards, which the run loop
                            // writes BEFORE resolving the oneshot — so the answer
                            // can never race ahead of the decision.
                            let mut ack_rx = ack_rx;
                            let mut probe_line = String::new();
                            // Pin the keepalive timer OUTSIDE the loop so it
                            // survives across select iterations: the guest sends
                            // probe bytes every ~500ms, and each probe-read
                            // restarts the select — an inline sleep(5) would
                            // reset on every probe and never fire while the guest
                            // is running (the pre-pause semaphore-queue scenario
                            // that #627 targets).
                            let keepalive_interval =
                                tokio::time::sleep(std::time::Duration::from_secs(5));
                            tokio::pin!(keepalive_interval);
                            loop {
                                probe_line.clear();
                                tokio::select! {
                                    ack = &mut ack_rx => {
                                        match ack {
                                            Ok(()) => info!(vm_id = %vm_id, "Cache decision made, answering fc-agent"),
                                            Err(_) => {
                                                // Sender dropped without a value: the run loop
                                                // recorded Doomed first when this VM is being
                                                // replaced by a restore of the snapshot it just
                                                // created; a still-Pending verdict means the
                                                // process is going down mid-decision. The verdict
                                                // read below distinguishes them — never a bare
                                                // "cache-ack", which would let fc-agent start the
                                                // container in a doomed VM, racing teardown and
                                                // double-running startup against shared volumes.
                                                warn!(vm_id = %vm_id, "cache oneshot dropped; answering from verdict");
                                            }
                                        }
                                        break;
                                    }
                                    read = reader.read_line(&mut probe_line) => {
                                        match read {
                                            // Probe bytes drained; nothing to do.
                                            Ok(n) if n > 0 => {}
                                            // EOF / read error: this session severed (e.g.
                                            // the snapshot boundary reset). Keep waiting for
                                            // the decision so the main task's oneshot isn't
                                            // dropped mid-snapshot; the guest re-asks on a
                                            // fresh connection and gets the recorded verdict.
                                            _ => {
                                                let _ = (&mut ack_rx).await;
                                                break;
                                            }
                                        }
                                    }
                                    _ = &mut keepalive_interval => {
                                        if write_half.write_all(b"cache-wait\n").await.is_err() {
                                            let _ = (&mut ack_rx).await;
                                            break;
                                        }
                                        let _ = write_half.flush().await;
                                        // Reset for the next keepalive interval.
                                        keepalive_interval.as_mut().reset(
                                            tokio::time::Instant::now()
                                                + std::time::Duration::from_secs(5),
                                        );
                                    }
                                }
                            }
                        } else {
                            // The run loop is already gone (its receiver dropped):
                            // the verdict cell holds whatever it last recorded.
                            warn!(vm_id = %vm_id, "Failed to send cache request to main task");
                        }
                    } else {
                        // Pending with no cache channel. Our callers never
                        // construct this (a no-snapshot run starts at Continue
                        // unless it owes the balloon check, and then it has a
                        // channel; the restore path at Restored), but a bare ack here
                        // preserved the historical fallback — keep it, loudly.
                        warn!(
                            vm_id = %vm_id,
                            "cache-ready with no cache channel and no verdict; answering cache-ack"
                        );
                        answer = Some(b"cache-ack\n".as_slice());
                    }

                    // The decision (or the death of the decider) has happened;
                    // the verdict cell is authoritative for how to answer.
                    if answer.is_none() {
                        let decided = *cache_verdict.lock().unwrap();
                        answer = verb_for(decided);
                        if answer.is_none() {
                            warn!(
                                vm_id = %vm_id,
                                "cache decision died while Pending; saying nothing \
                                 (guest keeps asking until teardown)"
                            );
                        }
                    }
                }

                if let Some(verb) = answer {
                    if let Err(e) = write_half.write_all(verb).await {
                        warn!(vm_id = %vm_id, error = %e, "Failed to send cache verdict to fc-agent");
                    }
                    let _ = write_half.flush().await;
                }

                // Positive close handshake. fc-agent closes this connection the
                // instant it has read the ack (see `notify_cache_ready_and_wait`
                // in fc-agent/src/container.rs), so EOF here is PROOF the ack
                // landed and that no liveness probe is still in flight. Only then
                // is it safe to drop the connection: closing with an unread byte
                // queued turns the close into a vsock RST that can flush the
                // guest's receive buffer BEFORE it reads cache-ack, so the guest
                // classifies a cold start as a warm restore (#627). A fixed grace
                // window cannot give that guarantee — a probe landing one
                // millisecond after it expires reopens exactly the same race.
                //
                // Concurrent so the accept loop is never held up. The next
                // connection carries "ready", and it must not queue behind a
                // guest that is slow to close — or never closes, which is the
                // normal outcome when the ack was suppressed above and this VM is
                // being torn down and replaced by a restore.
                let drain_vm_id = vm_id.to_string();
                cache_close_drains.spawn(async move {
                    let deadline = tokio::time::Instant::now() + CACHE_ACK_CLOSE_TIMEOUT;
                    let mut probe = String::new();
                    loop {
                        probe.clear();
                        match tokio::time::timeout_at(deadline, reader.read_line(&mut probe)).await
                        {
                            // EOF: fc-agent closed after reading the ack.
                            Ok(Ok(0)) => {
                                debug!(vm_id = %drain_vm_id, "cache handshake connection closed by guest");
                                break;
                            }
                            // A liveness probe still in flight — discard it and
                            // keep reading. Leaving it unread is the RST above.
                            Ok(Ok(_)) => {}
                            // Reset or read error: the guest is gone either way.
                            Ok(Err(e)) => {
                                debug!(vm_id = %drain_vm_id, error = %e, "cache handshake connection ended");
                                break;
                            }
                            Err(_) => {
                                debug!(
                                    vm_id = %drain_vm_id,
                                    "guest did not close the cache handshake connection within \
                                     the bound; releasing it"
                                );
                                break;
                            }
                        }
                    }
                    // Load-bearing, not tidying: an `async move` block captures
                    // only what its body mentions. Without this the write half
                    // would stay behind and drop at the `break` below, shutting
                    // down the connection's write side while the drain is still
                    // reading — reintroducing the close-with-unread-bytes RST
                    // this whole handshake exists to prevent. Both halves must
                    // outlive the drain, so both are dropped here.
                    drop(write_half);
                });

                // Go back to accept(). fc-agent sends each status message
                // ("cache-ready", then "ready", then "exit") on a SEPARATE vsock
                // connection, so nothing more arrives on this one. Critically,
                // this connection is the one held open across the pre-start
                // snapshot's pause/resume: after resume the vsock transport can
                // fail to propagate its close, so reading it again on THIS task
                // would block for the full 300s timeout before the accept loop
                // could take the new connection carrying "ready" — stalling
                // container startup by ~5 minutes (intermittently, worse on the
                // NV2 nested kernel). That is why the close handshake above runs
                // detached: re-accepting here delivers "ready" immediately,
                // whenever this connection's EOF arrives.
                break;
            } else {
                warn!(vm_id = %vm_id, msg = %msg, "Unexpected status message");
            }
        }
    }
}

/// Bind the boot-plan vsock listener and spawn its serve loop (#632 P0.5).
///
/// For VMMs without a metadata service (Cloud Hypervisor), fc-agent fetches its plan
/// from this listener instead of MMDS. On every backend, fc-agent steps its clock at
/// boot from the host time this listener stamps (`bootplan::sync_clock_from_host`).
/// Firecracker forwards a guest connection to vsock
/// port N to the Unix socket `{uds_path}_{N}`, so we bind that path and write the plan
/// JSON (the MMDS `latest` object: `{ "container-plan": {...}, "host-time": "..." }`) to
/// each connecting guest, then close so the guest's `read_to_end` sees EOF.
///
/// The serve loop sets the host clock keys itself, at every accept, to the host clock
/// (`utils::host_clock_fields`), replacing any value the caller put in `plan`. The
/// guest sets its clock from the document it reads, and it can read it long after the caller built it: a
/// snapshot restore binds this listener before the VMM is restored, and the guest
/// connects only once it is running again.
///
/// Checking the plan, serializing it once and binding the socket happen SYNCHRONOUSLY,
/// so a failure is surfaced to the caller (returns `Err`) instead of being swallowed in
/// a detached task while the guest loops forever waiting for a plan that is never
/// served. The returned task runs for the VM's lifetime (the guest may reconnect for
/// clock sync); the caller aborts it on cleanup or on any later boot-config failure.
pub(crate) fn spawn_bootplan_listener(
    socket_path: &str,
    plan: &serde_json::Value,
    // For a restore document: `NetworkConfig::guest_tcp_direct`, read at each connection,
    // which comes after the restore's network has decided it.
    guest_tcp_direct: Option<Arc<std::sync::atomic::AtomicBool>>,
    // For a restore document made before the guest's resolvers were known: the guest that
    // connects is answered once they are.
    late_dns: Option<crate::commands::common::LateGuestDns>,
) -> Result<tokio::task::JoinHandle<()>> {
    use tokio::net::UnixListener;

    // The loop sets a key on the plan, so anything but a JSON object is refused here,
    // before the bind.
    let plan = plan
        .as_object()
        .cloned()
        .context("boot plan is not a JSON object, so host-time cannot be set on it")?;
    // The loop serializes at every accept with only the "host-time" string changed, so a
    // plan that serializes here serializes there.
    let bytes = serde_json::to_vec(&plan)
        .context("serializing boot plan")?
        .len();
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("binding boot-plan listener to {socket_path}"))?;
    info!(socket = %socket_path, bytes, "Boot-plan listener started (vsock)");

    Ok(tokio::spawn(serve_bootplan(
        listener,
        plan,
        guest_tcp_direct,
        late_dns,
        crate::utils::host_clock_now,
    )))
}

/// Accept loop for the boot-plan listener: set the host clock keys
/// (`utils::host_clock_fields`) from `now`, write the plan to the connecting guest, and
/// close the write side so the guest's `read_to_end` observes EOF.
///
/// `now` returns the time since the Unix epoch. It is called once per connection, after
/// the accept, and is a parameter so a test can supply the clock.
async fn serve_bootplan(
    listener: tokio::net::UnixListener,
    mut plan: serde_json::Map<String, serde_json::Value>,
    guest_tcp_direct: Option<Arc<std::sync::atomic::AtomicBool>>,
    late_dns: Option<crate::commands::common::LateGuestDns>,
    now: impl Fn() -> std::time::Duration,
) {
    use tokio::io::AsyncWriteExt;
    loop {
        match listener.accept().await {
            Ok((mut stream, _)) => {
                // Before the clock is read, which is to be that of the write.
                if let Some(late) = &late_dns {
                    let since = std::time::Instant::now();
                    if let Some(dns) = late.clone().await {
                        plan.insert(
                            crate::commands::common::GUEST_DNS_KEY.to_string(),
                            crate::commands::common::guest_dns_field(&dns),
                        );
                    }
                    debug!(
                        waited_ms = since.elapsed().as_millis() as u64,
                        "the guest has the name servers that answered"
                    );
                }
                for (key, value) in crate::utils::host_clock_fields(now()) {
                    plan.insert(key.to_string(), serde_json::Value::String(value));
                }
                if let Some(direct) = &guest_tcp_direct {
                    plan.insert(
                        crate::commands::common::GUEST_TCP_DIRECT_KEY.to_string(),
                        direct.load(std::sync::atomic::Ordering::Acquire).into(),
                    );
                }
                let payload = match serde_json::to_vec(&plan) {
                    Ok(payload) => payload,
                    Err(e) => {
                        warn!(error = %e, "boot-plan listener: serializing the plan failed");
                        continue;
                    }
                };
                if let Err(e) = stream.write_all(&payload).await {
                    debug!(error = %e, "boot-plan listener: write failed");
                    continue;
                }
                let _ = stream.shutdown().await;
            }
            Err(e) => {
                warn!(error = %e, "boot-plan listener: accept error");
            }
        }
    }
}

/// Resolves once with the validated ACK's outcome: the guest's optional
/// phase-timing telemetry on success, the protocol failure otherwise.
pub(crate) type RestoreCompletionReceiver = tokio::sync::oneshot::Receiver<Result<Option<String>>>;

/// Bind the restored-guest completion listener before the VMM resumes.
///
/// The output, TTY, and exec sockets are workload transports, not proof that the
/// restore handler finished. This dedicated channel carries one exact restore UUID
/// after fc-agent has completed cleanup, exec/egress rebind, and its Succeeded
/// transition. The listener resolves the restore exactly once, but it may accept
/// several connections to do it: an interrupted connect leaves a closed one behind the
/// retry that carries the frame (see [`receive_restore_completion`]). Bind is synchronous
/// so a missing correctness oracle fails setup instead of becoming a detached guest/host
/// race.
pub(crate) fn spawn_restore_completion_listener(
    socket_path: &str,
    expected_epoch: &str,
) -> Result<(tokio::task::JoinHandle<()>, RestoreCompletionReceiver)> {
    use tokio::net::UnixListener;

    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path).with_context(|| {
        format!(
            "binding restore-completion listener (phase=bind expected_epoch={expected_epoch} observed_epoch=<none>) to {socket_path}"
        )
    })?;
    let expected_epoch = expected_epoch.to_owned();
    let (completion_tx, completion_rx) = tokio::sync::oneshot::channel();
    info!(
        socket = %socket_path,
        expected_epoch = %expected_epoch,
        "Restore-completion listener started (vsock)"
    );

    let handle = tokio::spawn(async move {
        let result =
            receive_restore_completion(listener, &expected_epoch, RESTORE_COMPLETION_READ_TIMEOUT)
                .await;
        if completion_tx.send(result).is_err() {
            debug!(
                expected_epoch = %expected_epoch,
                "restore-completion receiver dropped before listener result was consumed"
            );
        }
    });
    Ok((handle, completion_rx))
}

/// Read the restore-completion ACK, accepting connections until one is decisive or the
/// budget elapses.
///
/// Firecracker connects the host's listener as soon as it sees the guest's connect request,
/// before the guest's own connect returns. If the guest then gives up (its connect timed out
/// or a signal interrupted it) and retries on a new socket, the host is left a first
/// connection that closes with no frame and a second that carries the real one. A single
/// accept would fail the restore on that first empty connection and never read the retry
/// (#1080). So the host keeps accepting: a connection that closes
/// without sending a byte is abandoned (logged as a warning) and the next is accepted, up to one
/// overall `budget` measured from the first accept. Any connection that sends bytes is
/// decisive and ends the wait: a valid frame for `expected_epoch` is returned, and a
/// malformed, oversized, wrong-generation, or timed-out frame still fails the restore. If
/// the budget passes with every connection having closed empty, the closed-connection error
/// is returned.
///
/// One task owns the listener and the loop is bounded by `budget`, so there is no unbounded
/// accept loop and no second reader of the socket.
async fn receive_restore_completion(
    listener: tokio::net::UnixListener,
    expected_epoch: &str,
    budget: std::time::Duration,
) -> Result<Option<String>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};

    // The first accept is un-timed: a guest that never connects at all is bounded by the
    // outer restore-completion gate, not here. The budget starts once a connection exists.
    let (first, _) = listener.accept().await.with_context(|| {
        format!(
            "restore-completion protocol failed (phase=accept expected_epoch={expected_epoch} observed_epoch=<none>)"
        )
    })?;
    let deadline = tokio::time::Instant::now() + budget;
    let mut stream = first;
    let mut abandoned: u64 = 0;
    loop {
        let mut frame = Vec::with_capacity(RESTORE_COMPLETION_MAX_FRAME_BYTES);
        let mut limited =
            tokio::io::BufReader::new(stream).take((RESTORE_COMPLETION_MAX_FRAME_BYTES + 1) as u64);
        match tokio::time::timeout_at(deadline, limited.read_until(b'\n', &mut frame)).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                return Err(error).with_context(|| {
                    format!(
                        "restore-completion protocol failed (phase=read-frame expected_epoch={expected_epoch} observed_epoch=<io-error>)"
                    )
                });
            }
            Err(_) => {
                anyhow::bail!(
                    "restore-completion protocol timed out (phase=read-frame expected_epoch={expected_epoch} observed_epoch=<incomplete> timeout={budget:?})"
                );
            }
        }

        if frame.is_empty() {
            // The connection closed without sending a byte: the guest gave up connecting, or
            // the VMM closed it. A retry on a new socket may still carry the frame, so keep
            // accepting until the budget.
            abandoned += 1;
            warn!(
                expected_epoch = %expected_epoch,
                abandoned,
                "restore-completion: a connection closed without a frame; waiting for another within the budget"
            );
            match tokio::time::timeout_at(deadline, listener.accept()).await {
                Ok(Ok((next, _))) => {
                    stream = next;
                    continue;
                }
                Ok(Err(error)) => {
                    return Err(error).with_context(|| {
                        format!(
                            "restore-completion protocol failed (phase=accept expected_epoch={expected_epoch} observed_epoch=<none>)"
                        )
                    });
                }
                Err(_) => {
                    // The budget passed with no decisive connection. Report the empty-frame
                    // case that every connection presented.
                    return validate_restore_completion_frame(&frame, expected_epoch);
                }
            }
        }

        // A connection that sent bytes is decisive: validate it (a valid frame is returned,
        // anything else fails the restore), without accepting any further connection.
        return validate_restore_completion_frame(&frame, expected_epoch);
    }
}

/// Validate one ACK frame against the expected restore generation.
///
/// Frame shape: `restore-complete:<epoch>[ <telemetry>]\n`. Only the epoch is
/// identity; everything after the first space is the guest's phase-timing
/// telemetry, returned for logging and never interpreted. An agent that sends
/// no telemetry (the frame ends at the epoch) is fully valid.
fn validate_restore_completion_frame(frame: &[u8], expected_epoch: &str) -> Result<Option<String>> {
    if frame.len() > RESTORE_COMPLETION_MAX_FRAME_BYTES {
        anyhow::bail!(
            "restore-completion protocol failed (phase=validate-frame expected_epoch={expected_epoch} observed_epoch=<oversized> bytes={})",
            frame.len()
        );
    }

    if frame.is_empty() {
        anyhow::bail!(
            "restore-completion protocol failed (phase=validate-frame expected_epoch={expected_epoch} observed_epoch=<none>): the acknowledgement connection closed without a frame (the guest gave up connecting, or the VMM closed it)"
        );
    }

    let message = std::str::from_utf8(frame).map_err(|error| {
        anyhow::anyhow!(
            "restore-completion protocol failed (phase=validate-frame expected_epoch={expected_epoch} observed_epoch=<invalid-utf8>): {error}"
        )
    })?;
    let payload = message
        .strip_prefix(RESTORE_COMPLETION_PREFIX)
        .and_then(|value| value.strip_suffix('\n'))
        .filter(|value| !value.is_empty() && !value.contains('\n'))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "restore-completion protocol failed (phase=validate-frame expected_epoch={expected_epoch} observed_epoch=<malformed> frame={message:?})"
            )
        })?;
    let (observed_epoch, telemetry) = match payload.split_once(' ') {
        Some((epoch, telemetry)) => (
            epoch,
            (!telemetry.is_empty()).then(|| telemetry.to_string()),
        ),
        None => (payload, None),
    };
    anyhow::ensure!(
        !observed_epoch.is_empty(),
        "restore-completion protocol failed (phase=validate-frame expected_epoch={expected_epoch} observed_epoch=<malformed> frame={message:?})"
    );
    anyhow::ensure!(
        observed_epoch == expected_epoch,
        "restore-completion protocol rejected generation (phase=validate-epoch expected_epoch={expected_epoch} observed_epoch={observed_epoch})"
    );
    Ok(telemetry)
}

/// How long teardown gives a prepare's output listener to read the guest's last lines, and then the
/// writer to write them. The VMM is killed alongside, so the connection normally ends well within it.
pub(crate) const OUTPUT_DRAIN_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

/// File in a VM's data directory that holds the container's output while `podman prepare` runs. That
/// command forwards none of the output (its stdout carries the JSON result), so before this file a
/// prepare whose container failed left no record of why. Teardown copies it to
/// `/tmp/fcvm-container-<vm_id>.log`, beside the Firecracker log.
pub(crate) const CONTAINER_LOG: &str = "container.log";

/// Where [`CONTAINER_LOG`] goes when it reaches [`CONTAINER_LOG_CAP`]; teardown copies it too, to
/// `/tmp/fcvm-container.1-<vm_id>.log`.
pub(crate) const CONTAINER_LOG_ROTATED: &str = "container.log.1";

/// The most bytes [`CONTAINER_LOG`] holds before it moves to [`CONTAINER_LOG_ROTATED`] and starts over,
/// so a prepare whose container prints without end keeps at most twice this, and always its latest lines.
pub(crate) const CONTAINER_LOG_CAP: u64 = 64 << 20;

/// The task keeping a prepare's container output and the token that tells it to stop.
pub struct ContainerLogWriter {
    /// The writer's result: how many lines it wrote, or the error that stopped it. `finish`
    /// reports an error, so a log that is missing or cut short is a teardown failure.
    pub(crate) handle: tokio::task::JoinHandle<std::io::Result<u64>>,
    pub(crate) stop: tokio_util::sync::CancellationToken,
    /// Teardown cancels this instead of aborting the output listener: the listener then stops
    /// accepting connections and reads the established one to its end, so the lines the guest
    /// sent as it went down reach this writer.
    pub(crate) listener_drain: tokio_util::sync::CancellationToken,
}

impl ContainerLogWriter {
    /// Start keeping the lines broadcast on `rx` in `dir`/[`CONTAINER_LOG`].
    pub(crate) fn spawn(
        rx: tokio::sync::broadcast::Receiver<LogLine>,
        dir: &std::path::Path,
    ) -> Self {
        let stop = tokio_util::sync::CancellationToken::new();
        let path = dir.join(CONTAINER_LOG);
        let token = stop.clone();
        let handle = tokio::spawn(write_container_log(rx, path, token, CONTAINER_LOG_CAP));
        Self {
            handle,
            stop,
            listener_drain: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Drain and join the output listener, then finish the writer, each within `bound`: the listener
    /// stops accepting connections and reads the established one to its end, so the lines the guest
    /// sent as it went down reach the file before the writer stops. A listener still running at
    /// `bound` is aborted and joined. Every path that tears down a prepare's output ends here.
    pub(crate) async fn finish_after_listener(
        self,
        listener: Option<tokio::task::JoinHandle<()>>,
        bound: std::time::Duration,
    ) -> Result<(), String> {
        self.listener_drain.cancel();
        let mut errors = Vec::new();
        if let Some(mut listener) = listener {
            let joined = match tokio::time::timeout(bound, &mut listener).await {
                Ok(joined) => joined,
                Err(_) => {
                    warn!(?bound, "the output listener did not reach the end of the guest's output; stopping it");
                    listener.abort();
                    listener.await
                }
            };
            if let Err(error) = joined {
                if !error.is_cancelled() {
                    errors.push(format!("joining output listener: {error}"));
                }
            }
        }
        if let Err(error) = self.finish(bound).await {
            errors.push(error);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Tell the writer to stop once it has written the lines already sent, and wait at most `bound`
    /// for it, so the file is whole before teardown copies it. A writer still running at `bound` is
    /// aborted and joined, so it does not write on while teardown copies and removes its file. Call
    /// it after the output listener, the only sender of new lines, has been joined.
    pub(crate) async fn finish(self, bound: std::time::Duration) -> Result<(), String> {
        self.stop.cancel();
        let mut handle = self.handle;
        match tokio::time::timeout(bound, &mut handle).await {
            Ok(Ok(Ok(_lines))) => Ok(()),
            Ok(Ok(Err(e))) => Err(format!(
                "could not keep the container's output in {CONTAINER_LOG}: {e}"
            )),
            Ok(Err(e)) => Err(format!("joining the container log writer: {e}")),
            Err(_) => {
                handle.abort();
                let _ = handle.await;
                Err(format!(
                    "the container log writer did not finish within {bound:?}; stopped it"
                ))
            }
        }
    }
}

/// A record longer than `cap` cut to fit it, after a line saying how long it was, so one line
/// without a newline cannot take the file past the cap.
fn fit_to_cap(text: String, cap: u64) -> String {
    let cap = usize::try_from(cap).unwrap_or(usize::MAX);
    if text.len() <= cap {
        return text;
    }
    let note = format!(
        "fcvm: the next line was cut to fit the log from {} bytes\n",
        text.len()
    );
    let mut keep = cap.saturating_sub(note.len() + 1);
    while !text.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{note}{}\n", &text[..keep])
}

async fn open_container_log(path: &std::path::Path) -> std::io::Result<tokio::fs::File> {
    tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .await
}

/// Append every line broadcast on `rx` to `path` as `<stream>: <content>`, and return how many lines
/// were written. The file is flushed before it returns or rotates, so a write that failed is reported. It returns when the channel closes, or when `stop` fires and the lines already sent
/// are written. Each line is its own write. A receiver more than the channel's capacity behind loses
/// lines; it writes how many in their place, so the file never reads as the whole output when it is
/// not. Before a line would take the file past `cap` bytes, the file moves to `<path>.1` (replacing
/// the one before) and a new one starts with a line saying so. The files are created 0600: the
/// output is the workload's and can carry what other local users should not read.
pub(crate) async fn write_container_log(
    mut rx: tokio::sync::broadcast::Receiver<LogLine>,
    path: std::path::PathBuf,
    stop: tokio_util::sync::CancellationToken,
    cap: u64,
) -> std::io::Result<u64> {
    use tokio::io::AsyncWriteExt;
    use tokio::sync::broadcast::error::{RecvError, TryRecvError};
    let rotated = path.with_file_name(CONTAINER_LOG_ROTATED);
    let mut file = open_container_log(&path).await?;
    let mut size = 0u64; // bytes of output in the current file, not counting its rotation note
    let mut written = 0u64;
    let mut stopping = false;
    loop {
        let next = if stopping {
            // Stopped: write what was sent before the stop, then return.
            match rx.try_recv() {
                Ok(line) => Ok(line),
                Err(TryRecvError::Lagged(lost)) => Err(lost),
                Err(TryRecvError::Empty | TryRecvError::Closed) => {
                    file.flush().await?;
                    return Ok(written);
                }
            }
        } else {
            tokio::select! {
                biased;
                received = rx.recv() => match received {
                    Ok(line) => Ok(line),
                    Err(RecvError::Lagged(lost)) => Err(lost),
                    Err(RecvError::Closed) => {
                        file.flush().await?;
                        return Ok(written);
                    }
                },
                () = stop.cancelled() => {
                    stopping = true;
                    continue;
                }
            }
        };
        let text = match next {
            Ok(line) => {
                written += 1;
                format!("{}: {}\n", line.stream, line.content)
            }
            Err(lost) => format!("fcvm: {lost} lines of container output were dropped here\n"),
        };
        let text = fit_to_cap(text, cap);
        if size > 0 && size + text.len() as u64 > cap {
            file.flush().await?;
            drop(file);
            tokio::fs::rename(&path, &rotated).await?;
            file = open_container_log(&path).await?;
            file.write_all(
                format!("fcvm: the earlier output is in {CONTAINER_LOG_ROTATED}\n").as_bytes(),
            )
            .await?;
            size = 0;
        }
        file.write_all(text.as_bytes()).await?;
        size += text.len() as u64;
    }
}

/// The next connection on `listener`, or `None` when `drain` is cancelled with none queued. A
/// connection the guest made before the drain request is returned and read, not dropped.
///
/// tokio's accept answers from the readiness its I/O driver last saw, which lags a connection
/// made a moment before the drain request woke this task, so the queue is asked directly with a
/// non-blocking `accept4(2)`.
async fn accept_unless_drained(
    listener: &tokio::net::UnixListener,
    drain: &tokio_util::sync::CancellationToken,
) -> Option<std::io::Result<tokio::net::UnixStream>> {
    use std::os::fd::{AsRawFd, FromRawFd};
    tokio::select! {
        biased;
        accepted = listener.accept() => Some(accepted.map(|(stream, _)| stream)),
        () = drain.cancelled() => {
            // SAFETY: accept4 on a listening socket this function borrows; a returned fd is new
            // and owned by the UnixStream made from it.
            let fd = unsafe {
                libc::accept4(
                    listener.as_raw_fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                )
            };
            if fd < 0 {
                return None;
            }
            let stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
            Some(tokio::net::UnixStream::from_std(stream))
        }
    }
}

/// The stream name of fc-agent's own lines on the output connection (`AGENT_STREAM` in
/// fc-agent/src/output.rs).
const AGENT_STREAM: &str = "agent";

/// Bidirectional I/O listener for container stdin/stdout/stderr.
///
/// Listens on port 4997 for raw output from fc-agent.
/// Protocol (all lines are newline-terminated):
///   Guest -> Host: "stdout:content" or "stderr:content"
///   Guest -> Host: "agent:<when> <line>", fc-agent's own log line (a restore's progress
///     lines, which it keeps off the serial console) and when it logged it. Logged under
///     `fcvm::agent` (`utils::log_agent_line`); never container output.
///   Host -> Guest: "stdin:content" (written to container stdin)
///
/// Lines are forwarded (to stdout/stderr and to `log_tx`) as they arrive and are
/// never retained: the listener runs for the whole life of the VM, so holding
/// every line would grow without bound.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_output_listener(
    socket_path: &str,
    vm_id: &str,
    log_tx: Option<tokio::sync::broadcast::Sender<LogLine>>,
    reconnect_notify: Arc<tokio::sync::Notify>,
    non_blocking_output: bool,
    emit_output: bool,
    connected_tx: Option<tokio::sync::oneshot::Sender<()>>,
    drain: Option<tokio_util::sync::CancellationToken>,
) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::UnixListener;

    // Remove stale socket if it exists
    let _ = std::fs::remove_file(socket_path);

    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("binding output listener to {}", socket_path))?;

    info!(socket = %socket_path, "Output listener started");

    let mut lines_forwarded: u64 = 0;
    let mut connection_count: u64 = 0;
    let mut lines_read = 0u64;
    let drain = drain.unwrap_or_default();

    // Accept the first connection (no timeout — image import can take 10+ min). A drain
    // request before the guest connects (a setup that failed early) ends the listener at
    // once: there is no connection to read.
    let initial_stream = match accept_unless_drained(&listener, &drain).await {
        None => {
            info!(vm_id = %vm_id, "Asked to drain before the guest opened its output connection");
            let _ = std::fs::remove_file(socket_path);
            return Ok(());
        }
        Some(Ok(stream)) => stream,
        Some(Err(e)) => {
            warn!(vm_id = %vm_id, error = %e, "Error accepting initial output connection");
            let _ = std::fs::remove_file(socket_path);
            return Ok(());
        }
    };
    connection_count += 1;
    debug!(vm_id = %vm_id, connection_count, "Output connection established");
    if let Some(tx) = connected_tx {
        let _ = tx.send(());
    }

    let mut reader = BufReader::new(initial_stream);
    // read_until keeps the bytes of a line it was interrupted in (a select! arm firing), where
    // read_line would lose them, so the buffer is cleared only after a whole line.
    let mut line_bytes: Vec<u8> = Vec::new();
    let mut draining = false;

    // Read lines from the current connection.
    // fc-agent may reconnect multiple times (snapshot create/restore cycles).
    // Always prefer the newest connection — if a new connection arrives while
    // reading from the current one, switch to it. The latest connection is
    // always the right one because it's from fc-agent's latest vsock connect.
    loop {
        // Race: read data vs new connection vs reconnect signal vs a drain request. Once draining,
        // only the established connection is read, until its end.
        tokio::select! {
            result = reader.read_until(b'\n', &mut line_bytes) => {
                match result {
                    Ok(0) if draining => {
                        info!(vm_id = %vm_id, lines_read, "Output connection EOF while draining");
                        break;
                    }
                    Ok(0) => {
                        // EOF — connection closed. Wait for next.
                        info!(vm_id = %vm_id, lines_read, "Output connection EOF");
                        // Asked to drain with no connection open or queued: there is nothing
                        // left to read.
                        let Some(accepted) = accept_unless_drained(&listener, &drain).await else {
                            break;
                        };
                        match accepted {
                            Ok(s) => {
                                connection_count += 1;
                                lines_read = 0;
                                debug!(vm_id = %vm_id, connection_count, "Output connection established (after EOF)");
                                reader = BufReader::new(s);
                                line_bytes.clear();
                                continue;
                            }
                            Err(e) => {
                                warn!(vm_id = %vm_id, error = %e, "Accept failed after EOF");
                                break;
                            }
                        }
                    }
                    Ok(n) => {
                        lines_read += 1;
                        if lines_read <= 3 || lines_read.is_multiple_of(1000) {
                            debug!(vm_id = %vm_id, lines_read, bytes = n, "Output line received");
                        }
                        let text = String::from_utf8_lossy(&line_bytes).into_owned();
                        line_bytes.clear();
                        let line = text.trim_end();
                        if let Some((stream, content)) = line.split_once(':') {
                            if stream == "heartbeat" {
                                info!(vm_id = %vm_id, phase = %content, "VM heartbeat");
                            } else if stream == AGENT_STREAM {
                                // fc-agent's own line: fcvm's log, not the container's
                                // output and not its log stream.
                                crate::utils::log_agent_line(content);
                                continue;
                            } else {
                                // `podman prepare` reserves stdout for its single JSON result
                                // and stderr for host diagnostics, so it forwards nothing here.
                                // The line is still read and discarded, so a silenced guest
                                // can never backpressure container startup.
                                if emit_output {
                                    let to = if stream == "stdout" {
                                        Stream::Out
                                    } else {
                                        Stream::Err
                                    };
                                    if non_blocking_output {
                                        stdio::print_or_drop(to, content);
                                    } else {
                                        stdio::print(to, content).await;
                                    }
                                }
                                lines_forwarded += 1;
                            }
                            if let Some(ref tx) = log_tx {
                                let _ = tx.send(LogLine {
                                    stream: stream.to_string(),
                                    content: content.to_string(),
                                });
                            }
                        }
                    }
                    Err(e) => {
                        warn!(vm_id = %vm_id, error = %e, "Read error on output connection");
                        break;
                    }
                }
            }
            () = drain.cancelled(), if !draining => {
                info!(vm_id = %vm_id, lines_read, "Draining the output connection");
                draining = true;
            }
            accept = listener.accept(), if !draining => {
                // New connection arrived while reading — switch to it.
                // The latest connection is always from fc-agent's latest reconnect.
                match accept {
                    Ok((new_stream, _)) => {
                        connection_count += 1;
                        info!(vm_id = %vm_id, connection_count, lines_read, "Switching to newer output connection");
                        reader = BufReader::new(new_stream);
                        line_bytes.clear();
                        lines_read = 0;
                    }
                    Err(e) => {
                        warn!(vm_id = %vm_id, error = %e, "Accept failed for new connection");
                        break;
                    }
                }
            }
            _ = reconnect_notify.notified(), if !draining => {
                info!(vm_id = %vm_id, lines_read, "Reconnect signal, waiting for new connection");
                let Some(accepted) = accept_unless_drained(&listener, &drain).await else {
                    break;
                };
                match accepted {
                    Ok(s) => {
                        connection_count += 1;
                        lines_read = 0;
                        debug!(vm_id = %vm_id, connection_count, "Output connection established (after signal)");
                        reader = BufReader::new(s);
                        line_bytes.clear();
                    }
                    Err(e) => {
                        warn!(vm_id = %vm_id, error = %e, "Accept failed after signal");
                        break;
                    }
                }
            }
        }
    }

    if emit_output && !non_blocking_output {
        stdio::written(Stream::Out).await;
        stdio::written(Stream::Err).await;
    }

    // Clean up
    let _ = std::fs::remove_file(socket_path);

    info!(vm_id = %vm_id, lines = lines_forwarded, "Output listener finished");
    Ok(())
}

#[cfg(test)]
mod container_log_tests {
    use super::*;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use tokio_util::sync::CancellationToken;

    fn line(n: usize) -> LogLine {
        LogLine {
            stream: "stdout".into(),
            content: format!("line {n}"),
        }
    }

    #[tokio::test]
    async fn every_line_reaches_the_file_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONTAINER_LOG);
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let writer = tokio::spawn(write_container_log(
            rx,
            path.clone(),
            CancellationToken::new(),
            CONTAINER_LOG_CAP,
        ));
        for n in 0..5 {
            tx.send(line(n)).unwrap();
        }
        tx.send(LogLine {
            stream: "stderr".into(),
            content: "boom".into(),
        })
        .unwrap();
        drop(tx);
        assert_eq!(writer.await.unwrap().unwrap(), 6);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "stdout: line 0\nstdout: line 1\nstdout: line 2\nstdout: line 3\nstdout: line 4\nstderr: boom\n"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "the container's output is created readable by its owner only"
        );
    }

    #[tokio::test]
    async fn a_lagging_writer_says_how_many_lines_it_lost() {
        // Ten lines into a channel that holds four, before the writer reads any: the writer must say
        // it lost six, not write the last four as if they were the whole output.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONTAINER_LOG);
        let (tx, rx) = tokio::sync::broadcast::channel(4);
        for n in 0..10 {
            tx.send(line(n)).unwrap();
        }
        drop(tx);
        let written = write_container_log(
            rx,
            path.clone(),
            CancellationToken::new(),
            CONTAINER_LOG_CAP,
        )
        .await
        .unwrap();
        assert_eq!(written, 4);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fcvm: 6 lines of container output were dropped here\nstdout: line 6\nstdout: line 7\nstdout: line 8\nstdout: line 9\n"
        );
    }

    #[tokio::test]
    async fn stop_writes_the_lines_already_sent_while_a_sender_is_still_alive() {
        // Teardown holds a sender (VmContext keeps one for subscribe_logs), so the channel never closes;
        // the writer must still finish, and must not drop the lines sent before the stop.
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let writer = ContainerLogWriter::spawn(rx, dir.path());
        for n in 0..3 {
            tx.send(line(n)).unwrap();
        }
        writer
            .finish(std::time::Duration::from_secs(2))
            .await
            .expect("the writer finishes while a sender is alive");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(CONTAINER_LOG)).unwrap(),
            "stdout: line 0\nstdout: line 1\nstdout: line 2\n"
        );
        drop(tx);
    }

    #[tokio::test]
    async fn a_draining_listener_reads_the_open_connection_to_its_end() {
        // Teardown asks the listener to drain before the guest's last line has arrived; that line
        // must still reach the log, and the listener must return at the connection's end.
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("output-drain.sock");
        let socket_str = socket_path.to_string_lossy().to_string();
        let (log_tx, mut log_rx) = tokio::sync::broadcast::channel::<LogLine>(16);
        let drain = CancellationToken::new();
        let (connected_tx, connected_rx) = tokio::sync::oneshot::channel();
        let listener = tokio::spawn({
            let drain = drain.clone();
            async move {
                run_output_listener(
                    &socket_str,
                    "test-vm",
                    Some(log_tx),
                    std::sync::Arc::new(tokio::sync::Notify::new()),
                    false,
                    false,
                    Some(connected_tx),
                    Some(drain),
                )
                .await
            }
        });
        for _ in 0..200 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let mut guest = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        connected_rx.await.unwrap();
        drain.cancel();
        tokio::io::AsyncWriteExt::write_all(&mut guest, b"stderr:the last words\n")
            .await
            .unwrap();
        drop(guest);
        tokio::time::timeout(std::time::Duration::from_secs(5), listener)
            .await
            .expect("a draining listener returns at the connection's end")
            .unwrap()
            .unwrap();
        let line = log_rx
            .try_recv()
            .expect("the line sent after the drain request is kept");
        assert_eq!(
            (line.stream.as_str(), line.content.as_str()),
            ("stderr", "the last words")
        );
    }

    #[test]
    fn a_failed_setup_joins_the_writer_before_removing_its_directory() {
        // Aborting the writer and dropping its handle let it keep writing while
        // cleanup_failed_prepare removed the directory. No runtime fault reaches this branch
        // cheaply, so the order is pinned in the source.
        let source = include_str!("mod.rs");
        let branch = source
            .split("VM setup failed, cleaning up resources")
            .nth(1)
            .expect("the setup-failure branch")
            .split("cleanup_failed_prepare(")
            .next()
            .unwrap();
        assert!(
            branch.contains("finish_after_listener("),
            "the listener is drained and the writer joined"
        );
        assert!(
            !branch.contains("writer.handle.abort()"),
            "the writer is not just aborted"
        );
    }

    #[tokio::test]
    async fn finishing_after_the_listener_keeps_what_the_guest_sends_as_teardown_starts() {
        // Both teardown paths go through finish_after_listener. The guest's last line arrives
        // after it has started; with the listener aborted instead of drained, that line was lost.
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("output-finish.sock");
        let socket_str = socket_path.to_string_lossy().to_string();
        let (log_tx, log_rx) = tokio::sync::broadcast::channel::<LogLine>(16);
        let writer = ContainerLogWriter::spawn(log_rx, dir.path());
        let (connected_tx, connected_rx) = tokio::sync::oneshot::channel();
        let drain = writer.listener_drain.clone();
        let listener = tokio::spawn(async move {
            let _ = run_output_listener(
                &socket_str,
                "test-vm",
                Some(log_tx),
                std::sync::Arc::new(tokio::sync::Notify::new()),
                false,
                false,
                Some(connected_tx),
                Some(drain),
            )
            .await;
        });
        for _ in 0..200 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let mut guest = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        connected_rx.await.unwrap();
        let guest = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            tokio::io::AsyncWriteExt::write_all(&mut guest, b"stderr:exit 1: the reason\n")
                .await
                .unwrap();
        });
        writer
            .finish_after_listener(Some(listener), OUTPUT_DRAIN_BOUND)
            .await
            .expect("the listener and the writer finish");
        guest.await.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(CONTAINER_LOG)).unwrap(),
            "stderr: exit 1: the reason\n"
        );
    }

    /// A setup that fails before the guest opens its output connection drains a listener still
    /// in its first accept. That accept used to ignore the drain request, so every such failure
    /// waited the whole drain bound before the listener was aborted (#1127). The clock is
    /// paused, so the wait the old listener spent is read off tokio's clock, not a stopwatch.
    #[tokio::test(start_paused = true)]
    async fn a_listener_drained_before_the_guest_connects_ends_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("output-early.sock");
        let socket_str = socket_path.to_string_lossy().to_string();
        let (log_tx, log_rx) = tokio::sync::broadcast::channel::<LogLine>(16);
        let writer = ContainerLogWriter::spawn(log_rx, dir.path());
        let drain = writer.listener_drain.clone();
        let listener = tokio::spawn(async move {
            let _ = run_output_listener(
                &socket_str,
                "test-vm",
                Some(log_tx),
                std::sync::Arc::new(tokio::sync::Notify::new()),
                false,
                false,
                None,
                Some(drain),
            )
            .await;
        });
        while !socket_path.exists() {
            tokio::task::yield_now().await;
        }
        let started = tokio::time::Instant::now();
        writer
            .finish_after_listener(Some(listener), OUTPUT_DRAIN_BOUND)
            .await
            .expect("the listener and the writer finish");
        assert!(
            started.elapsed() < OUTPUT_DRAIN_BOUND,
            "draining a listener no guest connected to took {:?}, the whole drain bound",
            started.elapsed()
        );
    }

    /// A guest connection already queued when teardown asks the listener to drain is read to
    /// its end, not dropped: the accept is tried before the drain request. Repeated, because an
    /// unbiased select picks either ready arm at random.
    #[tokio::test]
    async fn a_connection_queued_before_the_drain_request_is_kept() {
        for attempt in 0..32 {
            let dir = tempfile::tempdir().unwrap();
            let socket_path = dir.path().join("output-queued.sock");
            let socket_str = socket_path.to_string_lossy().to_string();
            let (log_tx, log_rx) = tokio::sync::broadcast::channel::<LogLine>(16);
            let writer = ContainerLogWriter::spawn(log_rx, dir.path());
            let drain = writer.listener_drain.clone();
            let listener = tokio::spawn(async move {
                let _ = run_output_listener(
                    &socket_str,
                    "test-vm",
                    Some(log_tx),
                    std::sync::Arc::new(tokio::sync::Notify::new()),
                    false,
                    false,
                    None,
                    Some(drain),
                )
                .await;
            });
            while !socket_path.exists() {
                tokio::task::yield_now().await;
            }
            // The test's runtime is single-threaded: the listener cannot run between the
            // connection and the drain request, so both arms are ready when it next does.
            let mut guest = std::os::unix::net::UnixStream::connect(&socket_path).unwrap();
            std::io::Write::write_all(&mut guest, b"stderr:queued before teardown\n").unwrap();
            drop(guest);
            writer
                .finish_after_listener(Some(listener), OUTPUT_DRAIN_BOUND)
                .await
                .expect("the listener and the writer finish");
            assert_eq!(
                std::fs::read_to_string(dir.path().join(CONTAINER_LOG)).unwrap(),
                "stderr: queued before teardown\n",
                "attempt {attempt}"
            );
        }
    }

    /// A writer that cannot keep the container's output (here: its directory is gone, as on a
    /// full or read-only data filesystem the open or a write fails) must say so to teardown,
    /// which records it as a cleanup failure. It used to log a warning and report success,
    /// so a prepare published a missing or cut-short log with no failure recorded (#1126).
    #[tokio::test]
    async fn a_writer_that_could_not_keep_the_output_fails_finish() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("removed");
        let (tx, rx) = tokio::sync::broadcast::channel(4);
        let writer = ContainerLogWriter::spawn(rx, &gone);
        tx.send(line(0)).unwrap();
        let error = writer
            .finish(std::time::Duration::from_secs(5))
            .await
            .expect_err("a log the writer could not open is a failed finish");
        assert!(error.contains(CONTAINER_LOG), "{error}");

        // The same through the path both teardowns take.
        let (_tx, rx) = tokio::sync::broadcast::channel(4);
        let writer = ContainerLogWriter::spawn(rx, &gone);
        let error = writer
            .finish_after_listener(None, std::time::Duration::from_secs(5))
            .await
            .expect_err("finish_after_listener reports the writer's failure");
        assert!(error.contains(CONTAINER_LOG), "{error}");
    }

    #[tokio::test]
    async fn a_line_longer_than_the_cap_is_cut_to_fit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONTAINER_LOG);
        let (tx, rx) = tokio::sync::broadcast::channel(4);
        tx.send(LogLine {
            stream: "stdout".into(),
            content: "y".repeat(1000),
        })
        .unwrap();
        drop(tx);
        write_container_log(rx, path.clone(), CancellationToken::new(), 100)
            .await
            .unwrap();
        let kept = std::fs::read_to_string(&path).unwrap();
        assert!(
            kept.len() <= 100,
            "{} bytes in a log capped at 100",
            kept.len()
        );
        assert!(
            kept.starts_with("fcvm: the next line was cut to fit the log from 1009 bytes\n"),
            "{kept:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_last_write_is_reported() {
        // tokio's File::write_all returns once its buffer holds the bytes; the write itself runs
        // later. Every write to /dev/full fails, so a writer that returns without flushing reports
        // success for a line that never reached the file.
        let (tx, rx) = tokio::sync::broadcast::channel(4);
        tx.send(line(0)).unwrap();
        drop(tx);
        let result = write_container_log(
            rx,
            std::path::PathBuf::from("/dev/full"),
            CancellationToken::new(),
            CONTAINER_LOG_CAP,
        )
        .await;
        assert!(result.is_err(), "the failed write is reported: {result:?}");
    }

    #[tokio::test]
    async fn finish_stops_a_writer_it_gave_up_waiting_for() {
        // A writer that does not finish in time must not outlive finish, or it keeps writing while
        // teardown copies and removes its file. This one cannot finish: its log is a FIFO with no
        // reader, so its open blocks.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONTAINER_LOG);
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let writer = ContainerLogWriter::spawn(rx, dir.path());
        let err = writer
            .finish(std::time::Duration::from_millis(100))
            .await
            .expect_err("a writer blocked in open does not finish");
        // The writer task owns the receiver, so the count says whether the task is still alive.
        let receivers = tx.receiver_count();
        // Give the FIFO a reader for good, so an open still blocked on the blocking pool returns and
        // the runtime can shut down whatever the assertions below find.
        std::mem::forget(
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
                .unwrap(),
        );
        assert!(err.contains("did not finish"), "{err}");
        assert_eq!(receivers, 0, "the writer task is gone once finish returns");
    }

    #[tokio::test]
    async fn the_log_moves_aside_at_the_cap_and_keeps_the_latest_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONTAINER_LOG);
        let (tx, rx) = tokio::sync::broadcast::channel(64);
        // Each line is 15 bytes ("stdout: line N\n" for N < 10); a 40-byte cap holds two.
        for n in 0..5 {
            tx.send(line(n)).unwrap();
        }
        drop(tx);
        write_container_log(rx, path.clone(), CancellationToken::new(), 40)
            .await
            .unwrap();
        let note = "fcvm: the earlier output is in container.log.1\n";
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{note}stdout: line 4\n"),
            "the current file holds the latest line"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(CONTAINER_LOG_ROTATED)).unwrap(),
            format!("{note}stdout: line 2\nstdout: line 3\n"),
            "the file before it is kept as container.log.1"
        );
        assert!(std::fs::metadata(&path).unwrap().len() <= 40 + note.len() as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::shared_cache_verdict;
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn restore_completion_rejects_the_wrong_epoch_with_exact_diagnostics() {
        let error = validate_restore_completion_frame(
            b"restore-complete:observed-generation\n",
            "expected-generation",
        )
        .expect_err("a stale or foreign restore generation must fail closed");
        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.contains("phase=validate-epoch"),
            "protocol failure must identify its phase: {diagnostic}"
        );
        assert!(
            diagnostic.contains("expected_epoch=expected-generation"),
            "protocol failure must identify the expected epoch: {diagnostic}"
        );
        assert!(
            diagnostic.contains("observed_epoch=observed-generation"),
            "protocol failure must identify the observed epoch: {diagnostic}"
        );
    }

    #[test]
    fn restore_completion_accepts_a_bare_epoch_without_telemetry() {
        let telemetry = validate_restore_completion_frame(b"restore-complete:epoch-1\n", "epoch-1")
            .expect("a bare-epoch frame is fully valid");
        assert_eq!(telemetry, None);
    }

    #[test]
    fn restore_completion_returns_phase_telemetry_after_the_epoch() {
        let telemetry = validate_restore_completion_frame(
            b"restore-complete:epoch-1 {\"tcp_cleanup_ms\":12.5,\"total_ms\":40.2}\n",
            "epoch-1",
        )
        .expect("telemetry after the epoch must not fail validation");
        assert_eq!(
            telemetry.as_deref(),
            Some("{\"tcp_cleanup_ms\":12.5,\"total_ms\":40.2}")
        );
    }

    #[test]
    fn every_producer_frame_passes_the_consumer_including_the_overflow_clamp() {
        // The producer and this parser share exec-proto's budget; a frame the
        // guest can build must never fail the host on size. The oversized
        // case exercises the producer's drop-to-{} clamp end to end.
        for telemetry in ["", "{\"total_ms\":40.2}", &"x".repeat(4096)] {
            let frame = exec_proto::restore_complete_frame("epoch-1", telemetry);
            validate_restore_completion_frame(frame.as_bytes(), "epoch-1")
                .expect("a producer-built frame must always validate");
        }
    }

    #[test]
    fn restore_completion_validates_only_the_epoch_ahead_of_telemetry() {
        // Telemetry is never identity: a wrong epoch fails no matter what
        // rides behind it, and telemetry content is returned verbatim, not
        // parsed.
        let error = validate_restore_completion_frame(
            b"restore-complete:stale-generation {\"total_ms\":1.0}\n",
            "expected-generation",
        )
        .expect_err("telemetry must not rescue a stale generation");
        assert!(
            format!("{error:#}").contains("observed_epoch=stale-generation"),
            "unexpected diagnostic: {error:#}"
        );

        // A frame that is all telemetry and no epoch is malformed.
        let error = validate_restore_completion_frame(b"restore-complete: {}\n", "epoch-1")
            .expect_err("an empty epoch must fail closed");
        assert!(
            format!("{error:#}").contains("<malformed>"),
            "unexpected diagnostic: {error:#}"
        );
    }

    /// The host reads the ACK for longer than the guest may take to connect and write it:
    /// the host's timer starts when Firecracker connects its listener, before the guest's
    /// connect returns (#1080).
    #[test]
    fn the_host_reads_the_ack_for_longer_than_the_guest_may_take_to_send_it() {
        assert!(
            RESTORE_COMPLETION_READ_TIMEOUT
                > exec_proto::RESTORE_COMPLETE_CONNECT_TIMEOUT
                    + exec_proto::RESTORE_COMPLETE_WRITE_TIMEOUT,
            "the read timeout {RESTORE_COMPLETION_READ_TIMEOUT:?} does not cover the guest's connect and write"
        );
    }

    /// A guest that gives up on the acknowledgement leaves the host a connection with no
    /// frame (#1080). The error names that case instead of calling an empty frame malformed.
    #[test]
    fn an_empty_acknowledgement_frame_names_the_closed_connection() {
        let error = validate_restore_completion_frame(b"", "epoch-1")
            .expect_err("an empty frame must fail closed");
        assert!(
            format!("{error:#}").contains("the acknowledgement connection closed without a frame"),
            "unexpected diagnostic: {error:#}"
        );
    }

    // A real UnixListener in a temp dir, so the accept loop is exercised end to end. The
    // budget is injected small so a test does not wait the production 25 s.
    fn restore_ack_listener() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        tokio::net::UnixListener,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("restore-ack.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        (dir, sock, listener)
    }

    /// A connection that closes without sending a byte does not end the wait: the host keeps
    /// accepting, so a guest that retried the ACK on a new socket is still answered (#1080).
    /// It fails if the receiver stops at the first connection, which would fail the restore
    /// on the empty connection and never read the valid frame behind it.
    ///
    /// Both connections are queued into the listener backlog before the receiver runs, so
    /// the accept order is fixed and the receiver never races a client connect.
    #[tokio::test]
    async fn restore_completion_waits_past_an_empty_connection_for_a_valid_frame() {
        let (_dir, sock, listener) = restore_ack_listener();

        // First connection: connect, then close without writing anything.
        drop(tokio::net::UnixStream::connect(&sock).await.unwrap());
        // Second connection: a valid frame with telemetry. Kept alive so its bytes stay
        // readable until the receiver accepts it.
        let mut c2 = tokio::net::UnixStream::connect(&sock).await.unwrap();
        c2.write_all(b"restore-complete:epoch-1 {\"total_ms\":7.0}\n")
            .await
            .unwrap();
        c2.flush().await.unwrap();

        let telemetry =
            receive_restore_completion(listener, "epoch-1", std::time::Duration::from_secs(5))
                .await
                .expect("a valid frame behind an empty connection must be accepted");
        assert_eq!(telemetry.as_deref(), Some("{\"total_ms\":7.0}"));
    }

    /// Any connection that sends bytes is decisive: a wrong-generation frame fails the
    /// restore at once, even with a connection that would send a valid frame queued behind
    /// it. It fails if the receiver stops at the first connection, which would report the
    /// empty connection in front and never reach the wrong-generation frame.
    #[tokio::test]
    async fn restore_completion_fails_on_the_first_decisive_frame_behind_an_empty_connection() {
        let (_dir, sock, listener) = restore_ack_listener();

        // Queue, in order: an empty connection, a wrong-generation frame, and a valid frame
        // that must never be reached.
        drop(tokio::net::UnixStream::connect(&sock).await.unwrap());
        let mut c2 = tokio::net::UnixStream::connect(&sock).await.unwrap();
        c2.write_all(b"restore-complete:other-generation\n")
            .await
            .unwrap();
        c2.flush().await.unwrap();
        let mut c3 = tokio::net::UnixStream::connect(&sock).await.unwrap();
        c3.write_all(b"restore-complete:epoch-1\n").await.unwrap();
        c3.flush().await.unwrap();

        let error =
            receive_restore_completion(listener, "epoch-1", std::time::Duration::from_secs(5))
                .await
                .expect_err("a wrong-generation frame must fail the restore");
        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.contains("phase=validate-epoch"),
            "the decisive frame's rejection must name its phase: {diagnostic}"
        );
        assert!(
            diagnostic.contains("observed_epoch=other-generation"),
            "the decisive frame's rejection must name the wrong generation: {diagnostic}"
        );
    }

    /// A run of connections that all close without a frame waits the whole budget, then
    /// fails with the closed-connection error. It fails if the receiver gives up on the first
    /// empty connection, which returns far sooner than the budget.
    #[tokio::test]
    async fn restore_completion_waits_the_budget_then_reports_the_closed_connection() {
        let (_dir, sock, listener) = restore_ack_listener();
        let budget = std::time::Duration::from_millis(700);

        // Four connections, each closing without a byte, queued before the receiver runs.
        for _ in 0..4 {
            drop(tokio::net::UnixStream::connect(&sock).await.unwrap());
        }

        let started = std::time::Instant::now();
        let error = receive_restore_completion(listener, "epoch-1", budget)
            .await
            .expect_err("a run of empty connections must fail closed");
        let waited = started.elapsed();
        assert!(
            format!("{error:#}").contains("the acknowledgement connection closed without a frame"),
            "unexpected diagnostic: {error:#}"
        );
        assert!(
            waited >= std::time::Duration::from_millis(500),
            "the host must keep accepting until the budget elapses, not give up on the first \
             empty connection (waited {waited:?}, budget {budget:?})"
        );
    }

    /// Verify that write_whole_line to a broken pipe doesn't panic (returns Err),
    /// while println! would panic with "failed printing to stdout".
    #[test]
    fn test_writeln_survives_broken_pipe() {
        use std::os::unix::io::FromRawFd;

        // O_CLOEXEC, and a bounded retry below: a sibling test thread can
        // fork between pipe() and drop(), and until that child execs it holds
        // a copy of the read end, so the very first write may not see EPIPE.
        let (read_fd, write_fd) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).unwrap();
        drop(read_fd);

        let mut writer = unsafe {
            std::fs::File::from_raw_fd(std::os::unix::io::IntoRawFd::into_raw_fd(write_fd))
        };
        let mut result = crate::utils::write_whole_line(&mut writer, "test output");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while result.is_ok() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            result = crate::utils::write_whole_line(&mut writer, "test output");
        }

        assert!(
            result.is_err(),
            "write_whole_line should return Err on broken pipe"
        );
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
    }

    /// Helper: spawn the output listener, wait for socket, return JoinHandle.
    async fn spawn_listener(
        socket_path: &std::path::Path,
        lossy: bool,
    ) -> tokio::task::JoinHandle<Result<()>> {
        let socket_str = socket_path.to_string_lossy().to_string();
        let reconnect = std::sync::Arc::new(tokio::sync::Notify::new());
        let handle = tokio::spawn(async move {
            run_output_listener(
                &socket_str,
                "test-vm",
                None,
                reconnect,
                lossy,
                true,
                None,
                None,
            )
            .await
        });
        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(socket_path.exists(), "output socket not created");
        handle
    }

    /// fc-agent's own lines on the output connection (`agent:<when> <line>`, a restore's
    /// progress lines) are fcvm's log, not container output: they reach neither the
    /// container's log stream nor its stdout or stderr.
    ///
    /// RED WITHOUT THE `agent` STREAM: the first line on the log stream was the agent's,
    /// as stream "agent".
    #[tokio::test]
    async fn the_agents_own_lines_are_not_container_output() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("output-agent.sock");
        let socket_str = socket_path.to_string_lossy().to_string();
        let (log_tx, mut log_rx) = tokio::sync::broadcast::channel::<LogLine>(16);
        let reconnect = std::sync::Arc::new(tokio::sync::Notify::new());
        let listener = tokio::spawn(async move {
            run_output_listener(
                &socket_str,
                "test-vm",
                Some(log_tx),
                reconnect,
                false,
                false,
                None,
                None,
            )
            .await
        });
        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let mut stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        stream
            .write_all(
                b"agent:1795332623625264 [fc-agent] handling restore (epoch=e)\n\
                  agent:1795332623625300 [fc-agent] restore phases complete (epoch=e)\n\
                  stdout:hello from the container\n",
            )
            .await
            .unwrap();
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), log_rx.recv())
            .await
            .expect("the listener forwarded nothing")
            .unwrap();
        assert_eq!(
            (first.stream.as_str(), first.content.as_str()),
            ("stdout", "hello from the container")
        );
        drop(stream);
        listener.abort();
    }

    /// Resident set size of this process, in bytes.
    fn resident_bytes() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status
            .lines()
            .find(|l| l.starts_with("VmRSS:"))
            .expect("VmRSS in /proc/self/status");
        let kb: u64 = line
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse().ok())
            .expect("VmRSS value");
        kb * 1024
    }

    /// The listener runs for the whole life of the VM, so it must not retain the
    /// guest output it forwards. `podman prepare` is the worst case: it passes
    /// emit_output=false and drops the listener's result, so anything the listener
    /// keeps is unreachable memory held for the full startup budget.
    #[tokio::test]
    async fn test_output_listener_does_not_retain_forwarded_lines() {
        const LINES: usize = 150_000;
        const CONTENT_BYTES: usize = 512;
        // Retaining every line costs >75 MB; forwarding without retaining costs
        // the read buffer plus the broadcast backlog, both well under a megabyte.
        const MAX_GROWTH_BYTES: u64 = 24 * 1024 * 1024;

        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("output-retain.sock");
        let socket_str = socket_path.to_string_lossy().to_string();

        // log_tx fires for every line regardless of emit_output, so counting its
        // deliveries is a deterministic "the listener has processed all N lines".
        let (log_tx, mut log_rx) = tokio::sync::broadcast::channel::<LogLine>(1024);
        let reconnect = std::sync::Arc::new(tokio::sync::Notify::new());
        let listener = tokio::spawn(async move {
            run_output_listener(
                &socket_str,
                "test-vm",
                Some(log_tx),
                reconnect,
                false,
                false, // emit_output=false: the `podman prepare` path
                None,
                None,
            )
            .await
        });
        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(socket_path.exists(), "output socket not created");

        let mut stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let baseline = resident_bytes();

        let writer = tokio::spawn(async move {
            let line = format!("stdout:{}\n", "x".repeat(CONTENT_BYTES));
            for _ in 0..LINES {
                stream.write_all(line.as_bytes()).await.unwrap();
            }
            stream.flush().await.unwrap();
            drop(stream);
        });

        let mut seen = 0usize;
        while seen < LINES {
            match log_rx.recv().await {
                Ok(_) => seen += 1,
                // The receiver is slower than the listener; skipped lines were
                // still processed, which is what this test is counting.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => seen += n as usize,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("listener dropped log channel after {seen}/{LINES} lines")
                }
            }
        }
        let growth = resident_bytes().saturating_sub(baseline);
        writer.await.unwrap();
        listener.abort();

        assert!(
            growth < MAX_GROWTH_BYTES,
            "listener grew {} MiB while forwarding {} lines of {} bytes; it is retaining \
             output that no caller can read (limit {} MiB)",
            growth / (1024 * 1024),
            LINES,
            CONTENT_BYTES,
            MAX_GROWTH_BYTES / (1024 * 1024),
        );
    }

    /// With --non-blocking-output, the listener processes all input without blocking.
    #[tokio::test]
    async fn test_output_listener_lossy_mode_processes_all_input() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("output-lossy.sock");

        let listener = spawn_listener(&socket_path, true).await;

        let mut stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        for i in 0..100 {
            stream
                .write_all(format!("stdout:lossy-line-{}\n", i).as_bytes())
                .await
                .unwrap();
        }
        drop(stream);

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        listener.abort();
        let err = listener.await.unwrap_err();
        assert!(
            err.is_cancelled(),
            "lossy listener should be cancelled, not panicked: {:?}",
            err
        );
    }

    /// Default mode processes lines normally when stdout is healthy.
    #[tokio::test]
    async fn test_output_listener_default_mode_processes_lines() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("output-default.sock");

        let listener = spawn_listener(&socket_path, false).await;

        let mut stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        stream
            .write_all(b"stdout:hello\nstderr:world\n")
            .await
            .unwrap();
        drop(stream);

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        listener.abort();
        let err = listener.await.unwrap_err();
        assert!(
            err.is_cancelled(),
            "default listener should be cancelled, not panicked: {:?}",
            err
        );
    }

    /// The marks of the container's start and exit are written off the runtime's thread. A write
    /// that waited for the disk there stopped every other task, the VM's network included.
    #[tokio::test]
    async fn a_mark_that_waits_for_the_disk_stops_no_other_task() {
        for (message, file, content) in [
            ("ready\n", "container-ready.tmp", "ready\n"),
            ("exit:3\n", "container-exit", "3\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (go_on, written) = crate::utils::file_that_waits(&dir.path().join(file));
            let socket_path = dir.path().join("status.sock");
            let listener = tokio::spawn({
                let (socket, dir) = (socket_path.clone(), dir.path().to_path_buf());
                async move {
                    run_status_listener(
                        socket.to_str().unwrap(),
                        &dir,
                        "vm-test",
                        None,
                        shared_cache_verdict(CacheVerdict::Pending),
                        Arc::default(),
                        Arc::default(),
                        Arc::default(),
                    )
                    .await
                }
            });
            while !socket_path.exists() {
                tokio::task::yield_now().await;
            }
            let mut guest = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
            guest.write_all(message.as_bytes()).await.unwrap();
            // The listener has the message long before this ends, and its write waits.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let _ = go_on.send(());
            let (others_ran, written) = written.join().unwrap();
            assert!(others_ran, "the write of {file} held the runtime's thread");
            assert_eq!(String::from_utf8(written).unwrap(), content);
            listener.abort();
            let _ = listener.await;
        }
    }

    /// An exit notification does not wake the health monitor. A container can exit just
    /// before a guest reboot; a monitor woken by that exit would persist Stopped and end
    /// before the reboot relaunch removes the exit file, and the relaunched VM would have
    /// no health monitor.
    #[tokio::test]
    async fn an_exit_notification_does_not_wake_the_health_monitor() {
        let temp_dir = tempfile::tempdir().unwrap();
        let runtime_dir = temp_dir.path().to_path_buf();
        let socket_path = runtime_dir.join("status.sock");
        let socket_path_string = socket_path.to_string_lossy().to_string();
        let runtime_dir_for_task = runtime_dir.clone();
        let container_started = Arc::new(tokio::sync::Notify::new());
        let container_started_for_task = container_started.clone();
        let exit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exit_flag_for_task = exit_flag.clone();

        let listener_task = tokio::spawn(async move {
            run_status_listener(
                &socket_path_string,
                &runtime_dir_for_task,
                "vm-test",
                None,
                shared_cache_verdict(CacheVerdict::Pending),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                exit_flag_for_task,
                container_started_for_task,
            )
            .await
        });
        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let mut stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        stream.write_all(b"exit:3\n").await.unwrap();
        drop(stream);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !exit_flag.load(std::sync::atomic::Ordering::Acquire) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "exit was not processed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // notify_one stores a permit when nobody waits, so a wake-up sent for the exit
        // would resolve this at once.
        let woken = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            container_started.notified(),
        )
        .await;
        listener_task.abort();
        assert!(
            woken.is_err(),
            "the exit notification woke the health monitor"
        );
        assert_eq!(
            std::fs::read_to_string(runtime_dir.join("container-exit")).unwrap(),
            "3\n"
        );
    }

    /// A start notification is recorded for the health monitor, with whether the image
    /// has a HEALTHCHECK, and wakes it.
    #[tokio::test]
    async fn a_start_notification_is_recorded_and_wakes_the_health_monitor() {
        let temp_dir = tempfile::tempdir().unwrap();
        let runtime_dir = temp_dir.path().to_path_buf();
        let socket_path = runtime_dir.join("status.sock");
        let socket_path_string = socket_path.to_string_lossy().to_string();
        let runtime_dir_for_task = runtime_dir.clone();
        let container_started = Arc::new(tokio::sync::Notify::new());
        let container_started_for_task = container_started.clone();

        let listener_task = tokio::spawn(async move {
            run_status_listener(
                &socket_path_string,
                &runtime_dir_for_task,
                "vm-test",
                None,
                shared_cache_verdict(CacheVerdict::Pending),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                container_started_for_task,
            )
            .await
        });
        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let mut stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        stream.write_all(b"ready:healthcheck\n").await.unwrap();
        drop(stream);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            container_started.notified(),
        )
        .await
        .expect("the health monitor was not woken");
        listener_task.abort();

        assert_eq!(
            crate::health::read_container_start(&runtime_dir),
            crate::health::ContainerStart::Running { healthcheck: true }
        );
    }

    #[tokio::test]
    async fn test_status_listener_handles_multiple_messages_on_single_connection() {
        let temp_dir = tempfile::tempdir().unwrap();
        let runtime_dir = temp_dir.path().to_path_buf();
        let socket_path = runtime_dir.join("status.sock");
        let socket_path_string = socket_path.to_string_lossy().to_string();
        let runtime_dir_for_task = runtime_dir.clone();

        let reboot_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exit_flag_for_task = exit_flag.clone();
        let listener_task = tokio::spawn(async move {
            run_status_listener(
                &socket_path_string,
                &runtime_dir_for_task,
                "vm-test",
                None,
                shared_cache_verdict(CacheVerdict::Pending),
                reboot_flag,
                exit_flag_for_task,
                Arc::new(tokio::sync::Notify::new()),
            )
            .await
        });

        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(socket_path.exists(), "status socket was not created");

        let mut stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        stream.write_all(b"ready\nexit:0\n").await.unwrap();
        drop(stream);

        // The listener stays alive after "exit:" (it must catch a racing "reboot");
        // wait for the exit flag instead of joining, then abort.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !exit_flag.load(std::sync::atomic::Ordering::Acquire) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "listener did not process exit notification"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !listener_task.is_finished(),
            "listener must stay alive after exit: to catch a racing reboot signal"
        );
        listener_task.abort();

        assert_eq!(
            std::fs::read_to_string(runtime_dir.join("container-ready")).unwrap(),
            "ready\n"
        );
        assert_eq!(
            std::fs::read_to_string(runtime_dir.join("container-exit")).unwrap(),
            "0\n"
        );
    }

    /// The drain probe is the positive handshake wait_for_reboot_decision uses:
    /// connections are processed in accept order, so the "drain-ack" reply proves
    /// every earlier guest message has been handled.
    #[tokio::test]
    async fn test_status_listener_acks_drain_probe_after_prior_messages() {
        use tokio::io::AsyncReadExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let runtime_dir = temp_dir.path().to_path_buf();
        let socket_path = runtime_dir.join("status.sock");
        let socket_path_string = socket_path.to_string_lossy().to_string();
        let runtime_dir_for_task = runtime_dir.clone();

        let reboot_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reboot_for_task = reboot_flag.clone();
        let exit_for_task = exit_flag.clone();
        let listener_task = tokio::spawn(async move {
            run_status_listener(
                &socket_path_string,
                &runtime_dir_for_task,
                "vm-test",
                None,
                shared_cache_verdict(CacheVerdict::Pending),
                reboot_for_task,
                exit_for_task,
                Arc::new(tokio::sync::Notify::new()),
            )
            .await
        });

        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // Earlier guest message (reboot), then the host's drain probe.
        let mut s1 = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        s1.write_all(b"reboot\n").await.unwrap();
        drop(s1);
        let mut probe = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        probe.write_all(b"drain\n").await.unwrap();
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), probe.read(&mut buf))
            .await
            .expect("drain ack timed out")
            .unwrap();
        assert!(n > 0, "listener must ack the drain probe");
        // By accept-order, the earlier reboot message MUST be processed by now.
        assert!(
            reboot_flag.load(std::sync::atomic::Ordering::Acquire),
            "drain-ack received but earlier reboot message not yet processed"
        );
        listener_task.abort();
    }

    /// A slow cache-snapshot (host queued on the snapshot semaphore) must emit
    /// "cache-wait" keepalives on the cache-ready connection BEFORE the final
    /// "cache-ack", so the guest can extend its fixed deadline instead of
    /// abandoning a live handshake (#627).
    #[tokio::test]
    async fn test_status_listener_emits_cache_wait_keepalive_before_ack() {
        use tokio::io::AsyncReadExt;

        let temp_dir = tempfile::tempdir().unwrap();
        let runtime_dir = temp_dir.path().to_path_buf();
        let socket_path = runtime_dir.join("status.sock");
        let socket_path_string = socket_path.to_string_lossy().to_string();
        let runtime_dir_for_task = runtime_dir.clone();

        // cache handler that takes >5s (one keepalive interval) to decide.
        // Records the verdict BEFORE resolving the oneshot (the run-loop
        // contract the listener answers from).
        let verdict = shared_cache_verdict(CacheVerdict::Pending);
        let (cache_tx, mut cache_rx) = mpsc::channel::<CacheRequest>(1);
        let decider_verdict = verdict.clone();
        tokio::spawn(async move {
            if let Some(req) = cache_rx.recv().await {
                tokio::time::sleep(std::time::Duration::from_millis(5600)).await;
                *decider_verdict.lock().unwrap() = CacheVerdict::Continue;
                let _ = req.ack_tx.send(());
            }
        });

        let reboot_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let listener_task = tokio::spawn(async move {
            run_status_listener(
                &socket_path_string,
                &runtime_dir_for_task,
                "vm-test",
                Some(cache_tx),
                verdict,
                reboot_flag,
                exit_flag,
                Arc::new(tokio::sync::Notify::new()),
            )
            .await
        });

        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let mut stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        stream.write_all(b"cache-ready:sha256:abc\n").await.unwrap();

        // Collect everything the host writes until the ack arrives.
        let mut received = String::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut buf = [0u8; 256];
        while !received.contains("cache-ack") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no cache-ack within deadline; got: {received:?}"
            );
            let n = tokio::time::timeout(std::time::Duration::from_secs(10), stream.read(&mut buf))
                .await
                .expect("read timed out")
                .unwrap();
            assert!(n > 0, "connection closed before ack; got: {received:?}");
            received.push_str(std::str::from_utf8(&buf[..n]).unwrap());
        }

        let wait_pos = received.find("cache-wait");
        let ack_pos = received.find("cache-ack").unwrap();
        assert!(
            wait_pos.is_some() && wait_pos.unwrap() < ack_pos,
            "expected at least one cache-wait keepalive before cache-ack; got: {received:?}"
        );
        listener_task.abort();
    }

    /// Same as above, but the guest continuously sends probe bytes ("\n") every
    /// 500ms — matching production behaviour. Before the pinned-timer fix, the
    /// inline `sleep(5)` was reset by each probe-read and would NEVER fire,
    /// leaving the guest without keepalives during the pre-pause semaphore queue.
    #[tokio::test]
    async fn test_status_listener_keepalive_fires_despite_probe_traffic() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt as _};

        let temp_dir = tempfile::tempdir().unwrap();
        let runtime_dir = temp_dir.path().to_path_buf();
        let socket_path = runtime_dir.join("status.sock");
        let socket_path_string = socket_path.to_string_lossy().to_string();
        let runtime_dir_for_task = runtime_dir.clone();

        // cache handler that takes >5s (one keepalive interval) to decide.
        // Records the verdict BEFORE resolving the oneshot (the run-loop
        // contract the listener answers from).
        let verdict = shared_cache_verdict(CacheVerdict::Pending);
        let (cache_tx, mut cache_rx) = mpsc::channel::<CacheRequest>(1);
        let decider_verdict = verdict.clone();
        tokio::spawn(async move {
            if let Some(req) = cache_rx.recv().await {
                tokio::time::sleep(std::time::Duration::from_millis(5600)).await;
                *decider_verdict.lock().unwrap() = CacheVerdict::Continue;
                let _ = req.ack_tx.send(());
            }
        });

        let reboot_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let listener_task = tokio::spawn(async move {
            run_status_listener(
                &socket_path_string,
                &runtime_dir_for_task,
                "vm-test",
                Some(cache_tx),
                verdict,
                reboot_flag,
                exit_flag,
                Arc::new(tokio::sync::Notify::new()),
            )
            .await
        });

        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // Split the stream so a background task can write probes while the
        // main task reads the host's responses.
        let stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let (read_half, mut write_half) = stream.into_split();

        write_half
            .write_all(b"cache-ready:sha256:abc\n")
            .await
            .unwrap();

        // Background task: send probe "\n" every 500ms (mimics fc-agent).
        // Before the pinned-timer fix, these resets prevented the keepalive
        // timer from ever firing.
        let probe_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe_done_clone = probe_done.clone();
        let probe_task = tokio::spawn(async move {
            while !probe_done_clone.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if write_half.write_all(b"\n").await.is_err() {
                    break;
                }
            }
        });

        // Collect everything the host writes until the ack arrives.
        let mut received = String::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut buf = [0u8; 256];
        let mut read_half = tokio::io::BufReader::new(read_half);
        while !received.contains("cache-ack") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no cache-ack within deadline; got: {received:?}"
            );
            let n = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                AsyncReadExt::read(&mut read_half, &mut buf),
            )
            .await
            .expect("read timed out")
            .unwrap();
            assert!(n > 0, "connection closed before ack; got: {received:?}");
            received.push_str(std::str::from_utf8(&buf[..n]).unwrap());
        }

        probe_done.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = probe_task.await;

        let wait_pos = received.find("cache-wait");
        let ack_pos = received.find("cache-ack").unwrap();
        assert!(
            wait_pos.is_some() && wait_pos.unwrap() < ack_pos,
            "expected cache-wait keepalive before cache-ack even with probe traffic; got: {received:?}"
        );
        listener_task.abort();
    }

    /// A container "exit:" followed by a "reboot" on a separate connection (the
    /// guest-reboot race) must leave BOTH flags set — the listener may not exit
    /// after "exit:" or the trailing reboot notification would be lost.
    #[tokio::test]
    async fn test_status_listener_reboot_after_exit_race() {
        let temp_dir = tempfile::tempdir().unwrap();
        let runtime_dir = temp_dir.path().to_path_buf();
        let socket_path = runtime_dir.join("status.sock");
        let socket_path_string = socket_path.to_string_lossy().to_string();
        let runtime_dir_for_task = runtime_dir.clone();

        let reboot_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reboot_for_task = reboot_flag.clone();
        let exit_for_task = exit_flag.clone();
        let listener_task = tokio::spawn(async move {
            run_status_listener(
                &socket_path_string,
                &runtime_dir_for_task,
                "vm-test",
                None,
                shared_cache_verdict(CacheVerdict::Pending),
                reboot_for_task,
                exit_for_task,
                Arc::new(tokio::sync::Notify::new()),
            )
            .await
        });

        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // Connection 1: container exit (systemd stopping the container mid-reboot).
        let mut s1 = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        s1.write_all(b"exit:0\n").await.unwrap();
        drop(s1);
        // Connection 2: the reboot-notify unit fires afterwards.
        let mut s2 = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        s2.write_all(b"reboot\n").await.unwrap();
        drop(s2);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !reboot_flag.load(std::sync::atomic::Ordering::Acquire) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "reboot signal after exit: was lost (listener exited too early?)"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(exit_flag.load(std::sync::atomic::Ordering::Acquire));
        listener_task.abort();
    }

    // -----------------------------------------------------------------------
    // CacheVerdict contract: the listener answers every "cache-ready" ask from
    // what the owning process recorded, idempotently, and never invents an ack.
    // -----------------------------------------------------------------------

    async fn spawn_verdict_listener(
        socket_path: &std::path::Path,
        runtime_dir: std::path::PathBuf,
        cache_tx: Option<mpsc::Sender<CacheRequest>>,
        verdict: SharedCacheVerdict,
    ) -> tokio::task::JoinHandle<Result<()>> {
        let socket_path_string = socket_path.to_string_lossy().to_string();
        let reboot = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task = tokio::spawn(async move {
            run_status_listener(
                &socket_path_string,
                &runtime_dir,
                "vm-test",
                cache_tx,
                verdict,
                reboot,
                exited,
                Arc::new(tokio::sync::Notify::new()),
            )
            .await
        });
        for _ in 0..50 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(socket_path.exists(), "status socket was not created");
        task
    }

    async fn ask_and_read(
        socket_path: &std::path::Path,
        timeout: std::time::Duration,
    ) -> Option<String> {
        use tokio::io::AsyncReadExt;
        let mut stream = tokio::net::UnixStream::connect(socket_path).await.unwrap();
        stream.write_all(b"cache-ready:sha256:abc\n").await.unwrap();
        let mut buf = [0u8; 64];
        match tokio::time::timeout(timeout, stream.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => Some(String::from_utf8_lossy(&buf[..n]).into_owned()),
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_standing_restored_verdict_answers_every_ask_with_cache_restored() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("status.sock");
        let task = spawn_verdict_listener(
            &socket_path,
            temp_dir.path().to_path_buf(),
            None,
            shared_cache_verdict(CacheVerdict::Restored),
        )
        .await;

        // Twice: a restored clone can re-ask after a second boundary, and the
        // standing verdict must answer identically each time.
        for _ in 0..2 {
            let answer = ask_and_read(&socket_path, std::time::Duration::from_secs(2)).await;
            assert_eq!(answer.as_deref(), Some("cache-restored\n"));
        }
        task.abort();
    }

    #[tokio::test]
    async fn a_doomed_verdict_answers_cache_doomed_never_ack() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("status.sock");
        let task = spawn_verdict_listener(
            &socket_path,
            temp_dir.path().to_path_buf(),
            None,
            shared_cache_verdict(CacheVerdict::Doomed),
        )
        .await;

        let answer = ask_and_read(&socket_path, std::time::Duration::from_secs(2)).await;
        assert_eq!(answer.as_deref(), Some("cache-doomed\n"));
        assert!(
            !answer.unwrap().contains("cache-ack"),
            "a doomed VM must never be told to launch"
        );
        task.abort();
    }

    /// The decision is made once; repeat asks are answered from memory. This
    /// is what makes the guest's re-ask idempotent: a failed create must not
    /// be retried (and re-pause the VM) just because the guest asked again.
    #[tokio::test]
    async fn a_repeat_ask_is_answered_from_memory_without_a_second_cache_request() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("status.sock");
        let verdict = shared_cache_verdict(CacheVerdict::Pending);
        let (cache_tx, mut cache_rx) = mpsc::channel::<CacheRequest>(1);

        // Play the run loop: record the verdict BEFORE resolving the oneshot,
        // exactly as run_vm_loop does, then count any further requests.
        let requests_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let run_loop_verdict = verdict.clone();
        let seen = requests_seen.clone();
        tokio::spawn(async move {
            while let Some(req) = cache_rx.recv().await {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                *run_loop_verdict.lock().unwrap() = CacheVerdict::Continue;
                let _ = req.ack_tx.send(());
            }
        });

        let task = spawn_verdict_listener(
            &socket_path,
            temp_dir.path().to_path_buf(),
            Some(cache_tx),
            verdict,
        )
        .await;

        let first = ask_and_read(&socket_path, std::time::Duration::from_secs(2)).await;
        assert_eq!(first.as_deref(), Some("cache-ack\n"));
        let second = ask_and_read(&socket_path, std::time::Duration::from_secs(2)).await;
        assert_eq!(second.as_deref(), Some("cache-ack\n"));
        assert_eq!(
            requests_seen.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second ask must be answered from the recorded verdict, not re-forwarded"
        );
        task.abort();
    }

    /// The NV2-replace path: the run loop records Doomed and then drops the
    /// oneshot. The listener must translate that drop through the verdict —
    /// never into the historical unconditional ack.
    #[tokio::test]
    async fn a_dropped_oneshot_with_a_doomed_verdict_answers_doomed() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("status.sock");
        let verdict = shared_cache_verdict(CacheVerdict::Pending);
        let (cache_tx, mut cache_rx) = mpsc::channel::<CacheRequest>(1);

        let run_loop_verdict = verdict.clone();
        tokio::spawn(async move {
            if let Some(req) = cache_rx.recv().await {
                *run_loop_verdict.lock().unwrap() = CacheVerdict::Doomed;
                drop(req.ack_tx);
            }
        });

        let task = spawn_verdict_listener(
            &socket_path,
            temp_dir.path().to_path_buf(),
            Some(cache_tx),
            verdict,
        )
        .await;

        let answer = ask_and_read(&socket_path, std::time::Duration::from_secs(2)).await;
        assert_eq!(answer.as_deref(), Some("cache-doomed\n"));
        task.abort();
    }

    /// A decider that dies while the verdict is still Pending says NOTHING.
    /// Silence is correct: the guest keeps asking and the teardown kills it;
    /// an invented ack would launch a container into a dying VM.
    #[tokio::test]
    async fn a_decider_dying_while_pending_stays_silent() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("status.sock");
        let verdict = shared_cache_verdict(CacheVerdict::Pending);
        let (cache_tx, mut cache_rx) = mpsc::channel::<CacheRequest>(1);

        tokio::spawn(async move {
            if let Some(req) = cache_rx.recv().await {
                drop(req.ack_tx); // dies without recording anything
            }
        });

        let task = spawn_verdict_listener(
            &socket_path,
            temp_dir.path().to_path_buf(),
            Some(cache_tx),
            verdict,
        )
        .await;

        let answer = ask_and_read(&socket_path, std::time::Duration::from_millis(500)).await;
        assert_eq!(answer, None, "no verdict may be invented for a dying VM");
        task.abort();
    }

    // -----------------------------------------------------------------------
    // Boot-plan listener: "host-time" and "host-time-ns" are the host clock at
    // each accept, whatever the caller put in the plan.
    // -----------------------------------------------------------------------

    /// The instant the injected clock starts at, in nanoseconds since the epoch: a fixed
    /// time in the past, which neither a caller's stamp in these tests nor the real clock
    /// produces, three quarters of the way through its second.
    const INJECTED_NANOS: u64 = 1_786_000_000_750_000_000;
    const INJECTED_EPOCH: i64 = 1_786_000_000;

    /// Bind `socket_path` and serve `plan` on it with a clock the test owns, in
    /// nanoseconds since the epoch.
    fn serve_bootplan_with_clock(
        socket_path: &std::path::Path,
        plan: serde_json::Value,
        clock: Arc<std::sync::atomic::AtomicU64>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = tokio::net::UnixListener::bind(socket_path).unwrap();
        let plan = plan
            .as_object()
            .expect("a test plan is a JSON object")
            .clone();
        tokio::spawn(serve_bootplan(listener, plan, None, None, move || {
            std::time::Duration::from_nanos(clock.load(std::sync::atomic::Ordering::SeqCst))
        }))
    }

    /// Connect as the guest does, read the one document to EOF within the 10 s fc-agent
    /// allows that read, and parse it.
    async fn fetch_bootplan(socket_path: &std::path::Path) -> serde_json::Value {
        use tokio::io::AsyncReadExt;
        let mut stream = tokio::net::UnixStream::connect(socket_path).await.unwrap();
        let mut bytes = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            stream.read_to_end(&mut bytes),
        )
        .await
        .expect("the listener must close the connection after writing the plan")
        .unwrap();
        serde_json::from_slice(&bytes).expect("the listener serves one JSON document")
    }

    /// Take one string key out of a served document and parse it as a decimal integer,
    /// the way fc-agent reads it.
    fn take_decimal<T: std::str::FromStr>(document: &mut serde_json::Value, key: &str) -> T
    where
        T::Err: std::fmt::Display,
    {
        let removed = document
            .as_object_mut()
            .expect("the served document is a JSON object")
            .remove(key);
        let text = match &removed {
            Some(serde_json::Value::String(text)) => text,
            other => panic!(
                "the served document must carry {key} as a string, found {other:?} \
                 beside {document}"
            ),
        };
        text.parse()
            .unwrap_or_else(|error| panic!("{key} {text:?} is not a decimal integer: {error}"))
    }

    /// Take the host clock out of a served document: "host-time" in whole epoch seconds
    /// and "host-time-ns" in nanoseconds. They name one instant, so the seconds are the
    /// nanoseconds' whole seconds.
    fn take_host_clock(document: &mut serde_json::Value) -> (i64, u64) {
        let seconds: i64 = take_decimal(document, "host-time");
        let nanos: u64 = take_decimal(document, "host-time-ns");
        assert_eq!(
            seconds as u64,
            nanos / 1_000_000_000,
            "host-time and host-time-ns name different instants"
        );
        (seconds, nanos)
    }

    /// The cold-boot plan arrives carrying the host-time its builder stamped. The guest
    /// reads the plan later, so the listener replaces that value with the clock at the
    /// accept, to the nanosecond: a guest that stepped to the whole second ran behind the
    /// host by the second's fraction (issue 1194).
    ///
    /// RED BEFORE THE FIX: the document carried whole seconds only.
    #[tokio::test]
    async fn bootplan_listener_replaces_a_callers_host_time_with_the_clock_at_the_accept() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("bootplan.sock");
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(INJECTED_NANOS));
        let task = serve_bootplan_with_clock(
            &socket_path,
            serde_json::json!({
                "container-plan": { "image": "alpine:latest" },
                "host-time": "0",
            }),
            clock,
        );

        let mut served = fetch_bootplan(&socket_path).await;
        task.abort();

        assert_eq!(
            take_host_clock(&mut served),
            (INJECTED_EPOCH, INJECTED_NANOS),
            "the host clock must be the clock at the accept, not the value the plan arrived with"
        );
        assert_eq!(
            served,
            serde_json::json!({ "container-plan": { "image": "alpine:latest" } }),
            "the rest of the plan must be served as given"
        );
    }

    /// Every connection gets the clock at its own accept. The listener outlives the first
    /// read (a restored guest connects once it runs again, and a guest reconnects to sync
    /// its clock), so a stamp taken once would reach every later connection stale.
    #[tokio::test]
    async fn bootplan_connections_thirty_seconds_apart_get_host_times_thirty_seconds_apart() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("bootplan.sock");
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(INJECTED_NANOS));
        // What a caller would have stamped 68 s before the first connection.
        let callers_stamp = (INJECTED_EPOCH - 68).to_string();
        let task = serve_bootplan_with_clock(
            &socket_path,
            serde_json::json!({
                "host-time": callers_stamp,
                "restore-epoch": "epoch-1",
                "clone-ipv6": "fd00::2",
            }),
            clock.clone(),
        );

        let mut first = fetch_bootplan(&socket_path).await;
        clock.fetch_add(30_000_000_000, std::sync::atomic::Ordering::SeqCst);
        let mut second = fetch_bootplan(&socket_path).await;
        task.abort();

        let (first_time, first_nanos) = take_host_clock(&mut first);
        let (second_time, second_nanos) = take_host_clock(&mut second);
        assert_eq!(
            (second_time - first_time, second_nanos - first_nanos),
            (30, 30_000_000_000),
            "the clock moved 30 s between the two connections, so their host clocks must be \
             30 s apart: first={first_time} second={second_time}"
        );
        assert_eq!(
            first, second,
            "two connections may differ in the host clock and in nothing else"
        );
        assert_eq!(
            first,
            serde_json::json!({ "restore-epoch": "epoch-1", "clone-ipv6": "fd00::2" }),
            "every other key must be served as given"
        );
    }

    /// A snapshot restore hands over a document with no host-time and relies on the
    /// listener for it: fc-agent refuses metadata without the key. This goes through the
    /// entry point both callers use, so it also covers the clock that entry point supplies.
    /// The restore document is made before the restore's network has decided who carries
    /// guest TCP, so each connection is told what the flag holds then.
    #[tokio::test]
    async fn a_bootplan_connection_is_told_whether_guest_tcp_is_direct() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("bootplan.sock");
        let direct = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task = spawn_bootplan_listener(
            &socket_path.to_string_lossy(),
            &serde_json::json!({ "restore-epoch": "epoch-1" }),
            Some(direct.clone()),
            None,
        )
        .unwrap();
        let key = crate::commands::common::GUEST_TCP_DIRECT_KEY;
        assert_eq!(fetch_bootplan(&socket_path).await[key], false);
        direct.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(fetch_bootplan(&socket_path).await[key], true);
        task.abort();
    }

    #[tokio::test]
    async fn spawned_bootplan_listener_stamps_a_plan_that_carries_no_host_time() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("bootplan.sock");
        let task = spawn_bootplan_listener(
            &socket_path.to_string_lossy(),
            &serde_json::json!({ "restore-epoch": "epoch-1" }),
            None,
            None,
        )
        .unwrap();

        let before = crate::utils::host_clock_now().as_nanos() as u64;
        let mut served = fetch_bootplan(&socket_path).await;
        let after = crate::utils::host_clock_now().as_nanos() as u64;
        task.abort();

        let (_, host_nanos) = take_host_clock(&mut served);
        assert!(
            (before..=after).contains(&host_nanos),
            "host-time-ns {host_nanos} must be the host clock at the accept, which fell \
             between {before} and {after}"
        );
        assert_eq!(
            served,
            serde_json::json!({ "restore-epoch": "epoch-1" }),
            "the rest of the document must be served as given"
        );
    }

    /// The serve loop sets a key on the plan, so a plan that is not a JSON object cannot be
    /// served. The spawn has to say so: a listener that fails inside its task leaves the
    /// guest asking for a plan that never comes.
    #[tokio::test]
    async fn spawn_bootplan_listener_refuses_a_plan_that_is_not_a_json_object() {
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("bootplan.sock");

        let error = spawn_bootplan_listener(
            &socket_path.to_string_lossy(),
            &serde_json::json!(["container-plan", "host-time"]),
            None,
            None,
        )
        .expect_err("a boot plan that is not a JSON object must be refused at spawn");

        assert!(
            format!("{error:#}").contains("not a JSON object"),
            "the refusal must say what is wrong with the plan: {error:#}"
        );
        assert!(
            !socket_path.exists(),
            "a refused plan must not leave a bound socket behind"
        );
    }

    /// A guest that connects before the host's name servers have answered is told its
    /// resolvers once they have, with the clock of that moment.
    #[tokio::test]
    async fn a_bootplan_connection_waits_for_the_guests_resolvers() {
        use futures_util::FutureExt;
        let temp_dir = tempfile::tempdir().unwrap();
        let socket_path = temp_dir.path().join("bootplan.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let plan = serde_json::json!({ "restore-epoch": "epoch-1" });
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(INJECTED_NANOS));
        let read = Arc::clone(&clock);
        let (answer, answers) = tokio::sync::oneshot::channel();
        let late = async move { answers.await.unwrap() }.boxed().shared();
        let plan = plan.as_object().unwrap().clone();
        let task = tokio::spawn(serve_bootplan(
            listener,
            plan,
            None,
            Some(late),
            move || {
                std::time::Duration::from_nanos(read.load(std::sync::atomic::Ordering::Acquire))
            },
        ));

        let mut guest = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let mut told = Vec::new();
        let reading = tokio::io::AsyncReadExt::read_to_end(&mut guest, &mut told);
        tokio::pin!(reading);
        let soon = std::time::Duration::from_millis(200);
        assert!(tokio::time::timeout(soon, &mut reading).await.is_err());
        clock.fetch_add(2_000_000_000, std::sync::atomic::Ordering::AcqRel);
        answer
            .send(Some(crate::commands::podman::GuestDns {
                servers: vec!["10.9.0.3".to_string()],
                search: vec!["restore.example".to_string()],
            }))
            .unwrap();
        reading.await.unwrap();
        let told: serde_json::Value = serde_json::from_slice(&told).unwrap();
        assert_eq!(
            told["dns"],
            serde_json::json!({ "servers": ["10.9.0.3"], "search": ["restore.example"] })
        );
        assert_eq!(
            told["host-time"],
            serde_json::json!((INJECTED_EPOCH + 2).to_string())
        );
        task.abort();
    }

    /// A full stdout/stderr pipe in blocking mode must not freeze sibling async tasks
    /// (health monitor, signal handlers) on `snapshot run`'s `current_thread` runtime,
    /// while still preserving lossless backpressure once the consumer resumes reading.
    #[test]
    fn output_listener_blocked_on_full_pipe_does_not_stall_current_thread_runtime() {
        const CHILD_ENV: &str = "FCVM_TEST_BLOCKED_STDOUT_PIPE_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            use clap::Parser;
            use std::io::Read;
            use std::os::fd::FromRawFd;
            use tokio::io::AsyncWriteExt;

            // Watchdog thread: if the single-threaded runtime freezes on a blocking
            // write(2) to fd 1, exit(99) quickly instead of hanging the test runner.
            let done_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let sibling_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let watchdog_flag = Arc::clone(&done_flag);
            let watchdog_sibling = Arc::clone(&sibling_done);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(3));
                if !watchdog_flag.load(std::sync::atomic::Ordering::Acquire) {
                    eprintln!(
                        "WATCHDOG: current_thread runtime stalled on full stdout pipe (sibling_done={})",
                        watchdog_sibling.load(std::sync::atomic::Ordering::Acquire)
                    );
                    std::process::exit(99);
                }
            });

            // Create a pipe and fill it completely so the next write(2) blocks.
            let mut fds = [0 as libc::c_int; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            let (read_fd, write_fd) = (fds[0], fds[1]);
            let flags = unsafe { libc::fcntl(write_fd, libc::F_GETFL) };
            assert!(flags >= 0);
            assert_eq!(
                unsafe { libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
                0
            );
            let chunk = [b'x'; 4096];
            let mut prefill_bytes = 0usize;
            loop {
                let n = unsafe { libc::write(write_fd, chunk.as_ptr().cast(), chunk.len()) };
                if n > 0 {
                    prefill_bytes += n as usize;
                } else {
                    let err = std::io::Error::last_os_error();
                    assert_eq!(err.raw_os_error(), Some(libc::EAGAIN));
                    break;
                }
            }
            // Save original stdout so the Rust test harness summary reaches the parent
            // after we restore fd 1, then redirect fd 1 onto the full pipe.
            let saved_stdout = unsafe { libc::dup(libc::STDOUT_FILENO) };
            assert!(saved_stdout >= 0);
            assert_eq!(unsafe { libc::fcntl(write_fd, libc::F_SETFL, flags) }, 0);
            assert_eq!(unsafe { libc::dup2(write_fd, libc::STDOUT_FILENO) }, 1);
            unsafe { libc::close(write_fd) };

            let cli = crate::cli::Cli::try_parse_from([
                "fcvm", "snapshot", "run", "--pid", "1", "--name", "c",
            ])
            .expect("parse snapshot run");
            let rt = crate::cli::build_runtime(&cli.cmd).expect("build current_thread runtime");
            assert_eq!(
                rt.handle().runtime_flavor(),
                tokio::runtime::RuntimeFlavor::CurrentThread
            );

            let dir = tempfile::tempdir().expect("tempdir");
            let sock = dir.path().join("output.sock");
            let sock_str = sock.to_string_lossy().to_string();

            let sibling_done_task = Arc::clone(&sibling_done);
            rt.block_on(async move {
                let (connected_tx, connected_rx) = tokio::sync::oneshot::channel();
                let reconnect = Arc::new(tokio::sync::Notify::new());
                let drain = tokio_util::sync::CancellationToken::new();
                let listener_sock = sock_str.clone();
                let listener_drain = drain.clone();
                let listener = tokio::spawn(async move {
                    run_output_listener(
                        &listener_sock,
                        "vm-blocked-pipe",
                        None,
                        reconnect,
                        false,
                        true,
                        Some(connected_tx),
                        Some(listener_drain),
                    )
                    .await
                });

                for _ in 0..200 {
                    if sock.exists() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }

                let mut guest = tokio::net::UnixStream::connect(&sock)
                    .await
                    .expect("connect mock guest");
                connected_rx.await.expect("listener accepted");

                // Send more than `stdio` queues for a waiting stream, from a spawned task, so the
                // listener hits the full stdout pipe and applies backpressure.
                let line_count = 800usize;
                let payload = "p".repeat(512);
                let sender_payload = payload.clone();
                let sender = tokio::spawn(async move {
                    for i in 0..line_count {
                        let msg = format!("stdout:line-{i:03}-{sender_payload}\n");
                        guest.write_all(msg.as_bytes()).await.expect("write line");
                    }
                    guest.shutdown().await.expect("shutdown guest");
                });

                // Sibling task (health monitor / signal handler) must make progress on the
                // same current_thread runtime while the stdout pipe remains completely full.
                for _ in 0..10 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                sibling_done_task.store(true, std::sync::atomic::Ordering::Release);

                // Now start draining the pipe and verify every line arrives intact in order.
                let reader_thread = std::thread::spawn(move || {
                    let mut reader = unsafe { std::fs::File::from_raw_fd(read_fd) };
                    let mut buf = Vec::new();
                    reader.read_to_end(&mut buf).expect("read pipe");
                    buf
                });

                sender.await.expect("sender task");
                drain.cancel();
                listener.await.expect("listener join").expect("listener ok");

                // Restore original stdout so the pipe reader observes EOF and the test
                // harness summary is printed to the parent.
                assert_eq!(unsafe { libc::dup2(saved_stdout, libc::STDOUT_FILENO) }, 1);
                unsafe { libc::close(saved_stdout) };

                let received = reader_thread.join().expect("reader thread");
                assert!(received.len() >= prefill_bytes);
                let output = String::from_utf8(received[prefill_bytes..].to_vec())
                    .expect("valid utf8 output");
                let lines: Vec<&str> = output.lines().collect();
                assert_eq!(
                    lines.len(),
                    line_count,
                    "expected all {line_count} lines intact without drops"
                );
                for (i, line) in lines.iter().enumerate() {
                    assert_eq!(*line, format!("line-{i:03}-{payload}"));
                }
            });

            done_flag.store(true, std::sync::atomic::Ordering::Release);
            return;
        }

        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                "commands::podman::listeners::tests::output_listener_blocked_on_full_pipe_does_not_stall_current_thread_runtime",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env_remove("FCVM_RUNTIME_WORKERS")
            .output()
            .expect("spawn blocked-pipe child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "blocked-pipe child failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status,
        );
    }
}
