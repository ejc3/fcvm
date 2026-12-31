//! The lease of the state object (`--lease`): which of several coordinators may act.
//!
//! The lease is a field of the state object itself (`"lease"`, beside the state's own), so every
//! state write renews it and taking it is a conditional write (`If-Match`) that makes every
//! later write of the coordinator it was taken from fail. A coordinator that finds the object
//! held is a standby: it reads the object once a second, answers DNS from that copy, passes HTTP
//! connections on to the holder, and has constructed nothing that acts.
//!
//! Taking the lease fences the state, not EC2, so the holder also stops by its own clock. The
//! object says nothing about time; each side measures durations on its own monotonic clock:
//!
//! ```text
//! holder   0 the last stored write is sent    10 no new request    40 the process has ended
//! standby  0 or later: that write is read                               45 or later: takes it
//! ```
//!
//! A request ends within 30 s, so one that began before 10 is over by 40. The 5 s from 40 to 45
//! are the allowance for clocks that run at different rates and for a late timer. A holder told
//! to stop (SIGTERM) ends everything it started and then writes `released`, which a standby
//! takes at its next read.
//!
//! docs/fleet/ARCHITECTURE.md, "Two coordinators and the lease", has the whole sequence.

use super::store::{LostWrite, S3Object};
use anyhow::{bail, Result};
use fleet_core::State;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{oneshot, watch};

/// How often a standby reads the object.
pub const POLL: Duration = Duration::from_secs(1);
/// The longest one write of the object may take under a lease before it is tried again.
pub const WRITE_LIMIT: Duration = Duration::from_secs(5);
/// Logged (as `marker`) when the holder ends itself because no write was stored for
/// [`Timing::exit`].
pub const LAPSED_MARKER: &str = "FLEET_LEASE_LAPSED";

/// The durations the lease rests on, each measured on the clock of the one who waits.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// The holder writes again this long after its last stored write was sent.
    pub renew: Duration,
    /// The holder begins no request once its last stored write was sent this long ago.
    pub act: Duration,
    /// The longest a request may last once begun.
    pub request: Duration,
    /// The holder's process ends once its last stored write was sent this long ago.
    pub exit: Duration,
    /// A standby takes an object it has seen unchanged for this long.
    pub lapse: Duration,
}

pub const TIMING: Timing = Timing {
    renew: Duration::from_secs(5),
    act: Duration::from_secs(10),
    request: Duration::from_secs(30),
    exit: Duration::from_secs(40),
    lapse: Duration::from_secs(45),
};

impl Timing {
    /// Whether the holder may begin a request at `now`, its last stored write sent at `sent`.
    pub fn may_begin(&self, now: Duration, sent: Duration) -> bool {
        now < sent + self.act
    }
    /// Whether the holder's process must have ended.
    pub fn must_exit(&self, now: Duration, sent: Duration) -> bool {
        now >= sent + self.exit
    }
}

/// Who holds the state object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    /// The holder: a random id each process makes.
    pub holder: String,
    /// One more each time another coordinator takes it.
    pub term: u64,
    /// One more at every write, so that a write that only renews changes the object.
    pub beat: u64,
    /// The holder has ended everything it started: take it at once.
    pub released: bool,
    /// Where the holder serves HTTP, for a standby's connections.
    #[serde(default)]
    pub address: Option<SocketAddr>,
}

/// `state` (a serialized [`State`], a JSON object with no `lease`) with `lease` in it. A release
/// that knows no lease reads the same object and ignores the field.
pub fn with_lease(state: &[u8], lease: &Lease) -> Vec<u8> {
    let body = state
        .strip_suffix(b"}")
        .filter(|b| b.len() > 1)
        .expect("a state serializes to an object with fields");
    let mut out = body.to_vec();
    out.extend_from_slice(b",\"lease\":");
    serde_json::to_writer(&mut out, lease).expect("a lease serializes");
    out.push(b'}');
    out
}

