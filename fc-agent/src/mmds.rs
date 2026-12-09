use anyhow::{anyhow, Context, Result};
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::time::{sleep, Duration};

use crate::types::{LatestMetadata, Plan};

/// Where the MMDS answers.
const MMDS: &str = "http://169.254.169.254";

/// One HTTP/1.1 exchange with MMDS at `mmds` (`http://host` or `http://host:port`), on a connection of its own, bounded by
/// `timeout`. MMDS is plain HTTP on a link-local address, so fc-agent needs no TLS and
/// no proxy for it. It speaks hyper directly rather than through reqwest: in a cargo
/// invocation that also builds fcvm, feature unification gives reqwest fcvm's
/// `rustls-no-provider`, and reqwest then panics building any client in a process that
/// installed no rustls provider, which fc-agent never does.
async fn mmds_request(
    mmds: &str,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<(StatusCode, String)> {
    let host = mmds.strip_prefix("http://").unwrap_or(mmds);
    let addr = if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:80")
    };
    let addr = addr.as_str();
    let exchange = async {
        let stream = tokio::net::TcpStream::connect(addr)
            .await
            .with_context(|| format!("connecting to MMDS at {addr}"))?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .context("HTTP handshake with MMDS")?;
        let driver = tokio::spawn(conn);
        let result = async {
            let mut request = Request::builder()
                .method(method.clone())
                .uri(path)
                .header(hyper::header::HOST, host);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let response = sender
                .send_request(request.body(Empty::<Bytes>::new())?)
                .await
                .context("sending the request")?;
            let status = response.status();
            let body = response
                .into_body()
                .collect()
                .await
                .context("reading the response body")?
                .to_bytes();
            Ok((status, String::from_utf8_lossy(&body).into_owned()))
        }
        .await;
        driver.abort();
        result
    };
    tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| anyhow!("MMDS {method} {path}: no answer within {timeout:?}"))?
}

/// The lines one fetch attempt has to say. A verbose attempt says each as it happens. A
/// quiet one holds them and says them only if the attempt succeeds: the caller's retry
/// loop has printed this failure before and counts its repeats
/// ([`crate::bootplan::RetryLog`]), and every line of a failed attempt is console bytes.
struct AttemptLines<'a> {
    verbose: bool,
    held: Vec<String>,
    say: &'a mut (dyn FnMut(&str) + Send),
}

impl AttemptLines<'_> {
    fn say(&mut self, line: String) {
        if self.verbose {
            (self.say)(&line);
        } else {
            self.held.push(line);
        }
    }

    fn release(&mut self) {
        for line in self.held.drain(..) {
            (self.say)(&line);
        }
    }
}

/// Fetch the container plan from MMDS, once. With `verbose` off a failed attempt prints
/// nothing here: not its requests, not the answers it got, not the body it could not
/// parse. A successful attempt prints all of its lines either way. The error returned
/// still says which step failed.
pub async fn fetch_plan(verbose: bool) -> Result<Plan> {
    fetch_plan_from(MMDS, verbose, &mut |line| eprintln!("{line}")).await
}

async fn fetch_plan_from(
    mmds: &str,
    verbose: bool,
    say: &mut (dyn FnMut(&str) + Send),
) -> Result<Plan> {
    let mut lines = AttemptLines {
        verbose,
        held: Vec::new(),
        say,
    };
    let plan = fetch_plan_once(mmds, &mut lines).await;
    if plan.is_ok() {
        lines.release();
    }
    plan
}

async fn fetch_plan_once(mmds: &str, lines: &mut AttemptLines<'_>) -> Result<Plan> {
    lines.say(format!(
        "[fc-agent] requesting MMDS V2 session token from {mmds}/latest/api/token"
    ));
    let (token_status, token) = match mmds_request(
        mmds,
        Method::PUT,
        "/latest/api/token",
        &[("X-metadata-token-ttl-seconds", "21600")],
        Duration::from_secs(5),
    )
    .await
    {
        Ok(answer) => {
            lines.say("[fc-agent] token request succeeded".to_string());
            answer
        }
        Err(e) => {
            lines.say(format!("[fc-agent] token request FAILED: {e:#}"));
            return Err(e).context("requesting MMDS session token");
        }
    };

    lines.say(format!(
        "[fc-agent] token response status: {} {}",
        token_status.as_u16(),
        token_status.canonical_reason().unwrap_or("")
    ));

    lines.say(format!(
        "[fc-agent] got token: {} bytes ({})",
        token.len(),
        if token.is_empty() { "EMPTY!" } else { "ok" }
    ));

    lines.say(format!(
        "[fc-agent] fetching plan from {mmds}/latest/container-plan"
    ));
    let (plan_status, body) = match mmds_request(
        mmds,
        Method::GET,
        "/latest/container-plan",
        &[("X-metadata-token", &token), ("Accept", "application/json")],
        Duration::from_secs(5),
    )
    .await
    {
        Ok(answer) => {
            lines.say("[fc-agent] plan request succeeded".to_string());
            answer
        }
        Err(e) => {
            lines.say(format!("[fc-agent] plan request FAILED: {e:#}"));
            return Err(e).context("fetching from MMDS");
        }
    };
    lines.say(format!(
        "[fc-agent] plan response status: {} {}",
        plan_status.as_u16(),
        plan_status.canonical_reason().unwrap_or("")
    ));

    if !plan_status.is_success() {
        lines.say(format!(
            "[fc-agent] ERROR: HTTP {} - this is NOT a 2xx success code",
            plan_status.as_u16()
        ));
    }

    lines.say(format!(
        "[fc-agent] plan response body ({} bytes): {}",
        body.len(),
        body
    ));

    let plan: Plan = match serde_json::from_str(&body) {
        Ok(p) => {
            lines.say("[fc-agent] successfully parsed JSON into Plan struct".to_string());
            p
        }
        Err(e) => {
            lines.say("[fc-agent] JSON PARSING FAILED:".to_string());
            lines.say(format!("[fc-agent]   parse error: {}", e));
            lines.say(format!("[fc-agent]   body was: {}", body));
            return Err(e)
                .with_context(|| format!("parsing the plan (HTTP {})", plan_status.as_u16()));
        }
    };

    Ok(plan)
}