/// What a read of the object found of its lease.
#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    /// No object.
    Nothing,
    /// An object a coordinator without a lease wrote.
    NoLease,
    Lease(Lease),
    /// Not JSON: whoever holds it is not known.
    Unreadable,
}

impl Found {
    pub fn of(bytes: &[u8]) -> Found {
        #[derive(Deserialize)]
        struct Envelope {
            #[serde(default)]
            lease: Option<Lease>,
        }
        match serde_json::from_slice::<Envelope>(bytes) {
            Ok(Envelope { lease: Some(l) }) => Found::Lease(l),
            Ok(_) => Found::NoLease,
            Err(_) => Found::Unreadable,
        }
    }
}

/// What a coordinator that does not hold the object does after a read of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    /// Take it with this term, by a write conditional on the object that was read.
    Take(u64),
    Wait,
    /// Its writer has no lease, so nothing tells whether that writer still runs.
    Refuse,
}

/// The rule a coordinator without the lease follows.
#[derive(Debug, Clone)]
pub struct Watch {
    /// Its own id.
    pub me: String,
    /// Take an object with no lease (`--lease hold`).
    pub adopt: bool,
    pub lapse: Duration,
    /// The object last read, by its ETag, and when it was first read so.
    pub since: Option<(String, Duration)>,
}

impl Watch {
    /// The step after a read answered at `now` (this process's monotonic clock).
    pub fn step(&mut self, etag: Option<&str>, found: &Found, now: Duration) -> Step {
        let term = match found {
            Found::Nothing => return Step::Take(1),
            Found::NoLease if self.adopt => return Step::Take(1),
            Found::NoLease => return Step::Refuse,
            // Its own write, whose answer was lost.
            Found::Lease(l) if l.holder == self.me => return Step::Take(l.term),
            Found::Lease(l) if l.released => return Step::Take(l.term + 1),
            Found::Lease(l) => l.term + 1,
            Found::Unreadable => 1,
        };
        let etag = etag.unwrap_or_default();
        match &self.since {
            Some((seen, at)) if seen == etag => {
                if now.saturating_sub(*at) >= self.lapse {
                    return Step::Take(term);
                }
            }
            _ => self.since = Some((etag.to_string(), now)),
        }
        Step::Wait
    }
}

pub type Clock = Arc<dyn Fn() -> Duration + Send + Sync>;

/// Time since boot, suspend included.
pub fn boot_clock() -> Clock {
    Arc::new(|| Duration::from_nanos(crate::sweep::boottime_ns()))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Gate {
    Open,
    /// Handing over: only the handover's own requests ([`Fence::handing_over`]).
    Handover,
    /// Another coordinator holds the object.
    Closed,
}

struct Inner {
    /// When the last stored write was sent; `None` before the lease is taken.
    sent: Option<Duration>,
    gate: Gate,
    running: usize,
}

tokio::task_local! {
    static HANDING_OVER: ();
}

/// The one gate every AWS and Cloudflare request of a coordinator passes ([`pass`]). A request
/// begins only while the lease holds: before it is taken, and while no write has been stored for
/// [`Timing::act`], it waits; once the coordinator hands over or has lost the object it fails.
pub struct Fence {
    clock: Clock,
    timing: Timing,
    inner: Mutex<Inner>,
    changed: watch::Sender<()>,
}

/// One request let through; dropped when it has ended.
pub struct Permit(Option<Arc<Fence>>);

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(f) = &self.0 {
            f.inner.lock().unwrap().running -= 1;
            f.changed.send_replace(());
        }
    }
}

impl Fence {
    pub fn new(clock: Clock, timing: Timing) -> Arc<Fence> {
        Arc::new(Fence {
            clock,
            timing,
            inner: Mutex::new(Inner {
                sent: None,
                gate: Gate::Open,
                running: 0,
            }),
            changed: watch::channel(()).0,
        })
    }

    pub fn now(&self) -> Duration {
        (self.clock)()
    }

    pub async fn pass(self: &Arc<Self>) -> Result<Permit> {
        let mut changed = self.changed.subscribe();
        loop {
            {
                let mut i = self.inner.lock().unwrap();
                match i.gate {
                    Gate::Closed => bail!("another coordinator holds the state object"),
                    Gate::Handover if HANDING_OVER.try_with(|_| ()).is_err() => {
                        bail!("this coordinator is handing over: no new request")
                    }
                    _ => {}
                }
                if i.sent
                    .is_some_and(|s| self.timing.may_begin((self.clock)(), s))
                {
                    i.running += 1;
                    return Ok(Permit(Some(self.clone())));
                }
            }
            // `self` holds the sender, so this ends only with a change.
            let _ = changed.changed().await;
        }
    }

    /// A write sent at `sent` was stored.
    pub fn stored(&self, sent: Duration) {
        let mut i = self.inner.lock().unwrap();
        i.sent = i.sent.max(Some(sent));
        drop(i);
        self.changed.send_replace(());
    }

    fn renewal_due(&self) -> bool {
        let sent = self.inner.lock().unwrap().sent;
        sent.is_some_and(|s| self.now() >= s + self.timing.renew)
    }

    fn must_exit(&self) -> bool {
        let sent = self.inner.lock().unwrap().sent;
        sent.is_some_and(|s| self.timing.must_exit(self.now(), s))
    }

    fn shut(&self, gate: Gate) {
        let mut i = self.inner.lock().unwrap();
        if i.gate != Gate::Closed {
            i.gate = gate;
        }
        drop(i);
        self.changed.send_replace(());
    }

    /// Let no new request begin but those of [`Fence::handing_over`].
    pub fn hand_over(&self) {
        self.shut(Gate::Handover);
    }

    /// Another coordinator holds the object: let nothing begin.
    pub fn close(&self) {
        self.shut(Gate::Closed);
    }

    /// Resolves when no request let through is running.
    pub async fn drained(&self) {
        let mut changed = self.changed.subscribe();
        while self.inner.lock().unwrap().running > 0 {
            let _ = changed.changed().await;
        }
    }

    /// Run the handover's own requests, which pass after [`Fence::hand_over`].
    pub async fn handing_over<F: std::future::Future>(&self, f: F) -> F::Output {
        HANDING_OVER.scope((), f).await
    }
}

/// This process's fence, with `--lease`. A process is one coordinator.
static FENCE: OnceLock<Arc<Fence>> = OnceLock::new();

/// Make `fence` the gate of this process's requests.
pub fn install(fence: &Arc<Fence>) -> Result<()> {
    if FENCE.set(fence.clone()).is_err() {
        bail!("this process has a lease fence already");
    }
    Ok(())
}

/// Pass this process's gate; without `--lease` there is none and this is no wait at all.
pub async fn pass() -> Result<Permit> {
    match FENCE.get() {
        Some(f) => f.pass().await,
        None => Ok(Permit(None)),
    }
}

/// End the process, from a thread of its own, once no write has been stored for
/// [`Timing::exit`]: a stalled runtime does not keep it alive, and its children (the push, the
/// aggregators) die with it.
pub fn exit_when_lapsed(fence: Arc<Fence>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(250));
        if fence.must_exit() {
            tracing::error!(
                marker = LAPSED_MARKER,
                "no write of the state object was stored in {} s: ending before another coordinator may take it",
                fence.timing.exit.as_secs()
            );
            // SAFETY: ends the process; no destructor or exit handler may delay it.
            unsafe { libc::_exit(1) }
        }
    });
}

/// The holder's side of the lease, shared by the writer and the handover.
pub struct Keeper {
    pub fence: Arc<Fence>,
    lease: Mutex<Lease>,
    releasing: AtomicBool,
    released: AtomicBool,
}

/// Asks the writer to write the newest state again; the sender is told whether it is stored.
pub type Renewal = Option<oneshot::Sender<bool>>;