/// Fetch `/latest` metadata from MMDS (used by the boot-plan transport).
pub async fn fetch_latest_metadata_default() -> Result<LatestMetadata> {
    fetch_latest_metadata_at(MMDS).await
}

async fn fetch_latest_metadata_at(mmds: &str) -> Result<LatestMetadata> {
    let timeout = Duration::from_millis(500);
    let (_, token) = mmds_request(
        mmds,
        Method::PUT,
        "/latest/api/token",
        &[("X-metadata-token-ttl-seconds", "21600")],
        timeout,
    )
    .await?;
    let (_, body) = mmds_request(
        mmds,
        Method::GET,
        "/latest",
        &[("X-metadata-token", &token), ("Accept", "application/json")],
        timeout,
    )
    .await?;
    let metadata: LatestMetadata = serde_json::from_str(&body)?;
    Ok(metadata)
}

/// Why the restore-epoch watcher woke up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreEpochWake {
    PollInterval,
    TransportReset,
    ResetSenderClosed,
    /// The output connection was made or dropped, which changes the poll cadence.
    ArmedChanged,
    /// The host connected to the agent's restore-nudge port after it resumed the guest.
    RestoreNudge,
}

/// Latching transport-reset wakeup plus a periodic fallback.
///
/// `watch::Receiver::changed` observes a generation published before the wait
/// future is created, which closes the check-to-park lost-wakeup window. Once
/// the sender closes, the reset arm is permanently disarmed so a perpetually
/// ready `changed()` error cannot spin the metadata fetch loop.
///
/// On Firecracker the periodic fetch is the restore event only while no transport reset can
/// reach the agent: while the output writer holds an established vsock connection
/// (`ResetWatch::armed_rx`), a restore resets it and wakes this schedule, so the fetch backs
/// off to [`Self::ARMED_POLL`]. An idle guest polled MMDS every 50 ms before, 20 local HTTP
/// requests a second through virtio-net and the VMM for the guest's whole life.
///
/// A reset wakes the watcher for one fetch and changes no interval. The host binds the
/// restore-only vsock listener, with the new epoch in its document, before it resumes the
/// guest, and a guest restored behind the snapshot boundary reads that document
/// (`RestoreMetadataControl::select_transport`), so the first fetch after the reset finds
/// the epoch. If that fetch fails, nothing retries it faster than the steady poll
/// (`poll_interval`: 50 ms over MMDS, 250 ms over Cloud Hypervisor's vsock), which applies
/// because the writer dropped its connection on the reset; the watcher logs which of the
/// two happened. The reset used to open a one-second window of fetches 2 ms apart, meant
/// for an epoch that reached MMDS only after the resume. The window closed when a restore was
/// dispatched inside it, so a reset the watcher read after it had dispatched that restore
/// (the poll, or the connection edge, had woken it first) and the reset on a resumed
/// snapshot source each ran the full second: about 500 token and document requests.
struct RestoreEpochSchedule {
    reset_rx: tokio::sync::watch::Receiver<u64>,
    reset_armed: bool,
    armed_rx: tokio::sync::watch::Receiver<bool>,
    /// The poll interval while the output connection is established; None where a
    /// transport reset is not known to reach the agent on restore (Cloud Hypervisor), or
    /// once the writer has gone.
    armed_interval: Option<Duration>,
    poll_interval: Duration,
    /// The generation of the host's connections to the restore-nudge port, where the
    /// listener is bound (Cloud Hypervisor).
    nudge_rx: Option<tokio::sync::watch::Receiver<u64>>,
    fetch_failing: bool,
}

impl RestoreEpochSchedule {
    /// The backstop poll while a transport reset would wake the watcher.
    const ARMED_POLL: Duration = Duration::from_secs(10);

    fn new(transport: crate::bootplan::Transport, reset: crate::output::ResetWatch) -> Self {
        let poll_interval = match transport {
            crate::bootplan::Transport::Mmds => Duration::from_millis(50),
            crate::bootplan::Transport::Vsock => Duration::from_millis(250),
        };
        // Firecracker queues the transport reset in the device state it saves, so every
        // restore of it raises one. Cloud Hypervisor raises none: its event is the host's restore nudge.
        let armed_interval = match transport {
            crate::bootplan::Transport::Mmds => Some(Self::ARMED_POLL),
            crate::bootplan::Transport::Vsock => None,
        };
        Self {
            reset_rx: reset.reset_rx,
            reset_armed: true,
            armed_rx: reset.armed_rx,
            armed_interval,
            poll_interval,
            nudge_rx: None,
            fetch_failing: false,
        }
    }

    /// Wake on the host's restore nudge ([`crate::restore_nudge`]), and poll only as a
    /// backstop while it can: the restore event reaches the agent as an incoming connection,
    /// which Cloud Hypervisor delivers where it raises no transport reset.
    fn with_restore_nudge(mut self, nudge: tokio::sync::watch::Receiver<u64>) -> Self {
        self.nudge_rx = Some(nudge);
        self
    }

    /// A fetch the last wake asked for failed: the retry is the steady poll until one
    /// succeeds, not the backstop.
    fn fetch_failed(&mut self) {
        self.fetch_failing = true;
    }

    fn fetch_succeeded(&mut self) {
        self.fetch_failing = false;
    }

    async fn wait(&mut self) -> RestoreEpochWake {
        let armed = *self.armed_rx.borrow_and_update();
        let interval = match self.armed_interval {
            Some(armed_interval) if armed => armed_interval,
            _ if self.nudge_rx.is_some() && !self.fetch_failing => Self::ARMED_POLL,
            _ => self.poll_interval,
        };

        tokio::select! {
            _ = sleep(interval) => RestoreEpochWake::PollInterval,
            changed = self.reset_rx.changed(), if self.reset_armed => {
                match changed {
                    Ok(()) => RestoreEpochWake::TransportReset,
                    Err(_) => {
                        self.reset_armed = false;
                        RestoreEpochWake::ResetSenderClosed
                    }
                }
            }
            changed = async { self.nudge_rx.as_mut().expect("guarded").changed().await },
                if self.nudge_rx.is_some() => {
                match changed {
                    Ok(()) => RestoreEpochWake::RestoreNudge,
                    Err(_) => {
                        // The listener task is gone: the steady poll is the only event left.
                        self.nudge_rx = None;
                        RestoreEpochWake::ResetSenderClosed
                    }
                }
            }
            changed = self.armed_rx.changed(), if self.armed_interval.is_some() => {
                if changed.is_err() {
                    // The writer is gone: nothing will report a reset any more.
                    self.armed_interval = None;
                }
                RestoreEpochWake::ArmedChanged
            }
        }
    }
}