impl Keeper {
    pub fn new(fence: Arc<Fence>, address: Option<SocketAddr>) -> Arc<Keeper> {
        Arc::new(Keeper {
            fence,
            lease: Mutex::new(Lease {
                holder: uuid::Uuid::new_v4().simple().to_string(),
                term: 0,
                beat: 0,
                released: false,
                address,
            }),
            releasing: AtomicBool::new(false),
            released: AtomicBool::new(false),
        })
    }

    pub fn lease(&self) -> Lease {
        self.lease.lock().unwrap().clone()
    }

    /// Write `state` with the lease in it. Nothing is written after a stored `released`: the
    /// object is another coordinator's to take from then on.
    pub async fn write(&self, obj: &S3Object, state: &[u8]) -> Result<()> {
        if self.released.load(Ordering::SeqCst) {
            return Ok(());
        }
        let releasing = self.releasing.load(Ordering::SeqCst);
        let body = {
            let mut l = self.lease.lock().unwrap();
            l.beat += 1;
            l.released = releasing;
            with_lease(state, &l)
        };
        // From before the request, so the time it is stored at is never earlier.
        let sent = self.fence.now();
        match tokio::time::timeout(WRITE_LIMIT, obj.put(&body)).await {
            Ok(Ok(())) => {
                self.fence.stored(sent);
                self.released.store(releasing, Ordering::SeqCst);
                Ok(())
            }
            Ok(Err(e)) => {
                if e.downcast_ref::<LostWrite>().is_some() {
                    self.fence.close();
                }
                Err(e)
            }
            Err(_) => bail!(
                "a write of the state object got no answer in {} s",
                WRITE_LIMIT.as_secs()
            ),
        }
    }

    /// Ask `renewals` for a write whenever [`Timing::renew`] has passed since the last one.
    pub async fn renew(self: Arc<Self>, renewals: tokio::sync::mpsc::Sender<Renewal>) {
        let mut every = tokio::time::interval(Duration::from_secs(1));
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            if self.releasing.load(Ordering::SeqCst) {
                return;
            }
            // A full channel holds a renewal the writer has yet to come to.
            if self.fence.renewal_due()
                && matches!(
                    renewals.try_send(None),
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
                )
            {
                return;
            }
        }
    }

    /// Write `released`, the last thing this coordinator does; whether it is stored.
    pub async fn release(&self, renewals: &tokio::sync::mpsc::Sender<Renewal>) -> bool {
        self.releasing.store(true, Ordering::SeqCst);
        let (tx, done) = oneshot::channel();
        renewals.send(Some(tx)).await.is_ok() && done.await.unwrap_or(false)
    }
}

/// One read of the object by a coordinator that does not hold it.
#[derive(Debug, Clone)]
pub struct Read {
    pub etag: Option<String>,
    pub found: Found,
    /// The state, when the object holds one this release reads.
    pub state: Option<Arc<State>>,
}

/// Read the object until `watch` says to take it, then load it, with what is loaded being the
/// object the decision was made on. `on_read` sees every read.
async fn until_free(
    obj: &S3Object,
    watch: &mut Watch,
    clock: &Clock,
    mut last: Read,
    on_read: &mut (dyn FnMut(&Read) + Send),
) -> Result<(Option<State>, u64)> {
    loop {
        on_read(&last);
        match watch.step(last.etag.as_deref(), &last.found, clock()) {
            Step::Refuse => bail!(
                "the state object has no lease: a coordinator without --lease may still be running on it, and nothing would tell. Run one coordinator with --lease hold first, with no other task beside it"
            ),
            Step::Take(term) => {
                let state = obj.load().await?;
                if obj.etag() == last.etag {
                    return Ok((state, term));
                }
            }
            Step::Wait => tokio::time::sleep(POLL).await,
        }
        loop {
            match obj.read(Some(&last)).await {
                Ok(r) => {
                    last = r;
                    break;
                }
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "the state object could not be read; waiting");
                    tokio::time::sleep(POLL).await;
                }
            }
        }
    }
}