/// Watch for restore-epoch changes and handle clone restore, over either transport.
///
/// Firecracker polls MMDS; Cloud Hypervisor polls the host's boot-plan vsock port
/// (#632 P2) — both via [`crate::bootplan::fetch_metadata`], so the restore handling is
/// identical. MMDS polls at 50ms (a cheap local HTTP get); vsock polls slower because each
/// poll reopens the boot-plan connection and re-reads the whole plan document.
///
/// The restore EVENT is the vsock transport reset the device raises at resume
/// (surfaced by the output writer as `vsock_reset.reset_rx`): a snapshot freezes this
/// loop mid-`sleep`, so with a poll alone a restored clone waits out the frozen sleep's
/// remainder before even looking for its epoch. On a reset event the loop fetches
/// once, at once: the restore document is on the host's vsock listener before the guest
/// resumes ([`RestoreEpochSchedule`]). While the output
/// connection that would see the reset is established, the steady poll is only a
/// backstop ([`RestoreEpochSchedule::ARMED_POLL`]); while it is not (TTY VMs, a writer
/// that has dropped its connection, Cloud Hypervisor) the loop polls as it always did.
/// The writer drops its connection on the reset it reports, so a fetch that fails right
/// after a reset is followed by the steady poll (50 ms over MMDS, 250 ms over Cloud
/// Hypervisor's vsock) until the restore has reconnected it. The loop logs whether the
/// fetch a reset asked for succeeded.
pub async fn watch_restore_epoch(
    signals: crate::restore::RestoreSignals,
    transport: crate::bootplan::Transport,
) {
    let mut last_epoch: Option<String> = None;
    let mut restore_control = RestoreMetadataControl::new(transport);

    // Track the egress proxy generation at the last stable point.
    // Updated after each handle_clone_restore completes successfully.
    let mut egress_gen_at_last_stable: Option<u64> =
        signals.egress_gen_rx.as_ref().map(|rx| *rx.borrow());

    let mut schedule = RestoreEpochSchedule::new(transport, signals.vsock_reset.clone());
    if let Some(nudge) = signals.restore_nudge.clone() {
        schedule = schedule.with_restore_nudge(nudge);
    }

    loop {
        let wake = schedule.wait().await;
        let after_reset = matches!(
            wake,
            RestoreEpochWake::TransportReset | RestoreEpochWake::RestoreNudge
        );
        match wake {
            RestoreEpochWake::TransportReset => {
                eprintln!("[fc-agent] vsock transport reset observed; reading the restore document")
            }
            RestoreEpochWake::RestoreNudge => eprintln!(
                "[fc-agent] restore nudge received from the host; reading the restore document"
            ),
            _ => {}
        }

        let boundary_is_armed = crate::snapshot_network::boundary_is_armed();
        let metadata_transport = restore_control.select_transport(boundary_is_armed);
        let metadata = match crate::bootplan::fetch_metadata(metadata_transport).await {
            Ok(value) => {
                schedule.fetch_succeeded();
                if after_reset {
                    eprintln!(
                        "[fc-agent] restore document read after the transport reset \
                         (restore_epoch={:?})",
                        value.restore_epoch
                    );
                }
                value
            }
            Err(e) => {
                schedule.fetch_failed();
                if after_reset {
                    eprintln!(
                        "[fc-agent] the restore document fetch after the transport reset \
                         failed; the next is the {:?} poll: {:#}",
                        schedule.poll_interval, e
                    );
                }
                // Log the first few then every 200th failure to avoid spam while still
                // surfacing persistent errors after snapshot restore.
                static FAIL_COUNT: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let count = FAIL_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if count < 5 || count.is_multiple_of(200) {
                    eprintln!(
                        "[fc-agent] restore metadata fetch failed (count={} transport={:?} \
                         boundary_armed={} awaiting_mmds_epoch={:?}): {:#}",
                        count,
                        metadata_transport,
                        boundary_is_armed,
                        restore_control.awaiting_mmds_epoch,
                        e
                    );
                }
                continue;
            }
        };
        match restore_control.observe(
            metadata_transport,
            metadata.restore_epoch.as_deref(),
            last_epoch.as_deref(),
        ) {
            Ok(RestoreMetadataDisposition::Dispatch) => {}
            Ok(RestoreMetadataDisposition::IgnoreUntilMirror) => {
                eprintln!(
                    "[fc-agent] ignoring snapshot-old MMDS restore epoch while waiting for \
                     the host to mirror the authoritative vsock generation"
                );
                continue;
            }
            Err(error) => {
                eprintln!(
                    "[fc-agent] restore metadata rejected by control-generation gate: {error:#}"
                );
                continue;
            }
        }

        if let Some(ref current) = metadata.restore_epoch {
            match &last_epoch {
                None => {
                    eprintln!("[fc-agent] detected restore-epoch: {}", current,);
                    // Publish the handled generation in watcher state BEFORE the
                    // sequence publishes readiness: the host can request another
                    // snapshot as soon as readiness appears, and that snapshot must
                    // not capture an old `last_epoch` and mistake its existing
                    // listener for a new restore control generation.
                    last_epoch = Some(current.clone());
                    apply_restore_epoch(current, &signals, egress_gen_at_last_stable, &metadata)
                        .await;
                    // Update the stable generation only after the whole sequence
                    // succeeded.
                    egress_gen_at_last_stable =
                        signals.egress_gen_rx.as_ref().map(|rx| *rx.borrow());
                }
                Some(prev) if prev != current => {
                    eprintln!("[fc-agent] restore-epoch changed: {} -> {}", prev, current,);
                    // Publish the handled generation in watcher state BEFORE the
                    // sequence publishes readiness: the host can request another
                    // snapshot as soon as readiness appears, and that snapshot must
                    // not capture an old `last_epoch` and mistake its existing
                    // listener for a new restore control generation.
                    last_epoch = Some(current.clone());
                    apply_restore_epoch(current, &signals, egress_gen_at_last_stable, &metadata)
                        .await;
                    // Update the stable generation only after the whole sequence
                    // succeeded.
                    egress_gen_at_last_stable =
                        signals.egress_gen_rx.as_ref().map(|rx| *rx.borrow());
                }
                _ => {}
            }
        }
    }
}

/// Carry one restore generation through the whole guest-side sequence, in the
/// one order that is fail-CLOSED, and shut the clone down on any failure.
///
/// Both dispatch sites (first epoch seen, and epoch changed) run exactly this;
/// keeping one copy is what stops the ordering contract below from drifting
/// between them. Returns only on success — every failure path shuts the VM
/// down after marking the restore failed, so readiness is never published for a
/// generation that did not complete.
///
/// The order is load-bearing:
/// 1. `begin()` — the watcher owns this generation.
/// 2. `restore_flag` — makes `notify_cache_ready_and_wait` stop polling BEFORE
///    output reconnect changes vsock state under it.
/// 3. `handle_clone_restore` — rebind exec, reconnect egress.
/// 4. Host ACK BEFORE `succeed()`: `succeed()` releases the WarmStart gate in
///    `agent::run()` and starts the container, so an ACK that fails after it
///    has already let a workload touch shared volumes and external services on
///    a clone the host is about to reject — fail-OPEN inside the guest. Exec
///    does not go through `RestoreStatus`, so ACKing first costs nothing:
///    there is no container output to miss, because there is no container yet.
/// 5. `succeed()` — with the boundary acknowledged, the workload may start.
#[allow(clippy::too_many_arguments)]
async fn apply_restore_epoch(
    current: &str,
    signals: &crate::restore::RestoreSignals,
    egress_gen_at_last_stable: Option<u64>,
    metadata: &crate::types::LatestMetadata,
) {
    // 0. The boundary this guest was captured behind is this restore's from here to its
    //    publication: a snapshot one-shot the host runs meanwhile is refused, and the
    //    freeze watchdog leaves the container frozen (`snapshot_network::BoundaryMarks`).
    //    Without the mark a stray one-shot could open the gate, so a restore that cannot
    //    write it does not go on.
    if let Err(error) = crate::snapshot_network::begin_restore_boundary() {
        signals.restore_status.fail();
        eprintln!(
            "[fc-agent] FATAL: clone restore failed closed (epoch={}): {:#}; shutting down \
             clone",
            current, error
        );
        crate::system::shutdown_vm(1).await;
    }
    // From here this guest is a restored clone, and an agent restarted in it before the
    // container is launched cannot repeat the boot (`container::RESTORED_MARK`). Without the
    // mark such an agent would wait for a boot plan for as long as the VM ran.
    if let Err(error) = crate::container::mark_restored(
        std::path::Path::new(crate::container::RESTORED_MARK),
        current,
    ) {
        signals.restore_status.fail();
        eprintln!(
            "[fc-agent] FATAL: clone restore failed closed (epoch={}): {:#}; shutting down \
             clone",
            current, error
        );
        crate::system::shutdown_vm(1).await;
    }
    // A snapshot of a running VM was taken with the agent's console held quiet
    // (`--prepare-snapshot-network`), and this clone inherits that hold. Release it
    // first, so no line of this restore waits behind it. With a host that takes the
    // `agent` stream, the release opens the restore log window: this restore's progress
    // lines go to the host over the output connection once it has acknowledged, and to
    // the console if anything goes wrong (`console` module doc). With a host that does
    // not say it takes the stream, no window opens, and one the cache handshake opened
    // before this document was read ends here.
    crate::console::release_source_snapshot_hold(metadata.agent_log);
    // Test-only hold between the watcher's read of the restore document and the
    // restore sequence: a guest that stalls here, as one paging its memory in from a
    // cold file does, must still step its clock to the host's (issue 1375).
    failpoint::hit_async("restore.post_epoch_read").await;
    if let Err(error) = signals.restore_status.begin() {
        eprintln!(
            "[fc-agent] FATAL: cannot begin clone restore (epoch={}): {:#}; \
             shutting down clone",
            current, error
        );
        signals.restore_status.fail();
        crate::system::shutdown_vm(1).await;
    }
    signals
        .restore_flag
        .store(true, std::sync::atomic::Ordering::Release);
    // Before the workload's next allocation, so a clone never runs in the mode
    // its snapshot's source had when it asked for another.
    if let Some(mode) = metadata.transparent_hugepage.as_deref() {
        if let Err(error) = crate::thp::apply(mode) {
            signals.restore_status.fail();
            eprintln!(
                "[fc-agent] FATAL: clone restore failed closed (epoch={}): {:#}; \
                 shutting down clone",
                current, error
            );
            crate::system::shutdown_vm(1).await;
        }
    }
    let phases = match crate::restore::handle_clone_restore(
        signals,
        metadata,
        egress_gen_at_last_stable,
        current,
    )
    .await
    {
        Ok(phases) => phases,
        Err(error) => {
            signals.restore_status.fail();
            eprintln!(
                "[fc-agent] FATAL: clone restore failed closed (epoch={}): {:#}. \
                 Output/exec readiness will not be published; shutting down clone",
                current, error
            );
            crate::system::shutdown_vm(1).await
        }
    };
    // Published: the gate is open and the boundary is nobody's. Before the
    // acknowledgement, so a host that snapshots this clone the moment it is told the
    // restore is done is not refused.
    // A mark that cannot be removed fails the restore: acknowledged with it, the clone
    // would refuse every snapshot for the rest of its life.
    if let Err(error) = crate::snapshot_network::end_restore_boundary() {
        signals.restore_status.fail();
        eprintln!(
            "[fc-agent] FATAL: clone restore failed closed (epoch={}): {:#}; the clone would \
             refuse every snapshot; shutting down clone",
            current, error
        );
        crate::system::shutdown_vm(1).await;
    }
    if let Err(error) = crate::vsock::notify_restore_complete(current, &phases).await {
        signals.restore_status.fail();
        eprintln!(
            "[fc-agent] FATAL: restore-completion ACK failed closed \
             (epoch={} phase=notify-host): {:#}; host lifecycle/exec \
             readiness will not be published; shutting down clone",
            current, error
        );
        crate::system::shutdown_vm(1).await;
    }
    if let Err(error) = signals.restore_status.succeed() {
        signals.restore_status.fail();
        eprintln!(
            "[fc-agent] FATAL: cannot publish clone restore readiness \
             (epoch={}): {:#}; shutting down clone",
            current, error
        );
        crate::system::shutdown_vm(1).await;
    }
    // The host has the acknowledgement and the output reconnect is requested: the
    // restore's progress lines may go to the host on that connection.
    crate::console::restore_log_acknowledged();
    // 6. A container that was running when the snapshot was taken is running in the
    //    clone, and the clone's host process has not been told.
    crate::container::resend_container_started_after_restore().await;
}