/// Wait until the object may be taken and take it: the state it holds (`None`: there was no
/// object), and that state's bytes as written with the lease. Until this returns, this
/// coordinator has written nothing.
pub async fn acquire(
    obj: &S3Object,
    keeper: &Keeper,
    adopt: bool,
    first: Read,
    fresh: &State,
    on_read: &mut (dyn FnMut(&Read) + Send),
) -> Result<(Option<State>, Arc<Vec<u8>>)> {
    let mut watch = Watch {
        me: keeper.lease().holder,
        adopt,
        lapse: keeper.fence.timing.lapse,
        since: None,
    };
    let mut last = first;
    loop {
        let (state, term) = until_free(obj, &mut watch, &keeper.fence.clock, last, on_read).await?;
        let bytes = Arc::new(serde_json::to_vec(state.as_ref().unwrap_or(fresh))?);
        keeper.lease.lock().unwrap().term = term;
        match take(obj, keeper, &bytes).await {
            Ok(()) => return Ok((state, bytes)),
            Err(e) => {
                tracing::info!(error = %format!("{e:#}"), "the lease was not taken; reading the object again")
            }
        }
        tokio::time::sleep(POLL).await;
        last = loop {
            match obj.read(None).await {
                Ok(r) => break r,
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "the state object could not be read; waiting");
                    tokio::time::sleep(POLL).await;
                }
            }
        };
    }
}

/// The write that takes the lease. One that is refused leaves the fence as it was: this
/// coordinator goes on waiting.
async fn take(obj: &S3Object, keeper: &Keeper, bytes: &[u8]) -> Result<()> {
    let body = {
        let mut l = keeper.lease.lock().unwrap();
        l.beat += 1;
        with_lease(bytes, &l)
    };
    let sent = keeper.fence.now();
    match tokio::time::timeout(WRITE_LIMIT, obj.put(&body)).await {
        Ok(r) => r?,
        Err(_) => bail!("the write got no answer in {} s", WRITE_LIMIT.as_secs()),
    }
    // After a stall the answer can be older than the limit, and another may have the lease now.
    if !keeper.fence.timing.may_begin(keeper.fence.now(), sent) {
        bail!("the answer to the write came too late to use");
    }
    keeper.fence.stored(sent);
    Ok(())
}

/// Without `--lease`: wait until a coordinator with one has let the object go, then load it.
pub async fn wait_out(obj: &S3Object) -> Result<Option<State>> {
    let mut watch = Watch {
        me: String::new(),
        adopt: true,
        lapse: TIMING.lapse,
        since: None,
    };
    let first = obj.read(None).await?;
    let (state, _) = until_free(obj, &mut watch, &boot_clock(), first, &mut |_| {}).await?;
    Ok(state)
}

/// Connections a standby passes on at once: more than the viewers a coordinator admits, so that
/// the holder refuses one, not the standby, which would drop its own health check with it.
const FORWARDED: usize = 2 * super::live::MAX_SOCKETS;

/// Pass each connection on `listener` to `holder`, byte for byte, and answer 503 while there is
/// none that answers. Every connection it passed on ends with this future.
pub async fn forward(
    listener: &tokio::net::TcpListener,
    holder: watch::Receiver<Option<SocketAddr>>,
) -> std::convert::Infallible {
    let mut open = tokio::task::JoinSet::new();
    loop {
        while open.try_join_next().is_some() {}
        let mut from = match listener.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                tracing::warn!(error = %e, "the standby's accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if open.len() >= FORWARDED {
            continue; // dropped: closed at once
        }
        let to = *holder.borrow();
        open.spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let connect = async {
                let to = to.ok_or(std::io::ErrorKind::NotConnected)?;
                tokio::net::TcpStream::connect(to).await
            };
            match tokio::time::timeout(Duration::from_secs(2), connect).await {
                Ok(Ok(mut to)) => {
                    let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
                }
                _ => {
                    // The request is read first: closing with bytes unread resets the
                    // connection, and the answer with it.
                    let mut request = [0u8; 8192];
                    let _ = tokio::time::timeout(Duration::from_secs(2), from.read(&mut request))
                        .await;
                    let _ = from
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nretry-after: 1\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                        .await;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests;