#[derive(Debug, PartialEq, Eq)]
enum RestoreMetadataDisposition {
    Dispatch,
    IgnoreUntilMirror,
}

/// Selects one immutable restore generation across the vsock→MMDS handoff.
///
/// Firecracker's normal control plane is MMDS, but a current snapshot contains
/// eth0 down. The host therefore publishes the new restore epoch over vsock
/// before resume and mirrors that exact epoch into MMDS afterward. VCPUs can run
/// before the MMDS PUT, so the snapshot-old MMDS epoch must not be dispatched in
/// between. The latch is installed only for a *new* vsock epoch: a source VM
/// created by an earlier restore still has its old listener, and its snapshot
/// preparation must not capture a false pending handoff.
struct RestoreMetadataControl {
    preferred: crate::bootplan::Transport,
    awaiting_mmds_epoch: Option<String>,
}

impl RestoreMetadataControl {
    fn new(preferred: crate::bootplan::Transport) -> Self {
        Self {
            preferred,
            awaiting_mmds_epoch: None,
        }
    }

    /// An armed boundary means eth0 is still down, so MMDS is unreachable and
    /// the host's restore-only vsock listener is the only control plane. Once
    /// cleanup disarms the boundary, MMDS is reachable again; whether its
    /// contents may be *dispatched* is [`Self::observe`]'s decision, not this
    /// one.
    fn select_transport(&self, boundary_is_armed: bool) -> crate::bootplan::Transport {
        use crate::bootplan::Transport;
        match self.preferred {
            Transport::Vsock => Transport::Vsock,
            Transport::Mmds if boundary_is_armed => Transport::Vsock,
            Transport::Mmds => Transport::Mmds,
        }
    }

    fn observe(
        &mut self,
        selected: crate::bootplan::Transport,
        observed_epoch: Option<&str>,
        last_dispatched_epoch: Option<&str>,
    ) -> Result<RestoreMetadataDisposition> {
        use crate::bootplan::Transport;

        if self.preferred == Transport::Vsock {
            return Ok(RestoreMetadataDisposition::Dispatch);
        }

        if selected == Transport::Vsock {
            let epoch = observed_epoch
                .context("armed Firecracker restore metadata over vsock has no restore-epoch")?;
            if Some(epoch) != last_dispatched_epoch {
                self.awaiting_mmds_epoch = Some(epoch.to_string());
            } else {
                // This is the source VM preparing another snapshot while its
                // existing restore listener still serves the already-handled
                // epoch. Never capture a pending old MMDS handoff in the new
                // snapshot; its clone's listener will provide a new epoch.
                self.awaiting_mmds_epoch = None;
            }
            return Ok(RestoreMetadataDisposition::Dispatch);
        }

        if let Some(expected) = self.awaiting_mmds_epoch.as_deref() {
            if observed_epoch == Some(expected) {
                self.awaiting_mmds_epoch = None;
                return Ok(RestoreMetadataDisposition::Dispatch);
            }
            return Ok(RestoreMetadataDisposition::IgnoreUntilMirror);
        }

        Ok(RestoreMetadataDisposition::Dispatch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootplan::Transport;
    use std::future::{poll_fn, Future};
    use std::pin::Pin;
    use std::task::Poll;

    /// A stand-in for Firecracker's MMDS on loopback: answers the token PUT with `TOKEN`
    /// and a GET carrying that token with `body`, one request per connection, and records
    /// each request head it read.
    async fn fake_mmds(
        body: &'static str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const TOKEN: &str = "test-token";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let heads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = heads.clone();
        tokio::spawn(async move {
            loop {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if conn.read(&mut byte).await.unwrap() == 0 {
                        break;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
                let answer = if head.starts_with("put /latest/api/token ") {
                    TOKEN
                } else if head.contains(&format!("x-metadata-token: {TOKEN}\r\n")) {
                    body
                } else {
                    "no token"
                };
                seen.lock().unwrap().push(head);
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{answer}",
                    answer.len()
                );
                conn.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (addr, heads)
    }

    /// fc-agent's MMDS reads complete in every build of it, including one cargo
    /// invocation that also builds fcvm (`make test-unit`), where feature unification
    /// gives reqwest `rustls-no-provider` and a reqwest client could not be built.
    #[tokio::test]
    async fn the_mmds_reads_complete_in_a_build_shared_with_fcvm() {
        let (plan_addr, heads) = fake_mmds(r#"{"image":"docker.io/library/alpine:latest"}"#).await;
        let plan = fetch_plan_from(&format!("http://{plan_addr}"), true, &mut |_| {})
            .await
            .expect("the plan");
        assert_eq!(plan.image, "docker.io/library/alpine:latest");

        let (addr, _) = fake_mmds(r#"{"host-time-ns":"1","restore-epoch":"7"}"#).await;
        let metadata = fetch_latest_metadata_at(&format!("http://{addr}"))
            .await
            .expect("the metadata");
        assert_eq!(metadata.host_time_ns, "1");
        assert_eq!(metadata.restore_epoch.as_deref(), Some("7"));

        let heads = heads.lock().unwrap();
        assert_eq!(heads.len(), 2, "one token PUT and one plan GET: {heads:?}");
        assert!(heads[0].contains("x-metadata-token-ttl-seconds: 21600\r\n"));
        assert!(heads[1].starts_with("get /latest/container-plan "));
        assert!(heads[1].contains("accept: application/json\r\n"));
        assert!(heads[1].contains(&format!("host: {plan_addr}\r\n")));
    }

    /// A reset watch whose writer is running but never connected. The armed sender is
    /// leaked so it stays open for the test: a closed one would wake the schedule.
    fn unarmed(reset_rx: tokio::sync::watch::Receiver<u64>) -> crate::output::ResetWatch {
        let (armed_tx, armed_rx) = tokio::sync::watch::channel(false);
        std::mem::forget(armed_tx);
        crate::output::ResetWatch { reset_rx, armed_rx }
    }

    #[tokio::test(start_paused = true)]
    async fn an_established_output_connection_replaces_the_50ms_mmds_poll() {
        let (reset_tx, reset_rx) = tokio::sync::watch::channel(0u64);
        let (armed_tx, armed_rx) = tokio::sync::watch::channel(true);
        let mut schedule = RestoreEpochSchedule::new(
            crate::bootplan::Transport::Mmds,
            crate::output::ResetWatch { reset_rx, armed_rx },
        );

        // Armed: no fetch for a whole second, where the old schedule fetched 20 times.
        let mut wait = Box::pin(schedule.wait());
        assert_pending_once(wait.as_mut()).await;
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_pending_once(wait.as_mut()).await;

        // A restore's transport reset still wakes it at once.
        reset_tx.send(1).unwrap();
        assert_eq!(wait.await, RestoreEpochWake::TransportReset);

        // The writer dropping its connection wakes it too, and from then the 50 ms poll
        // is back: nothing would report the next reset.
        let mut wait = Box::pin(schedule.wait());
        assert_pending_once(wait.as_mut()).await;
        armed_tx.send(false).unwrap();
        assert_eq!(wait.await, RestoreEpochWake::ArmedChanged);
        let before = tokio::time::Instant::now();
        let mut wait = Box::pin(schedule.wait());
        assert_pending_once(wait.as_mut()).await;
        tokio::time::advance(Duration::from_millis(50)).await;
        assert_eq!(wait.await, RestoreEpochWake::PollInterval);
        assert_eq!(
            tokio::time::Instant::now() - before,
            Duration::from_millis(50)
        );
    }

    /// A transport reset is one wakeup. The watcher that takes it after its restore was
    /// already dispatched (the poll or the connection edge woke it first), and the one on
    /// a resumed snapshot source, have no epoch to find, and each used to fetch every 2 ms
    /// for the next second.
    ///
    /// RED BEFORE THE FIX: the wait after the reset returned PollInterval 2 ms later.
    #[tokio::test(start_paused = true)]
    async fn a_transport_reset_is_one_fetch_and_no_fast_poll() {
        for transport in [
            crate::bootplan::Transport::Mmds,
            crate::bootplan::Transport::Vsock,
        ] {
            let steady = match transport {
                crate::bootplan::Transport::Mmds => Duration::from_millis(50),
                crate::bootplan::Transport::Vsock => Duration::from_millis(250),
            };
            let (reset_tx, reset_rx) = tokio::sync::watch::channel(0u64);
            let mut schedule = RestoreEpochSchedule::new(transport, unarmed(reset_rx));
            reset_tx.send(1).unwrap();
            assert_eq!(schedule.wait().await, RestoreEpochWake::TransportReset);

            let before = tokio::time::Instant::now();
            let mut wait = Box::pin(schedule.wait());
            assert_pending_once(wait.as_mut()).await;
            tokio::time::advance(steady - Duration::from_millis(1)).await;
            assert_pending_once(wait.as_mut()).await;
            tokio::time::advance(Duration::from_millis(1)).await;
            assert_eq!(wait.await, RestoreEpochWake::PollInterval);
            assert_eq!(tokio::time::Instant::now() - before, steady);
        }
    }

    /// With the output connection established, a reset leaves the 10 s backstop in place.
    #[tokio::test(start_paused = true)]
    async fn a_transport_reset_leaves_the_armed_backstop() {
        let (reset_tx, reset_rx) = tokio::sync::watch::channel(0u64);
        let (_armed_tx, armed_rx) = tokio::sync::watch::channel(true);
        let mut schedule = RestoreEpochSchedule::new(
            crate::bootplan::Transport::Mmds,
            crate::output::ResetWatch { reset_rx, armed_rx },
        );
        reset_tx.send(1).unwrap();
        assert_eq!(schedule.wait().await, RestoreEpochWake::TransportReset);

        let mut wait = Box::pin(schedule.wait());
        assert_pending_once(wait.as_mut()).await;
        tokio::time::advance(RestoreEpochSchedule::ARMED_POLL - Duration::from_millis(1)).await;
        assert_pending_once(wait.as_mut()).await;
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(wait.await, RestoreEpochWake::PollInterval);
    }

    #[tokio::test(start_paused = true)]
    async fn cloud_hypervisor_keeps_its_poll_with_the_output_connected() {
        let (_reset_tx, reset_rx) = tokio::sync::watch::channel(0u64);
        let (_armed_tx, armed_rx) = tokio::sync::watch::channel(true);
        let mut schedule = RestoreEpochSchedule::new(
            crate::bootplan::Transport::Vsock,
            crate::output::ResetWatch { reset_rx, armed_rx },
        );
        let before = tokio::time::Instant::now();
        assert_eq!(schedule.wait().await, RestoreEpochWake::PollInterval);
        assert_eq!(
            tokio::time::Instant::now() - before,
            Duration::from_millis(250)
        );
    }

    /// On Cloud Hypervisor the host connects to the agent's restore-nudge port right after it
    /// resumes a clone, and that connection is the restore event: the watcher fetches at once
    /// instead of at the end of the 250 ms sleep the snapshot froze.
    ///
    /// RED BEFORE THE FIX: the wait returned PollInterval 250 ms after the nudge.
    #[tokio::test(start_paused = true)]
    async fn a_restore_nudge_wakes_the_cloud_hypervisor_watcher_at_once() {
        let (_reset_tx, reset_rx) = tokio::sync::watch::channel(0u64);
        let (nudge_tx, nudge_rx) = tokio::sync::watch::channel(0u64);
        let mut schedule = RestoreEpochSchedule::new(Transport::Vsock, unarmed(reset_rx))
            .with_restore_nudge(nudge_rx);

        let before = tokio::time::Instant::now();
        let mut wait = Box::pin(schedule.wait());
        assert_pending_once(wait.as_mut()).await;
        nudge_tx.send(1).unwrap();
        assert_eq!(wait.await, RestoreEpochWake::RestoreNudge);
        assert_eq!(tokio::time::Instant::now() - before, Duration::ZERO);
    }

    /// A nudge published before the watcher parks (it was fetching or applying a restore)
    /// is not lost.
    #[tokio::test(start_paused = true)]
    async fn a_restore_nudge_published_before_the_wait_is_not_lost() {
        let (_reset_tx, reset_rx) = tokio::sync::watch::channel(0u64);
        let (nudge_tx, nudge_rx) = tokio::sync::watch::channel(0u64);
        let mut schedule = RestoreEpochSchedule::new(Transport::Vsock, unarmed(reset_rx))
            .with_restore_nudge(nudge_rx);
        nudge_tx.send(1).unwrap();
        assert_eq!(schedule.wait().await, RestoreEpochWake::RestoreNudge);
    }

    /// With the nudge port bound, the idle poll is only a backstop: an idle clone makes no
    /// 250 ms fetches, and the backstop is the Firecracker one.
    #[tokio::test(start_paused = true)]
    async fn with_the_nudge_port_bound_an_idle_guest_does_not_poll_every_250ms() {
        let (_reset_tx, reset_rx) = tokio::sync::watch::channel(0u64);
        let (_nudge_tx, nudge_rx) = tokio::sync::watch::channel(0u64);
        let mut schedule = RestoreEpochSchedule::new(Transport::Vsock, unarmed(reset_rx))
            .with_restore_nudge(nudge_rx);
        let mut wait = Box::pin(schedule.wait());
        assert_pending_once(wait.as_mut()).await;
        tokio::time::advance(RestoreEpochSchedule::ARMED_POLL - Duration::from_millis(1)).await;
        assert_pending_once(wait.as_mut()).await;
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(wait.await, RestoreEpochWake::PollInterval);
    }

    /// A fetch that failed after a wake is retried at the steady poll, not at the backstop.
    #[tokio::test(start_paused = true)]
    async fn a_failed_fetch_is_retried_at_the_steady_poll_not_the_backstop() {
        let (_reset_tx, reset_rx) = tokio::sync::watch::channel(0u64);
        let (_nudge_tx, nudge_rx) = tokio::sync::watch::channel(0u64);
        let mut schedule = RestoreEpochSchedule::new(Transport::Vsock, unarmed(reset_rx))
            .with_restore_nudge(nudge_rx);
        schedule.fetch_failed();
        let before = tokio::time::Instant::now();
        assert_eq!(schedule.wait().await, RestoreEpochWake::PollInterval);
        assert_eq!(
            tokio::time::Instant::now() - before,
            Duration::from_millis(250)
        );
        schedule.fetch_succeeded();
        let mut wait = Box::pin(schedule.wait());
        assert_pending_once(wait.as_mut()).await;
        tokio::time::advance(Duration::from_millis(250)).await;
        assert_pending_once(wait.as_mut()).await;
    }

    async fn assert_pending_once<F>(mut future: Pin<&mut F>)
    where
        F: Future,
    {
        poll_fn(|cx| match future.as_mut().poll(cx) {
            Poll::Pending => Poll::Ready(()),
            Poll::Ready(_) => panic!("future completed before its signal"),
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn transport_reset_generation_published_before_park_wakes_immediately() {
        let (reset_tx, reset_rx) = tokio::sync::watch::channel(0u64);
        let mut schedule =
            RestoreEpochSchedule::new(crate::bootplan::Transport::Mmds, unarmed(reset_rx));

        // Publish before `wait()` creates its `changed()` future. A one-shot
        // notification would lose this edge; the retained watch generation must
        // make the subsequent wait immediately ready.
        reset_tx.send(1).expect("reset receiver remains alive");
        let before = tokio::time::Instant::now();

        assert_eq!(schedule.wait().await, RestoreEpochWake::TransportReset);
        assert_eq!(
            tokio::time::Instant::now(),
            before,
            "fallback clock advanced"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn closed_reset_sender_is_disarmed_instead_of_spinning() {
        let (reset_tx, reset_rx) = tokio::sync::watch::channel(0u64);
        let mut schedule =
            RestoreEpochSchedule::new(crate::bootplan::Transport::Mmds, unarmed(reset_rx));
        drop(reset_tx);

        assert_eq!(schedule.wait().await, RestoreEpochWake::ResetSenderClosed);

        // `changed()` on a closed channel remains immediately ready forever.
        // The second wait must use only the 50ms fallback, proving the closed
        // arm was permanently removed from the select.
        let mut next = Box::pin(schedule.wait());
        assert_pending_once(next.as_mut()).await;
        tokio::time::advance(Duration::from_millis(49)).await;
        assert_pending_once(next.as_mut()).await;
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(next.await, RestoreEpochWake::PollInterval);
    }

    #[tokio::test(start_paused = true)]
    async fn missing_transport_reset_uses_periodic_fallback() {
        let (_reset_tx, reset_rx) = tokio::sync::watch::channel(0u64);
        let mut schedule =
            RestoreEpochSchedule::new(crate::bootplan::Transport::Mmds, unarmed(reset_rx));
        let before = tokio::time::Instant::now();

        let mut wait = Box::pin(schedule.wait());
        assert_pending_once(wait.as_mut()).await;
        tokio::time::advance(Duration::from_millis(49)).await;
        assert_pending_once(wait.as_mut()).await;
        tokio::time::advance(Duration::from_millis(1)).await;

        assert_eq!(wait.await, RestoreEpochWake::PollInterval);
        assert_eq!(
            tokio::time::Instant::now() - before,
            Duration::from_millis(50)
        );
    }

    #[test]
    fn firecracker_restore_latches_vsock_epoch_until_exact_mmds_mirror() {
        let mut control = RestoreMetadataControl::new(Transport::Mmds);

        assert_eq!(control.select_transport(true), Transport::Vsock);
        assert_eq!(
            control
                .observe(Transport::Vsock, Some("epoch-a"), None)
                .unwrap(),
            RestoreMetadataDisposition::Dispatch
        );

        // Cleanup has removed the boundary manifest, but the host has not yet
        // run after resume to replace snapshot-old MMDS epoch-b.
        assert_eq!(control.select_transport(false), Transport::Mmds);
        assert_eq!(
            control
                .observe(Transport::Mmds, Some("epoch-b"), Some("epoch-a"))
                .unwrap(),
            RestoreMetadataDisposition::IgnoreUntilMirror
        );

        // Only the exact mirror acknowledges the handoff. A genuinely later
        // MMDS generation can then be dispatched normally.
        assert_eq!(
            control
                .observe(Transport::Mmds, Some("epoch-a"), Some("epoch-a"))
                .unwrap(),
            RestoreMetadataDisposition::Dispatch
        );
        assert_eq!(control.select_transport(false), Transport::Mmds);
        assert_eq!(
            control
                .observe(Transport::Mmds, Some("epoch-c"), Some("epoch-a"))
                .unwrap(),
            RestoreMetadataDisposition::Dispatch
        );
    }

    #[test]
    fn later_armed_restore_replaces_a_captured_pending_handoff() {
        let mut control = RestoreMetadataControl::new(Transport::Mmds);
        control.awaiting_mmds_epoch = Some("epoch-a".to_string());

        assert_eq!(
            control.select_transport(true),
            Transport::Vsock,
            "an armed restore must supersede an MMDS handoff captured in memory"
        );
        assert_eq!(
            control
                .observe(Transport::Vsock, Some("epoch-c"), Some("epoch-a"))
                .unwrap(),
            RestoreMetadataDisposition::Dispatch
        );
        assert_eq!(control.awaiting_mmds_epoch.as_deref(), Some("epoch-c"));
    }

    /// An MMDS that issues a token and answers every plan request with `status` and
    /// `body`. Returns its address as a base URL. Its listener lives on a thread for the
    /// rest of the test process.
    fn mmds_answering_the_plan_with(status: &'static str, body: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(1) => request.push(byte[0]),
                        _ => break,
                    }
                }
                let (status, body) = if request.starts_with(b"PUT /latest/api/token") {
                    ("200 OK", "a-token")
                } else {
                    (status, body)
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        base
    }

    /// A plan endpoint that answers 503 with a body that is not JSON is retried every
    /// 500 ms. The first attempt says everything it saw. Before the attempts after it were
    /// quiet, each of them printed eleven lines, the body twice among them, and in a
    /// nested guest every one of those bytes is 2 ms of CPU 0 (#2250).
    ///
    /// RED BEFORE EVERY LINE WENT THROUGH `AttemptLines`: five retries added 55 lines.
    #[tokio::test]
    async fn a_plan_endpoint_that_keeps_failing_is_printed_once() {
        const BODY: &str = "the plan is not here yet, and this is not JSON";
        let mmds = mmds_answering_the_plan_with("503 Service Unavailable", BODY);
        let mut console: Vec<String> = Vec::new();
        let mut retries = crate::bootplan::RetryLog::default();
        let mut after_first = 0;
        for attempt in 0..6u64 {
            let verbose = retries.verbose();
            let error = {
                let mut say = |line: &str| console.push(line.to_string());
                fetch_plan_from(&mmds, verbose, &mut say)
                    .await
                    .expect_err("a 503 that is not JSON is no plan")
            };
            assert!(
                format!("{error:#}").contains("parsing the plan (HTTP 503)"),
                "the error does not say which step failed: {error:#}"
            );
            console.extend(retries.failed(
                &format!("{error:#}"),
                &format!("{error:?}"),
                Duration::from_millis(attempt * 500),
            ));
            if attempt == 0 {
                after_first = console.len();
            }
        }
        let first = &console[..after_first];
        assert!(
            first
                .iter()
                .any(|line| line.contains("plan response status: 503"))
                && first.iter().any(|line| line.contains(BODY)),
            "the first attempt did not say what the endpoint answered: {first:?}"
        );
        assert_eq!(
            console[after_first..],
            [] as [String; 0],
            "five retries inside the retry log's ten seconds printed again"
        );
    }

    /// A quiet attempt holds its lines and says them all when it succeeds: the plan's
    /// body is printed once whichever attempt gets it.
    #[test]
    fn a_quiet_attempt_says_its_lines_only_if_it_succeeds() {
        let mut said: Vec<String> = Vec::new();
        {
            let mut say = |line: &str| said.push(line.to_string());
            let mut lines = AttemptLines {
                verbose: false,
                held: Vec::new(),
                say: &mut say,
            };
            lines.say("requesting".to_string());
            lines.say("the plan's body".to_string());
            assert_eq!(lines.held.len(), 2);
            lines.release();
        }
        assert_eq!(said, ["requesting", "the plan's body"]);

        let mut said: Vec<String> = Vec::new();
        {
            let mut say = |line: &str| said.push(line.to_string());
            let mut lines = AttemptLines {
                verbose: true,
                held: Vec::new(),
                say: &mut say,
            };
            lines.say("at once".to_string());
            assert!(lines.held.is_empty());
        }
        assert_eq!(said, ["at once"]);
    }

    #[test]
    fn source_snapshot_does_not_latch_its_existing_restore_listener() {
        let mut control = RestoreMetadataControl::new(Transport::Mmds);
        control.awaiting_mmds_epoch = Some("epoch-a".to_string());
        assert_eq!(
            control
                .observe(Transport::Vsock, Some("epoch-a"), Some("epoch-a"))
                .unwrap(),
            RestoreMetadataDisposition::Dispatch
        );
        assert_eq!(control.awaiting_mmds_epoch, None);
    }
}
