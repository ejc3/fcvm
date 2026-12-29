//! `fcvm netpool serve`: build namespaces, lend them, reset them, replace the ones that fail.
//!
//! Everything runs on the thread that called [`serve`], in one [`tokio::task::LocalSet`].
//! The kernel sends a child its parent-death signal when the thread that forked it exits,
//! so the pool's holders and pastas are forked from a thread that lives as long as the
//! pool does, and from no other.
//!
//! One task per namespace takes it through its life ([`slot_task`]): build, wait for a
//! lease, hand it over, wait for the lease's end, reset, and around again; or destroy and
//! build again when the reset does not leave it as it was built or one of its processes
//! died. One task per connection answers a request ([`answer`]). They share the slot
//! table ([`super::slots`]), which decides who may have which namespace.

use super::proto::{self, Grant, Reply, Request, Stats};
use super::slots::{Claimed, SlotId, State, Table};
use crate::cli::RootlessStack;
use crate::network::{netns_agent, NetworkManager, PastaNetwork};
use anyhow::{bail, Context, Result};
use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

/// The least time between two namespaces destroyed. The kernel destroys the namespaces that
/// died since its cleanup worker last ran as one batch under `rtnl_mutex`; this keeps a
/// batch at one namespace, which is one hold of 1.1 to 1.5 ms, or of 15 to 16 ms on a
/// kernel that still has the bridge's `rcu_barrier()`
/// (`bench/start-rate/pieces/RESULTS.md` changelog 9).
pub const DESTROY_SPACING: Duration = Duration::from_millis(50);

/// Namespaces built at once. A build is bound by `rtnl_mutex`, so more builders wait for
/// each other and for every clone that is starting.
const BUILD_CONCURRENCY: usize = 8;

/// Namespaces reset at once. A reset starts a pasta and waits for its PID file with an
/// inotify instance, of which a user has 128 by default; past that the wait polls.
const RESET_CONCURRENCY: usize = 64;

/// How long a claim waits, when no namespace is free, for one that is being reset
/// ([`next_free`]). On 192 cores with every start going through the pool a reset takes 4 to
/// 32 ms, and 130 to 520 ms while unpooled builds compete with it for `rtnl_mutex` (#3009).
pub const CLAIM_WAIT: Duration = Duration::from_millis(500);
const _: () = assert!(CLAIM_WAIT.as_millis() * 2 <= super::client::CLAIM_TIMEOUT.as_millis());

/// How long a connection has to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a reset waits for the namespace to read as it did when it was built: what
/// trails a link change (a route's link-down flag, pasta's TAP coming up again) settles
/// well within it.
const VERIFY_BUDGET: Duration = Duration::from_secs(2);

/// How long a failed build waits before the next attempt.
const REBUILD_DELAY: Duration = Duration::from_secs(1);

/// How often failing builds are reported: every slot of a pool that can build nothing fails once
/// a [`REBUILD_DELAY`].
const BUILD_FAILURE_REPORT: Duration = Duration::from_secs(60);
/// The pause after a failed `accept`.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
/// How often, and how far apart, a pool that is starting asks again for the host's IPv6
/// address when the probe fails.
const HOST_PROBE_TRIES: u32 = 20;
const HOST_PROBE_PAUSE: Duration = Duration::from_millis(250);
/// The least time between two reports of a claim for another key.
const KEY_MISS_REPORT: Duration = Duration::from_secs(30);
/// The least time between two probes of the host made because a clone asked for another
/// key. A probe is one address dump; a clone that asks for a pool of another stack or MTU
/// makes one a second at most.
const REKEY_PROBE: Duration = Duration::from_secs(1);
/// How long a stopping pool takes to destroy its namespaces, by default
/// (`fcvm netpool serve --stop-budget-secs`): under systemd's default stop timeout of 90 s.
pub const STOP_BUDGET_SECS: u64 = 30;

/// The largest stop budget the pool takes, a day: far past any supervisor's patience, and
/// small enough that the clock can add it to an instant.
pub const MAX_STOP_BUDGET_SECS: u64 = 86_400;

/// A lease handed to a namespace's task: the claimer's connection and what the table
/// recorded for it.
struct Offer {
    connection: UnixStream,
    claimed: Claimed,
}

/// What the pool builds for: the host's IPv6 address and the key of a network built with
/// it, which a clone's claim must name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Host {
    ipv6: Option<String>,
    key: String,
}

/// How many namespaces a pool has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    /// At most this many, lent ones included.
    pub slots: usize,
    /// As many as this are kept free: one that is lent is replaced while there are slots.
    pub ready: usize,
}

impl Size {
    /// All `slots` namespaces are built at the start and kept.
    pub fn fixed(slots: usize) -> Self {
        Self {
            slots,
            ready: slots,
        }
    }
}

struct Pool {
    dir: PathBuf,
    /// What carries the pool's namespaces out: pasta, which the pool runs, or the TUN
    /// stack's forwarder, which each clone runs for itself.
    stack: RootlessStack,
    /// What every namespace built from now on is built for. Replaced when the host changes
    /// ([`Pool::rekey`]).
    host: RefCell<Host>,
    /// How many times the host has changed under this pool. A namespace records the value
    /// it was built under, and one built under an older value is never lent again.
    epoch: tokio::sync::watch::Sender<u64>,
    /// The host as it is now, or `None` when it could not be probed.
    probe: Box<dyn Fn() -> Option<Host>>,
    /// When the host was last probed because a clone asked for another key.
    probed: std::cell::Cell<Option<std::time::Instant>>,
    /// Whether a namespace's build starts its pasta. Off only in unit tests: pasta is a
    /// setup asset the unit lanes do not have.
    start_pasta: bool,
    table: RefCell<Table>,
    /// For each ready namespace, where to send its next lease.
    offers: RefCell<HashMap<SlotId, oneshot::Sender<Offer>>>,
    /// Told once for each namespace that becomes ready while claims wait ([`next_free`]).
    freed: tokio::sync::Notify,
    /// Told when a namespace is lent, for an idle slot to build another ([`may_build`]).
    lent: tokio::sync::Notify,
    counters: RefCell<Stats>,
    builds: tokio::sync::Semaphore,
    resets: tokio::sync::Semaphore,
    /// Held by the one task that is destroying a namespace.
    destroying: tokio::sync::Mutex<()>,
    /// When a claim for another key was last reported.
    key_miss_reported: std::cell::Cell<Option<std::time::Instant>>,
    /// When a failed build was last reported.
    build_failure_reported: std::cell::Cell<Option<tokio::time::Instant>>,
    /// The builds that have failed since.
    build_failures: std::cell::Cell<u64>,
    stop: tokio::sync::watch::Sender<bool>,
    /// The namespaces of a stopping pool, handed over by their tasks to be destroyed in
    /// batches within the stop budget ([`drain`]).
    retired: RefCell<Vec<Namespace>>,
}

impl Pool {
    fn stats(&self) -> Stats {
        let counts = self.table.borrow().counts();
        Stats {
            idle: counts.idle,
            building: counts.building,
            ready: counts.ready,
            leased: counts.leased,
            resetting: counts.resetting,
            destroying: counts.destroying,
            waiting: self.table.borrow().waiting(),
            ..*self.counters.borrow()
        }
    }

    /// Lend a ready namespace, if one is, and have an idle slot build another.
    fn claim(&self) -> Option<Claimed> {
        let claimed = self.table.borrow_mut().claim()?;
        self.lent.notify_one();
        Some(claimed)
    }

    /// Wake one waiting claim if there is a namespace for it.
    fn wake_a_claim(&self) {
        let table = self.table.borrow();
        if table.waiting() > 0 && table.counts().ready > 0 {
            self.freed.notify_one();
        }
    }

    fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    fn epoch(&self) -> u64 {
        *self.epoch.borrow()
    }

    /// A pool with the counters zeroed and nothing built. `probe` says what the host
    /// is now; the pool starts by building for its first answer.
    fn new(
        dir: PathBuf,
        stack: RootlessStack,
        size: Size,
        host: Host,
        probe: Box<dyn Fn() -> Option<Host>>,
        start_pasta: bool,
    ) -> Self {
        Self {
            dir,
            stack,
            host: RefCell::new(host),
            epoch: tokio::sync::watch::channel(0).0,
            probe,
            probed: std::cell::Cell::new(None),
            start_pasta,
            table: RefCell::new(Table::new(size.slots, size.ready)),
            offers: RefCell::new(HashMap::new()),
            freed: tokio::sync::Notify::new(),
            lent: tokio::sync::Notify::new(),
            counters: RefCell::new(Stats::default()),
            builds: tokio::sync::Semaphore::new(BUILD_CONCURRENCY),
            resets: tokio::sync::Semaphore::new(RESET_CONCURRENCY),
            destroying: tokio::sync::Mutex::new(()),
            key_miss_reported: std::cell::Cell::new(None),
            build_failure_reported: std::cell::Cell::new(None),
            build_failures: std::cell::Cell::new(0),
            stop: tokio::sync::watch::channel(false).0,
            retired: RefCell::new(Vec::new()),
        }
    }

    /// The host has changed: build for `host` from now on. Every ready namespace is taken
    /// out of the table at once, so no claim can get one built for the host as it was; each
    /// task sees the new epoch, destroys its namespace and builds again. A lent namespace
    /// is destroyed when its lease ends instead of being reset.
    fn rekey(&self, host: Host) {
        let old = self.host.replace(host);
        let epoch = self.epoch() + 1;
        let condemned = self.table.borrow_mut().condemn_ready();
        self.epoch.send_replace(epoch);
        warn!(
            built_for = %old.key,
            host_now = %self.host.borrow().key,
            ipv6_was = ?old.ipv6,
            ipv6_now = ?self.host.borrow().ipv6,
            condemned,
            epoch,
            "the host has changed since this pool's namespaces were built (its IPv6 address, \
             /etc/resolv.conf, /etc/subuid, /etc/subgid or the invoking user): destroying them \
             and building again for the host as it is now"
        );
    }
}

/// One built namespace: its holder, its pasta process (none with the TUN stack, whose
/// forwarder the clone runs), and what a lease is given.
struct Namespace {
    holder: tokio::process::Child,
    holder_pid: u32,
    agent: std::sync::Arc<netns_agent::Client>,
    network: PastaNetwork,
    user_namespace: std::fs::File,
    net_namespace: std::fs::File,
    /// The queue the TAP is attached by: a copy of the one the holder keeps. Every lease
    /// gets a copy for its VMM.
    tap: OwnedFd,
    /// The fingerprint taken when the build finished.
    built_as: String,
    pid_dir: PathBuf,
    /// The pool's epoch when the build started ([`Pool::rekey`]).
    epoch: u64,
}

/// The network every namespace of a pool is built from: a restored clone's, with no
/// published port, on `stack`. Its [`PastaNetwork::pool_key`] is the pool's key.
///
/// `host_ipv6` is the host's IPv6 address to build with, when the pool probed it; `None`
/// builds with the address this process first found.
fn slot_network(
    vm_id: String,
    pid_dir: PathBuf,
    stack: RootlessStack,
    host_ipv6: Option<Option<String>>,
) -> PastaNetwork {
    let mut network = PastaNetwork::new(vm_id, proto::TAP.to_string(), Vec::new())
        .with_pid_dir(pid_dir)
        .with_attached_tap();
    if let Some(ipv6) = host_ipv6 {
        network = network.with_host_ipv6(ipv6);
    }
    match stack {
        RootlessStack::Pasta => network.with_control_socket(),
        RootlessStack::Tun => network.with_tun_stack(),
    }
}

impl Namespace {
    /// [`Self::build_for`] with the address this process first found, for a unit test.
    #[cfg(test)]
    async fn build_with(
        pid_dir: PathBuf,
        vm_id: String,
        stack: RootlessStack,
        start: bool,
    ) -> Result<Self> {
        Self::build_for(pid_dir, vm_id, stack, start, None, 0).await
    }

    /// Build a namespace the way an unpooled clone's is built, through the same holder,
    /// the same link builder and, for pasta, the same start of pasta (unless `start` is
    /// off: a unit test builds pasta's namespaces without it, since pasta is a setup asset
    /// and the unit lanes run no setup). A TUN namespace's way out is the forwarder of the
    /// clone it is lent to, so the pool starts nothing for it. It is built for the host's
    /// IPv6 address `host_ipv6` (`None`: as this process first found it), under the pool's
    /// `epoch`.
    async fn build_for(
        pid_dir: PathBuf,
        vm_id: String,
        stack: RootlessStack,
        start: bool,
        host_ipv6: Option<Option<String>>,
        epoch: u64,
    ) -> Result<Self> {
        crate::paths::ensure_dir_async(&pid_dir)
            .await
            .with_context(|| format!("creating {}", pid_dir.display()))?;
        let mut network = slot_network(vm_id, pid_dir.clone(), stack, host_ipv6);
        network.setup().await.context("configuring the network")?;
        let (mut holder, holder_pid) = crate::commands::common::spawn_pooled_namespace_holder()
            .await
            .context("starting the holder")?;
        let built = async {
            network
                .build_namespace(holder_pid)
                .await
                .context("building the links")?;
            if start && stack == RootlessStack::Pasta {
                network
                    .post_start(holder_pid)
                    .await
                    .context("starting the namespace's way out")?;
            }
            let agent = netns_agent::client(holder_pid)
                .context("the holder's channel is not registered")?;
            let open = |kind: &str| {
                let path = format!("/proc/{holder_pid}/ns/{kind}");
                std::fs::File::open(&path).with_context(|| format!("opening {path}"))
            };
            let (user_namespace, net_namespace) = (open("user")?, open("net")?);
            let tap = agent.queue().await.context("getting the TAP's queue")?;
            let built_as = settled_fingerprint(|| agent.fingerprint(proto::TAP)).await?;
            Ok::<_, anyhow::Error>((agent, user_namespace, net_namespace, tap, built_as))
        }
        .await;
        match built {
            Ok((agent, user_namespace, net_namespace, tap, built_as)) => Ok(Self {
                holder,
                holder_pid,
                agent,
                network,
                user_namespace,
                net_namespace,
                tap,
                built_as,
                pid_dir,
                epoch,
            }),
            Err(error) => {
                let _ = network.cleanup().await;
                netns_agent::forget(holder_pid);
                crate::companion::forget(holder_pid);
                let _ = holder.kill().await;
                Err(error)
            }
        }
    }

    /// Resolves when the holder or pasta exits, with which and how.
    async fn died(&mut self) -> String {
        tokio::select! {
            status = self.holder.wait() => format!("its holder (PID {}) exited: {status:?}", self.holder_pid),
            status = self.network.companion_exited() => {
                self.network.describe_companion_exit(status).await
            }
        }
    }

    /// Hand the namespace to the claimer on `offer`: a channel to the holder of its own,
    /// and the grant with the namespace descriptors. The connection comes back as the
    /// lease to watch.
    ///
    /// `pool`'s epoch is checked once more after the holder has adopted the lessee's
    /// channel, just before the send: a rekey during that wait leaves a namespace built for
    /// the old host, which is given up with the claimer's connection closed (it builds its
    /// own namespace).
    async fn grant(&self, pool: &Pool, slot: SlotId, offer: Offer) -> Result<AsyncFd<UnixStream>> {
        let (holder_end, lessee_end) =
            netns_agent::channel().context("creating the lessee's channel")?;
        self.agent
            .adopt(&holder_end)
            .await
            .context("giving the holder the lessee's channel")?;
        drop(holder_end);
        anyhow::ensure!(
            pool.epoch() == self.epoch,
            "the host changed while the lessee's channel was being adopted"
        );
        let reply = serde_json::to_vec(&Reply::Ok(Grant {
            holder_pid: self.holder_pid,
            tap: proto::TAP.to_string(),
            generation: offer.claimed.generation,
            slot,
        }))?;
        proto::send(
            &offer.connection,
            &reply,
            &[
                self.user_namespace.as_raw_fd(),
                self.net_namespace.as_raw_fd(),
                lessee_end.as_raw_fd(),
                self.tap.as_raw_fd(),
            ],
        )
        .context("sending the grant")?;
        proto::watch(offer.connection).context("watching the lease")
    }

    /// After a lease: have the holder remove what a VM's use leaves, have pasta forget the
    /// guest (a TUN namespace has no pasta, and its forwarder ended with the lease), and
    /// check the namespace against its fingerprint. An error means it must not be lent
    /// again.
    ///
    /// The lease's end is what says the VMM has no descriptor of the TAP: it holds the
    /// lease for as long as it runs, and may still be finishing its exit here. The TAP is attached by its holder
    /// for the namespace's whole life, so its carrier cannot say whether a VMM still has the
    /// queue, as it could while a VMM attached by name. The queue goes to the VMM alone,
    /// together with the lease, and is close-on-exec in every other process.
    async fn reset(&mut self) -> Result<()> {
        failpoint::hit_async("pool.pre_reset").await;
        // The namespace first, its way out second. A frame of the last tenant can still be
        // in the kernel on its way to pasta when the lease ends; one that reaches a pasta
        // already reset opens a new flow, and the host's answer would be framed to the next
        // guest. With pasta reset last, such a frame has the whole of the holder's reset to
        // arrive in and be forgotten with the rest. That is a margin, not a proof: nothing
        // here waits for the kernel's queues to be empty. A TUN namespace has no way out to
        // reset: its forwarder was the last clone's and ended with the lease, and what the
        // last guest left in the TUN's queue is emptied when the next lessee is adopted.
        self.agent
            .reset()
            .await
            .context("resetting the namespace")?;
        self.network
            .reset_way_out()
            .await
            .context("resetting the namespace's way out")?;
        let deadline = tokio::time::Instant::now() + VERIFY_BUDGET;
        let mut pause = Duration::from_millis(2);
        loop {
            let now = self
                .agent
                .fingerprint(proto::TAP)
                .await
                .context("taking the fingerprint")?;
            if now == self.built_as {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "the namespace does not read as it was built, {VERIFY_BUDGET:?} after its \
                     lease ended:\n{}",
                    difference(&self.built_as, &now)
                );
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(Duration::from_millis(100));
        }
    }

    /// Stop pasta and the holder. The kernel destroys the namespace once they are gone.
    async fn destroy(mut self) {
        if let Err(error) = self.network.cleanup().await {
            warn!(holder_pid = self.holder_pid, error = %format!("{error:#}"), "stopping a pooled pasta");
        }
        netns_agent::forget(self.holder_pid);
        crate::companion::forget(self.holder_pid);
        drop(self.agent);
        let _ = self.holder.kill().await;
        let _ = tokio::fs::remove_dir_all(&self.pid_dir).await;
    }
}

/// The fingerprint of a namespace just built, read again until every IPv6 address in it has its
/// local route. The kernel adds that route from a work queue some time after the address is
/// there (`addrconf_dad_work`, also for an address without duplicate detection). A fingerprint
/// taken before then never matches again, and the first reset destroys a sound namespace (#3047).
async fn settled_fingerprint<F: std::future::Future<Output = Result<String>>>(
    mut read: impl FnMut() -> F,
) -> Result<String> {
    let deadline = tokio::time::Instant::now() + VERIFY_BUDGET;
    loop {
        let now = read().await.context("taking the fingerprint")?;
        let Some(address) = address_without_route(&now) else {
            return Ok(now);
        };
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "{address} had no local route {VERIFY_BUDGET:?} after the build:\n{now}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// An IPv6 address of a fingerprint whose route in the local table (255) is not in it.
fn address_without_route(fingerprint: &str) -> Option<&str> {
    fingerprint
        .lines()
        .filter_map(|line| line.strip_prefix("addr ")?.split(' ').nth(1))
        .filter_map(|address| address.split_once('/').map(|(address, _)| address))
        .filter(|address| address.contains(':'))
        .find(|address| !fingerprint.contains(&format!("route table=255 {address}/128 ")))
}

/// The lines of two fingerprints that differ: `-` as built, `+` as found.
fn difference(built: &str, found: &str) -> String {
    let (built_lines, found_lines): (Vec<&str>, Vec<&str>) =
        (built.lines().collect(), found.lines().collect());
    let mut out = Vec::new();
    for line in &built_lines {
        if !found_lines.contains(line) {
            out.push(format!("- {line}"));
        }
    }
    for line in &found_lines {
        if !built_lines.contains(line) {
            out.push(format!("+ {line}"));
        }
    }
    out.join("\n")
}

impl Pool {
    /// A clone asked for namespaces this pool does not build. Find out, at most once in
    /// [`REKEY_PROBE`], whether the host has changed since the pool's namespaces were built
    /// (its IPv6 address, its resolver file, the sudo invoker), and if it has, build for the
    /// host as it is now ([`Self::rekey`]). A pool that kept its old namespaces would serve
    /// no clone again. Otherwise say, at most once in [`KEY_MISS_REPORT`], that the clone
    /// wants a namespace of another kind: a pool whose key no clone asks for serves nothing,
    /// and without this line nothing says so.
    fn key_missed(&self, asked: &str) {
        let now = std::time::Instant::now();
        if self
            .probed
            .get()
            .is_none_or(|last| now.duration_since(last) >= REKEY_PROBE)
        {
            self.probed.set(Some(now));
            // A probe that failed says nothing about the host.
            if let Some(host) = (self.probe)().filter(|host| *host != *self.host.borrow()) {
                self.rekey(host);
                return;
            }
        }
        if self
            .key_miss_reported
            .get()
            .is_some_and(|last| now.duration_since(last) < KEY_MISS_REPORT)
        {
            return;
        }
        self.key_miss_reported.set(Some(now));
        warn!(
            pool = %self.host.borrow().key,
            stack = ?self.stack,
            asked,
            "a clone asked for a namespace built otherwise than this pool's (another \
             rootless stack, resolver, MTU or user); it builds its own"
        );
    }

    /// A slot's build failed. Say so the first time, and then at most once in
    /// [`BUILD_FAILURE_REPORT`] with how many have failed since the last report.
    fn build_failed(&self, slot: SlotId, error: &anyhow::Error) {
        let error = format!("{error:#}");
        debug!(slot, error, "building a pooled namespace failed");
        let failures = self.build_failures.get() + 1;
        self.build_failures.set(failures);
        let now = tokio::time::Instant::now();
        if self
            .build_failure_reported
            .get()
            .is_some_and(|last| now.duration_since(last) < BUILD_FAILURE_REPORT)
        {
            return;
        }
        self.build_failure_reported.set(Some(now));
        self.build_failures.set(0);
        warn!(
            target: NOTICE_TARGET,
            dir = %self.dir.display(),
            slot,
            failures,
            error,
            "building pooled namespaces fails; clones build their own"
        );
    }

    /// A slot's build succeeded. Report the failures no line has counted yet, so that they are
    /// not added to those of a later time.
    fn build_succeeded(&self, slot: SlotId) {
        let failures = self.build_failures.replace(0);
        if failures > 0 {
            warn!(
                target: NOTICE_TARGET,
                dir = %self.dir.display(),
                slot,
                failures,
                "a pooled namespace was built after failed builds"
            );
        }
    }
}

/// Resolves at the lease's end: every process that held the connection has closed it.
async fn lease_ended(lease: &AsyncFd<UnixStream>) {
    loop {
        let Ok(mut guard) = lease.readable().await else {
            return;
        };
        match guard.try_io(|connection| proto::receive(connection.get_ref())) {
            // End-of-file or an error ends the lease. A lessee has nothing to say after
            // its claim, so a packet is dropped and the wait goes on, an empty or cut one
            // (`InvalidData`) included: neither is the end of the connection.
            Ok(Ok(Some(_))) => continue,
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::InvalidData => continue,
            Ok(_) => return,
            Err(_would_block) => continue,
        }
    }
}

/// Why a namespace is destroyed that nothing is wrong with.
const SURPLUS: &str = "enough others are free";

/// Lend the namespace of `slot` until it must be destroyed, and say why.
async fn lend(pool: &Pool, slot: SlotId, namespace: &mut Namespace) -> String {
    const STALE: &str = "the host changed since it was built";
    let mut stop = pool.stop.subscribe();
    let mut epoch = pool.epoch.subscribe();
    let built_under = namespace.epoch;
    loop {
        // The table condemned it when the host changed (`Pool::rekey`); it is not lent.
        if pool.epoch() != built_under {
            return STALE.to_string();
        }
        // Ready: the offer's receiver exists before the table says so, with no await
        // between, so a claim that gets this namespace always finds where to send it.
        let (offer, offered) = oneshot::channel();
        pool.offers.borrow_mut().insert(slot, offer);
        pool.wake_a_claim();
        let offer = tokio::select! {
            // An offer that has arrived is taken, whatever else is ready: it holds a
            // claimer's connection, and dropping it would fail a claim the table already
            // counted.
            biased;
            offer = offered => offer,
            reason = namespace.died() => {
                pool.offers.borrow_mut().remove(&slot);
                return reason;
            }
            _ = stop.wait_for(|stopping| *stopping) => {
                pool.offers.borrow_mut().remove(&slot);
                return "the pool is stopping".to_string();
            }
            _ = epoch.wait_for(|now| *now != built_under) => {
                pool.offers.borrow_mut().remove(&slot);
                return STALE.to_string();
            }
        };
        let Ok(offer) = offer else {
            return "its offer was dropped".to_string();
        };
        // The stop and an offer can both be ready when this task runs. A grant made now
        // would be revoked in the next statement's select, and a clone that has a grant
        // and loses it fails, where one that is refused builds its own namespace. Dropping
        // the offer closes the claimer's connection, which is that refusal.
        if pool.stopping() {
            return "the pool is stopping".to_string();
        }
        // Likewise a claim that reaches it after the host changed: the claimer is refused
        // and builds its own namespace.
        if pool.epoch() != built_under {
            return STALE.to_string();
        }
        let claimed = offer.claimed;
        let lease = match namespace.grant(pool, slot, offer).await {
            Ok(lease) => lease,
            Err(_) if pool.epoch() != built_under => return STALE.to_string(),
            // The claimer may have a channel to the holder already: this namespace is not
            // known to be as it was built.
            Err(error) => return format!("its grant failed: {error:#}"),
        };
        {
            let mut counters = pool.counters.borrow_mut();
            counters.grants += 1;
            if claimed.generation >= 2 {
                counters.recycled_grants += 1;
            }
        }
        tokio::select! {
            _ = lease_ended(&lease) => {}
            reason = namespace.died() => return format!("{reason}, while it was lent"),
            _ = stop.wait_for(|stopping| *stopping) => return "the pool is stopping".to_string(),
        }
        drop(lease);
        let ended = std::time::Instant::now();
        if let Err(refused) = pool.table.borrow_mut().released(slot, claimed.lease) {
            return refused.to_string();
        }
        // Built for the host as it was: destroyed, not reset.
        if pool.epoch() != built_under {
            return STALE.to_string();
        }
        if pool.table.borrow().has_too_many() {
            return SURPLUS.to_string();
        }
        let reset = {
            let _permit = pool.resets.acquire().await;
            namespace.reset().await
        };
        if let Err(error) = reset {
            return format!("{error:#}");
        }
        pool.counters
            .borrow_mut()
            .record_reset(ended.elapsed().as_micros() as u64);
        if pool.epoch() != built_under {
            return STALE.to_string();
        }
        if let Err(refused) = pool.table.borrow_mut().reset_done(slot) {
            return refused.to_string();
        }
    }
}

/// Wait until the pool has fewer free namespaces than it keeps, and take `slot` to build one.
/// False when the pool stops.
///
/// A namespace is wanted when one is lent, and each such event wakes one idle slot. Wakes that
/// come together are one ([`tokio::sync::Notify::notify_one`]), so a slot that is woken wakes
/// the next while another is wanted.
async fn may_build(pool: &Pool, slot: SlotId) -> bool {
    let mut stop = pool.stop.subscribe();
    loop {
        if pool.stopping() {
            return false;
        }
        let building = pool.table.borrow_mut().start_build(slot);
        if pool.table.borrow().wants_a_build() {
            pool.lent.notify_one();
        }
        if building {
            return true;
        }
        tokio::select! {
            _ = pool.lent.notified() => {}
            _ = stop.wait_for(|stopping| *stopping) => return false,
        }
    }
}

/// One namespace's life, again and again until the pool stops.
async fn slot_task(pool: Rc<Pool>, slot: SlotId) {
    loop {
        // A build that failed is still this slot's to make.
        if pool.table.borrow().state(slot) != State::Building && !may_build(&pool, slot).await {
            return;
        }
        if pool.stopping() {
            return;
        }
        let built = {
            let _permit = pool.builds.acquire().await;
            // The stop can come while this slot waits for its turn to build: a namespace
            // built now would only be destroyed.
            if pool.stopping() {
                return;
            }
            let (epoch, ipv6) = (pool.epoch(), pool.host.borrow().ipv6.clone());
            Namespace::build_for(
                pool.dir.join(proto::SLOTS_DIR).join(slot.to_string()),
                format!("netpool-{}-{slot}", std::process::id()),
                pool.stack,
                pool.start_pasta,
                Some(ipv6),
                epoch,
            )
            .await
        };
        let mut namespace = match built {
            Ok(namespace) => namespace,
            Err(error) => {
                pool.build_failed(slot, &error);
                tokio::time::sleep(REBUILD_DELAY).await;
                continue;
            }
        };
        pool.build_succeeded(slot);
        pool.counters.borrow_mut().builds += 1;
        if let Err(refused) = pool.table.borrow_mut().built(slot) {
            warn!(slot, %refused, "the slot table refused a built namespace");
        }
        let reason = lend(&pool, slot, &mut namespace).await;
        // Whatever state it was in, it is not lent again; a lease it had ended when the
        // connection was dropped in `lend`.
        if pool.table.borrow().state(slot) != State::Destroying {
            let _ = pool.table.borrow_mut().condemn(slot);
        }
        if pool.stopping() {
            // Destroyed with the rest, within the stop budget (`drain`).
            pool.retired.borrow_mut().push(namespace);
            return;
        }
        if reason == SURPLUS {
            debug!(slot, reason, "destroying a pooled namespace");
        } else {
            warn!(slot, reason, "destroying a pooled namespace");
        }
        {
            // One at a time, and not faster than the kernel cleans up after each.
            let _turn = pool.destroying.lock().await;
            // Queued before the stop: the budgeted drain destroys it, in batches.
            if pool.stopping() {
                pool.retired.borrow_mut().push(namespace);
                return;
            }
            namespace.destroy().await;
            tokio::time::sleep(DESTROY_SPACING).await;
        }
        pool.counters.borrow_mut().destroys += 1;
        let _ = pool.table.borrow_mut().destroyed(slot);
    }
}

async fn receive_request(connection: &AsyncFd<UnixStream>) -> Result<Request> {
    loop {
        let mut guard = connection.readable().await?;
        match guard.try_io(|connection| proto::receive(connection.get_ref())) {
            Ok(received) => {
                let (message, _) = received?.context("the client closed the connection")?;
                return serde_json::from_slice(&message)
                    .with_context(|| format!("reading {:?}", String::from_utf8_lossy(&message)));
            }
            Err(_would_block) => continue,
        }
    }
}

fn send_reply(connection: &UnixStream, reply: &Reply) {
    if let Ok(reply) = serde_json::to_vec(reply) {
        // A client that left gets no answer.
        let _ = proto::send(connection, &reply, &[]);
    }
}

/// A claim counted as waiting in the slot table, until it is dropped.
struct Waiting<'a>(&'a Pool);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.table.borrow_mut().stop_waiting();
        // A claim that gives up may have been the one woken for a namespace.
        self.0.wake_a_claim();
    }
}

/// Take a free namespace for the claim on `connection`, or say why it gets none.
///
/// When none is free the claim waits for one that is being reset, up to [`CLAIM_WAIT`]. A
/// claimer that is refused builds a namespace of its own under `rtnl_mutex`, which the resets
/// need too: refusing while many are being reset slowed the resets, which emptied the pool and
/// refused more claims (#3009). No more claims wait than namespaces are being reset
/// ([`Table::wait`]), so a pool whose namespaces are all lent refuses at once. Waiting claims
/// are woken in the order they came. One that comes later can still take a ready namespace
/// before a woken one runs, which then has another on its way.
async fn next_free(pool: &Pool, connection: &AsyncFd<UnixStream>) -> Result<Claimed, &'static str> {
    const NONE_FREE: &str = "no namespace is free";
    if pool.table.borrow().waiting() == 0 {
        if let Some(claimed) = pool.claim() {
            return Ok(claimed);
        }
    }
    if !pool.table.borrow_mut().wait() {
        return Err(NONE_FREE);
    }
    let _waiting = Waiting(pool);
    let mut stop = pool.stop.subscribe();
    let mut epoch = pool.epoch.subscribe();
    let built_for = pool.epoch();
    let deadline = tokio::time::sleep(CLAIM_WAIT);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            // A stop, a rekey or a claimer that left comes before a namespace.
            biased;
            _ = stop.wait_for(|stopping| *stopping) => return Err("the pool is stopping"),
            _ = epoch.wait_for(|now| *now != built_for) => return Err("the host changed"),
            _ = lease_ended(connection) => return Err("the claimer is gone"),
            _ = pool.freed.notified() => {}
            _ = &mut deadline => return Err(NONE_FREE),
        }
        if let Some(claimed) = pool.claim() {
            pool.counters.borrow_mut().waited_grants += 1;
            return Ok(claimed);
        }
    }
}

/// Answer one connection: lend a namespace, or say why not, or report the counters.
async fn answer(pool: Rc<Pool>, connection: UnixStream) {
    let Ok(connection) = proto::watch(connection) else {
        return;
    };
    let request = match tokio::time::timeout(REQUEST_TIMEOUT, receive_request(&connection)).await {
        Ok(Ok(request)) => request,
        Ok(Err(error)) => {
            warn!(error = %format!("{error:#}"), "a pool client sent no request");
            return;
        }
        Err(_) => return,
    };
    let key = match request {
        Request::Stats => {
            return send_reply(connection.get_ref(), &Reply::Stats(Box::new(pool.stats())))
        }
        Request::Claim { key } => key,
    };
    let miss = |connection: &UnixStream, reason: &str| {
        pool.counters.borrow_mut().misses += 1;
        send_reply(
            connection,
            &Reply::Miss {
                reason: reason.to_string(),
            },
        );
    };
    if key != pool.host.borrow().key {
        pool.key_missed(&key);
        return miss(
            connection.get_ref(),
            "the pool's namespaces are not built as this clone's would be",
        );
    }
    if pool.stopping() {
        return miss(connection.get_ref(), "the pool is stopping");
    }
    let mut connection = connection;
    loop {
        let claimed = match next_free(&pool, &connection).await {
            Ok(claimed) => claimed,
            Err(reason) => return miss(connection.get_ref(), reason),
        };
        let offer = pool.offers.borrow_mut().remove(&claimed.slot);
        let Some(offer) = offer else {
            // A ready namespace always has an offer registered (`lend`).
            warn!(
                slot = claimed.slot,
                "a ready namespace had no task waiting; skipping it"
            );
            let _ = pool.table.borrow_mut().condemn(claimed.slot);
            continue;
        };
        match offer.send(Offer {
            connection: connection.into_inner(),
            claimed,
        }) {
            Ok(()) => return,
            // Its task stopped waiting in this instant (a process of the namespace died);
            // the task condemns it. Try the next one.
            Err(returned) => {
                let Ok(watched) = proto::watch(returned.connection) else {
                    return;
                };
                connection = watched;
            }
        }
    }
}

/// Have the host probed before the pool makes its key or builds a namespace. A probe that
/// failed would leave a pool whose key says the host has no address, which no clone on a
/// host that has one matches. So the pool asks again, five seconds at most, and does not
/// start without an answer.
async fn host_probed(probe: &dyn Fn() -> Option<Host>) -> Result<Host> {
    for tries in 0..=HOST_PROBE_TRIES {
        if let Some(host) = probe() {
            return Ok(host);
        }
        if tries < HOST_PROBE_TRIES {
            warn!(
                tries = tries + 1,
                "probing the host's IPv6 address; trying again"
            );
            tokio::time::sleep(HOST_PROBE_PAUSE).await;
        }
    }
    bail!(
        "probing the host's IPv6 address, which the pool's key holds, failed {} times",
        HOST_PROBE_TRIES + 1
    )
}

fn listen(path: &Path) -> Result<AsyncFd<UnixStream>> {
    use std::os::unix::ffi::OsStrExt;
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("removing {}", path.display())),
    }
    // SAFETY: socket takes no pointers.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("creating the pool's socket");
    }
    // SAFETY: socket returned a new descriptor nothing else owns. A listening socket is
    // held in a `UnixStream` only as an owner of the descriptor; it is never read.
    let socket = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: sockaddr_un is plain data, valid when zeroed.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() {
        bail!("the pool's socket path {} is too long", path.display());
    }
    for (to, from) in address.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    // SAFETY: `address` is a sockaddr_un that outlives both calls.
    let bound = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            (&address as *const libc::sockaddr_un).cast(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        ) == 0
            && libc::listen(socket.as_raw_fd(), 4096) == 0
    };
    if !bound {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("listening on {}", path.display()));
    }
    proto::watch(socket).context("registering the pool's socket")
}

async fn accept(listener: &AsyncFd<UnixStream>) -> std::io::Result<UnixStream> {
    loop {
        let mut guard = listener.readable().await?;
        let accepted = guard.try_io(|listener| {
            // SAFETY: accept4 with null address pointers takes no other pointers.
            let fd = unsafe {
                libc::accept4(
                    listener.get_ref().as_raw_fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: accept4 returned a new descriptor nothing else owns.
            Ok(unsafe { UnixStream::from_raw_fd(fd) })
        });
        match accepted {
            Ok(connection) => return connection,
            Err(_would_block) => continue,
        }
    }
}

/// The deepest Unix socket a pool of `slots` namespaces binds under its directory: the
/// control socket of the last slot's pasta.
fn deepest_socket(dir: &Path, slots: usize) -> PathBuf {
    dir.join(proto::SLOTS_DIR)
        .join(slots.saturating_sub(1).to_string())
        .join("pasta.ctl")
}

/// Refuse a pool directory too deep for the pool's sockets, before anything starts. A
/// slot's pasta cannot bind a control socket longer than `sockaddr_un` holds; it reports
/// that as a startup failure it retries, the slot never becomes ready, and every claim
/// waits for a pool that never answers.
pub(crate) fn check_socket_budget(dir: &Path, slots: usize) -> Result<()> {
    let deepest = deepest_socket(dir, slots);
    let length = deepest.as_os_str().len();
    anyhow::ensure!(
        length <= crate::paths::SUN_PATH_MAX,
        "the runtime directory is too deep for the namespace pool's sockets: {length} bytes, \
         limit {} (sockaddr_un.sun_path)\n  {}\n\
         Shorten the runtime directory's base (FCVM_RUNTIME_DIR or paths.runtime_dir), or \
         the data directory when no base is set.",
        crate::paths::SUN_PATH_MAX,
        deepest.display()
    );
    Ok(())
}

/// Destroy a stopping pool's namespaces within `budget`: one batch every
/// [`DESTROY_SPACING`], each batch as large as what is left needs to finish by the budget's
/// end, and everything left in one batch once it has passed. The spacing keeps each of the
/// kernel's cleanup batches to the namespaces of one of ours, as the serial destroy of a
/// serving pool does with one namespace (a batch holds `rtnl_mutex` for every namespace in
/// it); a serial drain of a large pool takes slots x (destroy + 50 ms), minutes for
/// thousands, and whatever stops the pool kills it first and leaves every namespace to the
/// kernel at once.
async fn drain(mut left: Vec<Namespace>, budget: Duration) {
    let deadline = tokio::time::Instant::now() + budget;
    while !left.is_empty() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let batch = batch_size(left.len(), remaining);
        let this: Vec<Namespace> = left.drain(..batch).collect();
        futures_util::future::join_all(this.into_iter().map(Namespace::destroy)).await;
        if !left.is_empty() {
            tokio::time::sleep(DESTROY_SPACING).await;
        }
    }
}

/// How many of `left` namespaces to destroy now, with `remaining` of the stop budget: an
/// even share of the batches that still fit, each followed by [`DESTROY_SPACING`].
fn batch_size(left: usize, remaining: Duration) -> usize {
    let batches = (remaining.as_millis() / DESTROY_SPACING.as_millis()).max(1) as usize;
    left.div_ceil(batches).clamp(1, left.max(1))
}

/// Stop the pool: no namespace is lent or built from here on, each slot's task hands its
/// namespace over and ends (one that was building finishes the build first), and the
/// namespaces are destroyed within `budget` ([`drain`]).
async fn stop(pool: &Pool, tasks: Vec<tokio::task::JoinHandle<()>>, budget: Duration) {
    let budget = budget.min(Duration::from_secs(MAX_STOP_BUDGET_SECS));
    // The budget runs from here: the hand-off below (a destroy already in progress, a
    // build already running) comes out of it, and the drain gets what is left.
    let deadline = tokio::time::Instant::now() + budget;
    pool.stop.send_replace(true);
    for task in tasks {
        let _ = task.await;
    }
    let retired = std::mem::take(&mut *pool.retired.borrow_mut());
    let destroyed = retired.len();
    drain(
        retired,
        deadline.saturating_duration_since(tokio::time::Instant::now()),
    )
    .await;
    pool.counters.borrow_mut().destroys += destroyed as u64;
}

/// Where a pool logs why it serves nothing: it waits for another's lock, or its builds fail.
/// Apart from its other lines, which can be one per slot.
const NOTICE_TARGET: &str = "fcvm::netpool::notice";

/// The log filter of a pool whose output goes into its parent's log: why it serves nothing or
/// exits ([`NOTICE_TARGET`] and errors), and no line per slot.
pub const SUPERVISED_LOG: &str = "error,fcvm::netpool::notice=warn";

/// Why a pool that was refused its lock with `errno` ends, or `None` when it waits: only another
/// pool's lock is worth waiting for.
fn lock_refusal(path: &Path, errno: nix::errno::Errno, wait: bool) -> Option<anyhow::Error> {
    if errno != nix::errno::Errno::EWOULDBLOCK {
        return Some(anyhow::anyhow!("locking {}: {errno}", path.display()));
    }
    (!wait).then(|| {
        anyhow::anyhow!(
            "another pool serves this data directory for this user ({}: {errno})",
            path.display()
        )
    })
}

/// Take the lock a pool holds for its life. When another pool holds it, fail, or with `wait`
/// block until that pool has exited; no signal handler is installed yet, so SIGTERM ends a pool
/// that waits.
fn take_lock(path: &Path, wait: bool) -> Result<nix::fcntl::Flock<std::fs::File>> {
    use nix::fcntl::{Flock, FlockArg};
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let (file, errno) = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => return Ok(lock),
        Err(held) => held,
    };
    if let Some(refusal) = lock_refusal(path, errno, wait) {
        return Err(refusal);
    }
    warn!(target: NOTICE_TARGET, lock = %path.display(), "waiting for the pool that serves this data directory to stop");
    Flock::lock(file, FlockArg::LockExclusive)
        .map_err(|(_, errno)| anyhow::anyhow!("locking {}: {errno}", path.display()))
}

/// Run a pool of `size` for this user and data directory until SIGTERM or
/// SIGINT, then destroy them within `stop_budget` ([`drain`]). A second signal ends the
/// process at once, and the kernel then kills every holder and pasta with it. With `wait` it
/// first waits for a pool that already serves them to stop.
pub async fn serve(
    size: Size,
    stack: RootlessStack,
    stop_budget: Duration,
    wait: bool,
) -> Result<()> {
    let Size { slots, ready } = size;
    anyhow::ensure!(
        0 < ready && ready <= slots,
        "a pool keeps at least one namespace ready, and no more than it has slots \
         ({ready} of {slots})"
    );
    let dir = proto::dir()?;
    check_socket_budget(&dir, slots)?;
    let _lock = take_lock(&proto::lock_path(&dir), wait)?;
    // What a killed pool left: its PID files. The lock says no other pool uses them.
    match std::fs::remove_dir_all(dir.join(proto::SLOTS_DIR)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("removing a previous pool's slot directories"),
    }
    // What the host is now: its IPv6 address probed afresh, and the key of a namespace
    // built with it. The first answer is what the pool starts building for.
    let probe = {
        let dir = dir.clone();
        move || match PastaNetwork::host_ipv6_now() {
            Ok(ipv6) => Some(Host {
                key: slot_network(String::new(), dir.clone(), stack, Some(ipv6.clone())).pool_key(),
                ipv6,
            }),
            Err(error) => {
                warn!(%error, "probing the host's IPv6 address failed");
                None
            }
        }
    };
    let host = host_probed(&probe).await?;
    let socket_path = proto::socket_path(&dir);
    let listener = listen(&socket_path)?;
    let pool = Rc::new(Pool::new(dir, stack, size, host, Box::new(probe), true));
    info!(slots, ready, socket = %socket_path.display(), key = %pool.host.borrow().key, "namespace pool starting");

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let tasks: Vec<_> = (0..slots as SlotId)
                .map(|slot| tokio::task::spawn_local(slot_task(pool.clone(), slot)))
                .collect();
            loop {
                tokio::select! {
                    accepted = accept(&listener) => match accepted {
                        Ok(connection) => {
                            tokio::task::spawn_local(answer(pool.clone(), connection));
                        }
                        Err(error) => {
                            // Out of descriptors, most likely, and the listener stays
                            // readable: without a pause this loop would spin on it.
                            warn!(%error, "accepting a pool connection");
                            tokio::time::sleep(ACCEPT_RETRY).await;
                        }
                    },
                    _ = sigterm.recv() => break,
                    _ = sigint.recv() => break,
                }
            }
            info!(budget = ?stop_budget, "namespace pool stopping: destroying its namespaces within the stop budget");
            // Stop listening before the drain: a clone that connects from here on is
            // refused at once and builds its own namespace, and one waiting in the backlog
            // sees the connection close.
            let _ = std::fs::remove_file(&socket_path);
            drop(listener);
            let drained = stop(&pool, tasks, stop_budget);
            tokio::select! {
                _ = drained => info!(stats = ?pool.stats(), "namespace pool stopped"),
                _ = sigterm.recv() => warn!("second signal: leaving the rest to the kernel"),
                _ = sigint.recv() => warn!("second signal: leaving the rest to the kernel"),
            }
        })
        .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pool directory whose last slot's control socket is one byte over `sockaddr_un`
    /// is refused, with the path and the setting to shorten; one at the limit is not.
    #[test]
    fn a_pool_directory_too_deep_for_its_sockets_is_refused() {
        let suffix = "/slots/9/pasta.ctl".len();
        let at_limit = PathBuf::from(format!(
            "/{}",
            "d".repeat(crate::paths::SUN_PATH_MAX - suffix - 1)
        ));
        check_socket_budget(&at_limit, 10).expect("a socket of exactly the limit fits");
        let over = PathBuf::from(format!(
            "/{}",
            "d".repeat(crate::paths::SUN_PATH_MAX - suffix)
        ));
        let error = check_socket_budget(&over, 10).expect_err("one byte over is refused");
        let text = format!("{error:#}");
        assert!(
            text.contains("FCVM_RUNTIME_DIR") && text.contains("pasta.ctl"),
            "{text}"
        );
        assert_eq!(
            deepest_socket(Path::new("/p"), 10),
            Path::new("/p/slots/9/pasta.ctl")
        );
    }

    #[test]
    fn a_supervised_pool_logs_its_notices_and_no_other_warning() {
        use tracing::Level;
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(SUPERVISED_LOG)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            assert!(tracing::enabled!(target: NOTICE_TARGET, Level::WARN));
            assert!(!tracing::enabled!(target: "fcvm::netpool::server", Level::WARN));
            assert!(tracing::enabled!(target: "fcvm::netpool::server", Level::ERROR));
        });
    }

    /// Collect what this thread logs under [`SUPERVISED_LOG`], a line at a time.
    fn supervised_log() -> (
        tracing::subscriber::DefaultGuard,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        #[derive(Clone)]
        struct Lines(tokio::sync::mpsc::UnboundedSender<String>);
        impl std::io::Write for Lines {
            fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.send(String::from_utf8_lossy(line).into_owned());
                Ok(line.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (written, lines) = tokio::sync::mpsc::unbounded_channel();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(SUPERVISED_LOG)
            .with_ansi(false)
            .with_writer(move || Lines(written.clone()))
            .finish();
        (tracing::subscriber::set_default(subscriber), lines)
    }

    fn failures_in(line: &str) -> u64 {
        let count = line.split("failures=").nth(1).expect("a count");
        count.split_whitespace().next().unwrap().parse().unwrap()
    }

    /// A pool none of whose builds succeeds says so in its parent's log, once at the first
    /// failure and then once a minute with a count. The clock is paused, so the minute is the
    /// slots' own retries going by.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn failing_builds_are_reported_once_a_minute_with_a_count() {
        let (_logging, mut lines) = supervised_log();
        // Every build fails at its first step: the pool's directory is a file.
        let file = tempfile::NamedTempFile::new().unwrap();
        let (pool, _host) = test_pool(file.path(), 3, fixed_host("key"));
        let mut reported = Vec::new();
        tokio::task::LocalSet::new()
            .run_until(async {
                let slots = spawn_slots(&pool, 3);
                while reported.len() < 3 {
                    let line = tokio::time::timeout(10 * BUILD_FAILURE_REPORT, lines.recv())
                        .await
                        .expect("the failing builds were not reported")
                        .unwrap();
                    assert!(line.contains("building pooled namespaces fails"), "{line}");
                    reported.push((tokio::time::Instant::now(), failures_in(&line)));
                }
                slots.iter().for_each(|slot| slot.abort());
            })
            .await;
        assert_eq!(reported[0].1, 1, "the first failure is reported at once");
        for pair in reported.windows(2) {
            let apart = pair[1].0 - pair[0].0;
            assert!(
                apart >= BUILD_FAILURE_REPORT,
                "reported again after {apart:?}"
            );
            // Three slots, each retrying a second after it failed.
            let failures = pair[1].1;
            assert!(
                (170..=190).contains(&failures),
                "{failures} failures in {apart:?}"
            );
        }
    }

    /// Failures that no line has counted are reported by the build that succeeds after them, and
    /// are not left for the next failure's line.
    #[tokio::test(flavor = "current_thread")]
    async fn a_build_that_succeeds_reports_the_failures_before_it() {
        let (_logging, mut lines) = supervised_log();
        let dir = tempfile::tempdir().unwrap();
        let (pool, _host) = test_pool(dir.path(), 1, fixed_host("key"));
        for _ in 0..3 {
            pool.build_failed(0, &anyhow::anyhow!("no namespace"));
        }
        assert_eq!(failures_in(&lines.try_recv().unwrap()), 1);
        assert!(lines.try_recv().is_err(), "a second line within the minute");

        tokio::task::LocalSet::new()
            .run_until(async {
                let slots = spawn_slots(&pool, 1);
                wait_until(&pool, "a namespace", |stats| stats.builds == 1).await;
                let line = lines.try_recv().expect("the failures were not reported");
                assert!(line.contains("built after failed builds"), "{line}");
                assert_eq!(failures_in(&line), 2);
                assert_eq!(pool.build_failures.get(), 0);
                stop(&pool, slots, Duration::ZERO).await;
            })
            .await;
    }

    #[test]
    fn a_lock_error_is_not_taken_for_another_pool() {
        use nix::errno::Errno;
        let refusal = |errno, wait| {
            lock_refusal(Path::new("/p/pool.lock"), errno, wait).map(|e| e.to_string())
        };
        for wait in [false, true] {
            assert_eq!(
                refusal(Errno::ENOLCK, wait),
                Some(format!("locking /p/pool.lock: {}", Errno::ENOLCK))
            );
        }
        assert!(refusal(Errno::EWOULDBLOCK, false)
            .unwrap()
            .starts_with("another pool serves this data directory"));
        assert_eq!(refusal(Errno::EWOULDBLOCK, true), None);
    }

    /// The check runs before the pool starts anything: before its lock, its socket and
    /// its slots, so a too-deep directory ends `serve` instead of a pool nobody can reach.
    #[test]
    fn serve_checks_the_socket_budget_before_it_starts() {
        let source = include_str!("server.rs");
        let serve = source.split_once("pub async fn serve(").expect("serve").1;
        let check = serve
            .find("check_socket_budget(&dir, slots)?")
            .expect("serve checks the budget");
        let lock = serve
            .find("proto::lock_path(&dir)")
            .expect("serve takes the lock");
        let listen = serve.find("listen(&socket_path)").expect("serve listens");
        assert!(
            check < lock && check < listen,
            "the budget is checked first"
        );
    }

    /// A claim that reaches a namespace's task together with the pool's stop is refused,
    /// not granted and then revoked: the claimer's connection closes with nothing sent on
    /// it. The offer and the stop are both made ready between two polls of `lend`, which
    /// is the one schedule where its `biased` select takes the offer of a stopping pool.
    #[tokio::test(flavor = "current_thread")]
    async fn a_claim_that_arrives_with_the_stop_is_refused_not_granted() {
        let scratch = tempfile::tempdir().unwrap();
        // Without pasta, a setup asset the unit lanes do not have: nothing here needs it.
        let mut namespace = Namespace::build_with(
            scratch.path().join("slot"),
            "stop-claim".into(),
            RootlessStack::Pasta,
            false,
        )
        .await
        .expect("building a namespace as the pool does");
        let pool = test_pool(scratch.path(), 1, fixed_host("stop-claim")).0;
        assert!(pool.table.borrow_mut().start_build(0));
        pool.table.borrow_mut().built(0).unwrap();
        let (claimer, pools_end) = netns_agent::channel().unwrap();
        let reason = {
            let lending = lend(&pool, 0, &mut namespace);
            tokio::pin!(lending);
            // One poll: `lend` registers its offer and waits.
            tokio::select! {
                biased;
                reason = &mut lending => panic!("lend ended before a claim: {reason}"),
                _ = std::future::ready(()) => {}
            }
            let claimed = pool
                .table
                .borrow_mut()
                .claim()
                .expect("the ready namespace");
            let offer = pool
                .offers
                .borrow_mut()
                .remove(&claimed.slot)
                .expect("the namespace's offer");
            assert!(offer
                .send(Offer {
                    connection: pools_end,
                    claimed,
                })
                .is_ok());
            pool.stop.send_replace(true);
            lending.await
        };
        assert_eq!(reason, "the pool is stopping");
        assert_eq!(
            pool.counters.borrow().grants,
            0,
            "a stopping pool granted a namespace"
        );
        assert!(
            matches!(proto::receive(&claimer), Ok(None)),
            "the claimer was sent something before its connection closed"
        );
        namespace.destroy().await;
    }

    /// What a test pool's host is: no IPv6 address and `key`.
    fn fixed_host(key: &str) -> Rc<RefCell<Host>> {
        Rc::new(RefCell::new(Host {
            ipv6: None,
            key: key.to_string(),
        }))
    }

    /// A pool of `slots` in `dir` whose probe answers what `host` holds, building without
    /// pasta (a setup asset the unit lanes do not have), and the host to change.
    fn test_pool(
        dir: &Path,
        slots: usize,
        host: Rc<RefCell<Host>>,
    ) -> (Rc<Pool>, Rc<RefCell<Host>>) {
        test_pool_on(RootlessStack::Pasta, dir, slots, host)
    }

    /// [`test_pool`] on `stack`. Only a TUN namespace passes its reset here: pasta's asks the
    /// pasta that a test pool does not start.
    fn test_pool_on(
        stack: RootlessStack,
        dir: &Path,
        slots: usize,
        host: Rc<RefCell<Host>>,
    ) -> (Rc<Pool>, Rc<RefCell<Host>>) {
        let probe = {
            let host = host.clone();
            Box::new(move || Some(host.borrow().clone())) as Box<dyn Fn() -> Option<Host>>
        };
        let first = host.borrow().clone();
        let pool = Rc::new(Pool::new(
            dir.to_path_buf(),
            stack,
            Size::fixed(slots),
            first,
            probe,
            false,
        ));
        (pool, host)
    }

    fn spawn_slots(pool: &Rc<Pool>, slots: usize) -> Vec<tokio::task::JoinHandle<()>> {
        (0..slots as SlotId)
            .map(|slot| tokio::task::spawn_local(slot_task(pool.clone(), slot)))
            .collect()
    }

    /// Wait until the pool's counters satisfy `reached`. One generous hang guard.
    async fn wait_until(pool: &Pool, what: &str, reached: impl Fn(&Stats) -> bool) -> Stats {
        let guard = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            let stats = pool.stats();
            if reached(&stats) {
                return stats;
            }
            assert!(
                std::time::Instant::now() < guard,
                "the pool never had {what}: {stats:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Claim from `pool` with `key` as a clone does, over a connection of its own, and
    /// return the connection (the lease, when granted) and the reply.
    async fn claim(pool: &Rc<Pool>, key: &str) -> (UnixStream, Reply) {
        let (client, pools_end) = netns_agent::channel().unwrap();
        pools_end.set_nonblocking(true).unwrap();
        client.set_nonblocking(true).unwrap();
        tokio::task::spawn_local(answer(pool.clone(), pools_end));
        let request = serde_json::to_vec(&Request::Claim {
            key: key.to_string(),
        })
        .unwrap();
        proto::send(&client, &request, &[]).unwrap();
        let client = proto::watch(client).unwrap();
        let (message, _fds) = loop {
            let mut ready = client.readable().await.unwrap();
            match ready.try_io(|connection| proto::receive(connection.get_ref())) {
                Ok(received) => break received.unwrap().expect("the pool closed the connection"),
                Err(_would_block) => continue,
            }
        };
        (
            client.into_inner(),
            serde_json::from_slice(&message).unwrap(),
        )
    }

    /// Hold the reset of a pool's one namespace at its start: lend it, take every reset
    /// permit, end the lease and wait for the namespace to be in reset.
    async fn hold_a_reset<'a>(pool: &'a Rc<Pool>, key: &str) -> tokio::sync::SemaphorePermit<'a> {
        wait_until(pool, "a ready namespace", |s| s.ready == 1).await;
        let (lease, reply) = claim(pool, key).await;
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        let held = pool.resets.acquire_many(RESET_CONCURRENCY as u32).await;
        drop(lease);
        wait_until(pool, "a namespace in reset", |s| s.resetting == 1).await;
        held.unwrap()
    }

    /// A pool that keeps two free builds one for each that is lent, up to its slots, and
    /// destroys one that comes back when more than twice as many are free.
    #[tokio::test(flavor = "current_thread")]
    async fn a_lent_namespace_is_replaced_and_a_surplus_one_destroyed() {
        let scratch = tempfile::tempdir().unwrap();
        let (mut pool, _host) =
            test_pool_on(RootlessStack::Tun, scratch.path(), 7, fixed_host("keep"));
        Rc::get_mut(&mut pool).unwrap().table = RefCell::new(Table::new(7, 2));
        tokio::task::LocalSet::new()
            .run_until(async {
                let tasks = spawn_slots(&pool, 7);
                wait_until(&pool, "two free", |s| (s.ready, s.idle) == (2, 5)).await;
                let mut leases = Vec::new();
                for lent in 1..=5 {
                    let (lease, reply) = claim(&pool, "keep").await;
                    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
                    leases.push(lease);
                    wait_until(&pool, "its replacement", |s| {
                        (s.leased, s.ready) == (lent, 2)
                    })
                    .await;
                }
                assert_eq!(pool.stats().builds, 7);
                drop(leases);
                let after = wait_until(&pool, "the surplus destroyed", |s| {
                    s.destroys == 3 && s.ready + s.idle == 7
                })
                .await;
                assert_eq!((after.ready, after.builds), (4, 7));
                stop(&pool, tasks, Duration::ZERO).await;
            })
            .await;
    }

    /// A claim that finds no free namespace and one being reset gets that one when its reset
    /// is done, and is not told to build its own (#3009). A second claim, with no namespace
    /// on its way, is refused at once.
    #[tokio::test(flavor = "current_thread")]
    async fn a_claim_waits_for_a_namespace_that_is_being_reset() {
        let scratch = tempfile::tempdir().unwrap();
        let (pool, _host) = test_pool_on(RootlessStack::Tun, scratch.path(), 1, fixed_host("wait"));
        tokio::task::LocalSet::new()
            .run_until(async {
                let tasks = spawn_slots(&pool, 1);
                let held = hold_a_reset(&pool, "wait").await;
                let waiting = claim(&pool, "wait");
                tokio::pin!(waiting);
                tokio::select! {
                    (_, reply) = &mut waiting => panic!("answered before the reset: {reply:?}"),
                    _ = wait_until(&pool, "a waiting claim", |s| s.waiting == 1) => {}
                }
                let (_, second) = claim(&pool, "wait").await;
                assert!(matches!(second, Reply::Miss { .. }), "{second:?}");
                assert_eq!(pool.stats().waiting, 1, "the first claim still waits");

                drop(held);
                let (_lease, reply) = waiting.await;
                let Reply::Ok(grant) = reply else {
                    panic!("the claim was refused: {reply:?}")
                };
                assert_eq!(grant.generation, 2, "the namespace that was being reset");
                let stats = pool.stats();
                assert_eq!(
                    (stats.waiting, stats.waited_grants, stats.misses),
                    (0, 1, 1)
                );
                stop(&pool, tasks, Duration::ZERO).await;
            })
            .await;
    }

    /// The wait is bounded: a claim whose namespace is not reset in [`CLAIM_WAIT`] is refused
    /// and builds its own, and so is one whose pool stops, at once.
    #[tokio::test(flavor = "current_thread")]
    async fn a_claim_stops_waiting_at_its_bound_and_when_the_pool_stops() {
        let scratch = tempfile::tempdir().unwrap();
        let (pool, _host) =
            test_pool_on(RootlessStack::Tun, scratch.path(), 1, fixed_host("bound"));
        tokio::task::LocalSet::new()
            .run_until(async {
                let tasks = spawn_slots(&pool, 1);
                let held = hold_a_reset(&pool, "bound").await;
                let asked = std::time::Instant::now();
                let (_, reply) = claim(&pool, "bound").await;
                assert!(matches!(reply, Reply::Miss { .. }), "{reply:?}");
                assert!(asked.elapsed() >= CLAIM_WAIT, "{:?}", asked.elapsed());
                assert_eq!((pool.stats().waiting, pool.stats().resetting), (0, 1));

                let waiting = claim(&pool, "bound");
                tokio::pin!(waiting);
                tokio::select! {
                    (_, reply) = &mut waiting => panic!("answered before the stop: {reply:?}"),
                    _ = wait_until(&pool, "a waiting claim", |s| s.waiting == 1) => {}
                }
                pool.stop.send_replace(true);
                let (_, Reply::Miss { reason }) = waiting.await else {
                    panic!("a stopping pool lent a namespace")
                };
                assert_eq!(reason, "the pool is stopping");
                drop(held);
                stop(&pool, tasks, Duration::ZERO).await;
            })
            .await;
    }

    /// A clone killed while its claim waits leaves the queue: the namespace is reset, stays
    /// in the pool and goes to the next claim.
    #[tokio::test(flavor = "current_thread")]
    async fn a_claimer_that_leaves_while_it_waits_costs_no_namespace() {
        let scratch = tempfile::tempdir().unwrap();
        let (pool, _host) = test_pool_on(RootlessStack::Tun, scratch.path(), 1, fixed_host("gone"));
        tokio::task::LocalSet::new()
            .run_until(async {
                let tasks = spawn_slots(&pool, 1);
                let held = hold_a_reset(&pool, "gone").await;
                {
                    let waiting = claim(&pool, "gone");
                    tokio::pin!(waiting);
                    tokio::select! {
                        (_, reply) = &mut waiting => panic!("answered: {reply:?}"),
                        _ = wait_until(&pool, "a waiting claim", |s| s.waiting == 1) => {}
                    }
                }
                wait_until(&pool, "no waiting claim", |s| s.waiting == 0).await;
                assert_eq!(pool.stats().resetting, 1);
                drop(held);
                wait_until(&pool, "the namespace back", |s| s.ready == 1).await;
                let (_lease, reply) = claim(&pool, "gone").await;
                assert!(
                    matches!(&reply, Reply::Ok(grant) if grant.generation == 2),
                    "{reply:?}"
                );
                assert_eq!(pool.stats().destroys, 0);
                stop(&pool, tasks, Duration::ZERO).await;
            })
            .await;
    }

    /// A pool whose host changes (its IPv6 address, a resolver file, the invoking user)
    /// builds for the host as it is now: the first claim for the new key finds the host
    /// changed, every namespace built for the old host is destroyed (a ready one at once, a
    /// lent one when its lease ends), and the pool then lends to clones of the new host and
    /// to none of the old. A pool that kept its old namespaces refuses every clone started
    /// after the change for as long as it runs.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pool_whose_host_changes_rebuilds_for_the_new_host() {
        let scratch = tempfile::tempdir().unwrap();
        let (pool, host) = test_pool(scratch.path(), 2, fixed_host("host-before"));
        tokio::task::LocalSet::new()
            .run_until(async {
                let tasks = spawn_slots(&pool, 2);
                wait_until(&pool, "two ready namespaces", |s| s.ready == 2).await;
                let (lease, reply) = claim(&pool, "host-before").await;
                assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");

                *host.borrow_mut() = Host {
                    ipv6: Some("2001:db8::1".to_string()),
                    key: "host-after".to_string(),
                };
                let (_, first) = claim(&pool, "host-after").await;
                assert!(
                    matches!(first, Reply::Miss { .. }),
                    "nothing was built for the new host yet: {first:?}"
                );
                drop(lease);
                let rebuilt = wait_until(&pool, "both namespaces built again", |s| {
                    s.builds == 4 && s.ready == 2
                })
                .await;
                assert_eq!(rebuilt.destroys, 2, "{rebuilt:?}");
                assert_eq!(pool.epoch(), 1);

                let (_lease, granted) = claim(&pool, "host-after").await;
                assert!(
                    matches!(granted, Reply::Ok(_)),
                    "the pool lent nothing after the host changed: {granted:?}"
                );
                let (_, old) = claim(&pool, "host-before").await;
                assert!(matches!(old, Reply::Miss { .. }), "{old:?}");
                stop(&pool, tasks, Duration::ZERO).await;
            })
            .await;
    }

    /// A stopping pool destroys its namespaces, lent and ready, within its stop budget,
    /// and every holder is gone after. The clock is paused once the namespaces are built,
    /// so the time measured is the pool's own waits (`DESTROY_SPACING`), not the host's
    /// speed: 24 namespaces destroyed one at a time, 50 ms apart, take 1.2 s against a
    /// budget of 0.3 s.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stopping_pool_destroys_its_namespaces_within_its_budget() {
        const SLOTS: usize = 24;
        const BUDGET: Duration = Duration::from_millis(300);
        let scratch = tempfile::tempdir().unwrap();
        let (pool, _host) = test_pool(scratch.path(), SLOTS, fixed_host("stop-budget"));
        tokio::task::LocalSet::new()
            .run_until(async {
                let tasks = spawn_slots(&pool, SLOTS);
                wait_until(&pool, "every namespace ready", |s| s.ready == SLOTS).await;
                let mut leases = Vec::new();
                for _ in 0..4 {
                    let (lease, reply) = claim(&pool, "stop-budget").await;
                    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
                    leases.push(lease);
                }
                wait_until(&pool, "four leases", |s| s.leased == 4).await;
                // This test process's children are the namespaces' holders. They are found
                // by the parent PID in each process's `stat`: a kernel built without
                // CONFIG_PROC_CHILDREN has no `/proc/<pid>/task/<tid>/children` (#2605).
                let me = std::process::id();
                let holders: Vec<u32> = std::fs::read_dir("/proc")
                    .unwrap()
                    .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
                    .filter(|&pid| crate::uffd::failure::parent_pid(pid) == Some(me))
                    .collect();
                assert!(holders.len() >= SLOTS, "holders: {holders:?}");

                tokio::time::pause();
                let started = tokio::time::Instant::now();
                stop(&pool, tasks, BUDGET).await;
                let took = started.elapsed();
                tokio::time::resume();
                assert!(
                    took <= BUDGET + DESTROY_SPACING,
                    "the stop took {took:?} against a budget of {BUDGET:?}"
                );
                assert_eq!(pool.stats().destroys, SLOTS as u64);
                // A destroy kills its holder and reaps it, so none is left even as a zombie.
                for holder in holders {
                    assert!(
                        !Path::new(&format!("/proc/{holder}")).exists(),
                        "holder {holder} outlived the stop"
                    );
                }
                drop(leases);
            })
            .await;
    }

    /// Slots whose namespaces a rekey sent to wait for their serial destroy are already
    /// queued when the stop begins. They hand their namespaces to the budgeted drain instead
    /// of destroying them one at a time, 50 ms apart: 24 of them destroyed serially take
    /// 1.2 s against a budget of 0.3 s. The clock is paused, so the time measured is the
    /// pool's own waits.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stop_with_destroys_queued_by_a_rekey_stays_within_its_budget() {
        const SLOTS: usize = 24;
        const BUDGET: Duration = Duration::from_millis(300);
        let scratch = tempfile::tempdir().unwrap();
        let (pool, _host) = test_pool(scratch.path(), SLOTS, fixed_host("queued-destroys"));
        tokio::task::LocalSet::new()
            .run_until(async {
                let tasks = spawn_slots(&pool, SLOTS);
                wait_until(&pool, "every namespace ready", |s| s.ready == SLOTS).await;
                tokio::time::pause();
                pool.rekey(Host {
                    ipv6: None,
                    key: "queued-destroys-after".to_string(),
                });
                // Every task sees the new epoch and queues for the destroy turn: one holds
                // it, destroying, and the rest wait.
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                let started = tokio::time::Instant::now();
                stop(&pool, tasks, BUDGET).await;
                let took = started.elapsed();
                tokio::time::resume();
                assert!(
                    took <= BUDGET + 2 * DESTROY_SPACING,
                    "the stop took {took:?} against a budget of {BUDGET:?}"
                );
                assert_eq!(pool.stats().destroys, SLOTS as u64);
            })
            .await;
    }

    /// A child process stopped with SIGSTOP. Dropping this continues it, on a panic too.
    struct Stopped(libc::pid_t);

    impl Stopped {
        /// Stop `pid`, a child of this process that has not been waited for, and return once
        /// it has stopped.
        fn child(pid: u32) -> Self {
            let pid = pid as libc::pid_t;
            // SAFETY: the PID is an unreaped child's, so it is no other process's.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
            let stopped = Self(pid);
            // SAFETY: an all-zero siginfo_t is valid, and waitid fills it in. WNOWAIT leaves
            // the state to the runtime, which reaps the child when it exits.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let options = libc::WSTOPPED | libc::WEXITED | libc::WNOWAIT;
            assert_eq!(
                unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) },
                0,
                "{}",
                std::io::Error::last_os_error()
            );
            assert_eq!(info.si_code, libc::CLD_STOPPED, "the child exited");
            stopped
        }
    }

    impl Drop for Stopped {
        fn drop(&mut self) {
            // SAFETY: as in `child`; the test keeps the child unreaped while this lives.
            unsafe { libc::kill(self.0, libc::SIGCONT) };
        }
    }

    /// A claim that is being adopted when the host changes is refused: the grant is not
    /// sent, the claimer's connection closes (it builds its own namespace) and the
    /// namespace is given up. The rekey lands while `grant` waits for the holder, which is
    /// stopped until then: it is a process of its own, and could answer within the one poll
    /// that asks it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_claim_adopted_while_the_host_changes_is_refused_not_granted() {
        let scratch = tempfile::tempdir().unwrap();
        let mut namespace = Namespace::build_with(
            scratch.path().join("slot"),
            "rekey-grant".into(),
            RootlessStack::Pasta,
            false,
        )
        .await
        .expect("building a namespace as the pool does");
        let pool = test_pool(scratch.path(), 1, fixed_host("rekey-grant")).0;
        assert!(pool.table.borrow_mut().start_build(0));
        pool.table.borrow_mut().built(0).unwrap();
        let (claimer, pools_end) = netns_agent::channel().unwrap();
        claimer.set_nonblocking(true).unwrap();
        let claimer = proto::watch(claimer).unwrap();
        let holder_pid = namespace.holder_pid;
        let reason = {
            let lending = lend(&pool, 0, &mut namespace);
            tokio::pin!(lending);
            // One poll: `lend` registers its offer and waits.
            tokio::select! {
                biased;
                reason = &mut lending => panic!("lend ended before a claim: {reason}"),
                _ = std::future::ready(()) => {}
            }
            let claimed = pool
                .table
                .borrow_mut()
                .claim()
                .expect("the ready namespace");
            let offer = pool
                .offers
                .borrow_mut()
                .remove(&claimed.slot)
                .expect("the namespace's offer");
            let holder = Stopped::child(holder_pid);
            assert!(offer
                .send(Offer {
                    connection: pools_end,
                    claimed,
                })
                .is_ok());
            // One poll: `lend` takes the offer, passes its checks and waits in `grant`
            // for the holder to answer, which the holder does not do while it is stopped.
            tokio::select! {
                biased;
                reason = &mut lending => panic!("lend ended before the rekey: {reason}"),
                _ = std::future::ready(()) => {}
            }
            pool.rekey(Host {
                ipv6: None,
                key: "rekey-grant-after".to_string(),
            });
            drop(holder);
            tokio::select! {
                biased;
                reason = &mut lending => reason,
                _ = claimer.readable() => panic!("a grant for the old host was sent"),
            }
        };
        assert!(reason.contains("host changed"), "{reason}");
        assert_eq!(pool.counters.borrow().grants, 0);
        assert!(
            matches!(proto::receive(claimer.get_ref()), Ok(None)),
            "the claimer was sent something before its connection closed"
        );
        namespace.destroy().await;
    }

    /// A stop budget too large for the clock to add is not a panic: the stop is bounded by
    /// the largest budget the pool takes.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stop_budget_beyond_the_clock_does_not_panic() {
        let scratch = tempfile::tempdir().unwrap();
        let (pool, _host) = test_pool(scratch.path(), 1, fixed_host("huge-budget"));
        stop(&pool, Vec::new(), Duration::from_secs(u64::MAX)).await;
    }

    /// A slot that is waiting for its turn to build when the pool stops builds nothing:
    /// only the builds already running finish, and are destroyed with the rest. Before,
    /// every waiting slot built a namespace after the stop only to destroy it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stopping_pool_starts_no_build() {
        const SLOTS: usize = 3 * BUILD_CONCURRENCY;
        let scratch = tempfile::tempdir().unwrap();
        let (pool, _host) = test_pool(scratch.path(), SLOTS, fixed_host("stop-build"));
        tokio::task::LocalSet::new()
            .run_until(async {
                let tasks = spawn_slots(&pool, SLOTS);
                // Every task runs once: BUILD_CONCURRENCY of them hold a permit and build,
                // the rest wait for one.
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(pool.builds.available_permits(), 0);
                stop(&pool, tasks, Duration::ZERO).await;
                let stats = pool.stats();
                assert!(
                    stats.builds <= BUILD_CONCURRENCY as u64,
                    "{} namespaces were built, {BUILD_CONCURRENCY} were building when the \
                     pool stopped",
                    stats.builds
                );
                assert_eq!(stats.destroys, stats.builds);
            })
            .await;
    }

    /// The share of a stop budget each batch takes: everything at once with nothing left
    /// of it, one at a time when the budget holds a batch per namespace, an even share
    /// otherwise.
    #[test]
    fn a_stop_batch_is_an_even_share_of_what_the_budget_still_holds() {
        assert_eq!(batch_size(8000, Duration::from_secs(30)), 14);
        assert_eq!(batch_size(10, Duration::from_secs(30)), 1);
        assert_eq!(batch_size(10, Duration::ZERO), 10);
        assert_eq!(batch_size(10, Duration::from_millis(49)), 10);
        assert_eq!(batch_size(10, Duration::from_millis(100)), 5);
        assert_eq!(batch_size(1, Duration::ZERO), 1);
    }

    /// The pool has the host's address probed, with the probe's failure an error, before it
    /// makes its key: a key from a failed probe would say the host has no IPv6 address for
    /// the pool's life.
    #[test]
    fn the_pool_probes_the_host_before_it_makes_its_key() {
        let source = include_str!("server.rs");
        let start = source.find("pub async fn serve(").unwrap();
        let body = &source[start..];
        // The key is made from a probe of the host that answered, and the pool's first
        // host is the probe's answer, retried; none is made from what a failed probe said.
        let probe = body.find("let probe = {").expect("no probe");
        let fresh = body
            .find("PastaNetwork::host_ipv6_now()")
            .expect("no fresh probe");
        let key = body.find(".pool_key()").expect("no key");
        let probed = body
            .find("let host = host_probed(&probe).await?;")
            .expect("the first host is not a probe that answered");
        let listens = body.find("listen(&socket_path)").expect("serve listens");
        assert!(probe < fresh && fresh < key && key < probed && probed < listens);
        let retried = &source[source.find("async fn host_probed(").unwrap()..];
        assert!(retried[..retried.find("\nfn listen(").unwrap()].contains("HOST_PROBE_TRIES"));
    }

    /// A clone asks for the key of the pool built on its own stack: a TUN-stack clone's key
    /// is a TUN pool's, and never a pasta pool's.
    #[test]
    fn a_clone_asks_for_the_pool_of_its_own_stack() {
        let dir = std::path::PathBuf::from("/nonexistent/pool");
        let clone = |stack| {
            let network = PastaNetwork::new("vm-test".into(), "tap-fc".into(), Vec::new())
                .with_restore_mode()
                .with_pooling(true);
            match stack {
                RootlessStack::Pasta => network,
                RootlessStack::Tun => network.with_tun_stack(),
            }
        };
        let pool = |stack| slot_network(String::new(), dir.clone(), stack, None).pool_key();
        assert_eq!(
            clone(RootlessStack::Tun).pool_key(),
            pool(RootlessStack::Tun)
        );
        assert_eq!(
            clone(RootlessStack::Pasta).pool_key(),
            pool(RootlessStack::Pasta)
        );
        assert_ne!(pool(RootlessStack::Tun), pool(RootlessStack::Pasta));
    }

    /// The clone a TUN namespace is lent to gets the TUN through its own channel to the
    /// holder, and finds in it nothing the namespace routed out before the lease: a
    /// datagram left in the TUN's queue would otherwise go out from the next clone's
    /// forwarder, as if its guest had sent it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_lessee_gets_the_tun_with_nothing_left_in_it() {
        let scratch = tempfile::tempdir().unwrap();
        let namespace = Namespace::build_with(
            scratch.path().join("tun"),
            "tun-lessee".into(),
            RootlessStack::Tun,
            true,
        )
        .await
        .expect("building a TUN namespace as the pool does");
        // A datagram the namespace routes out through the TUN, which nothing reads.
        let away: std::net::IpAddr = "192.0.2.1".parse().unwrap();
        let socket = namespace.agent.udp_socket(&away).await.unwrap();
        socket.send_to(b"left", (away, 9)).await.unwrap();

        let (lessee, adopted) = netns_agent::channel().unwrap();
        namespace.agent.adopt(&adopted).await.unwrap();
        drop(adopted);
        let lessee = netns_agent::Client::new(lessee).unwrap();
        let tun = lessee
            .tun()
            .await
            .expect("the TUN, asked for on the lessee's channel");
        let mut ready = libc::pollfd {
            fd: tun.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd, and a timeout of zero: the call returns at once.
        let waiting = unsafe { libc::poll(&mut ready, 1, 0) };
        assert_eq!(
            waiting, 0,
            "the lessee's TUN holds a packet from before the lease"
        );
        namespace.destroy().await;
    }

    /// The pool runs no forwarder for a TUN namespace (the clone it is lent to runs its
    /// own), and the reset after a lease leaves the namespace as it was built.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pooled_tun_namespace_resets_to_its_build() {
        let scratch = tempfile::tempdir().unwrap();
        let mut namespace = Namespace::build_with(
            scratch.path().join("tun"),
            "tun-reset".into(),
            RootlessStack::Tun,
            true,
        )
        .await
        .expect("building a TUN namespace as the pool does");
        assert!(
            !namespace.network.is_forwarding(),
            "the pool started a forwarder"
        );
        namespace.reset().await.expect("resetting after a lease");
        assert!(
            !namespace.network.is_forwarding(),
            "the reset started a forwarder"
        );
        namespace.destroy().await;
    }

    /// The kernel adds an IPv6 address's local route after the address: the fingerprint a
    /// namespace is held to is the one that has both, or its first reset destroys it (#3047).
    #[tokio::test(flavor = "current_thread")]
    async fn a_build_is_fingerprinted_once_its_ipv6_address_has_its_route() {
        let early = "addr br0 10.0.2.1/32 scope=0\naddr br0 fd00::1/128 scope=0\n";
        let settled =
            format!("{early}route table=255 fd00::1/128 via=- dev=br0 type=2 proto=2 scope=0\n");
        let mut readings = [early.to_string(), early.to_string(), settled.clone()].into_iter();
        let built_as =
            settled_fingerprint(|| std::future::ready(Ok(readings.next().expect("a reading"))))
                .await
                .unwrap();
        assert_eq!(built_as, settled);
        assert_eq!(
            address_without_route("addr br0 10.0.2.1/24 scope=0\n"),
            None
        );
    }

    /// A pooled namespace is built by the code an unpooled clone's is, so the two read the
    /// same but for the TAP's name. This fails when the pool gets a build of its own.
    ///
    /// Neither side starts pasta: what is compared is the links, and pasta is a setup
    /// asset the unit lanes do not have.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pooled_namespace_reads_as_a_clones_own_would() {
        let scratch = tempfile::tempdir().unwrap();
        let pooled = Namespace::build_with(
            scratch.path().join("pooled"),
            "pooled-build".into(),
            RootlessStack::Pasta,
            false,
        )
        .await
        .expect("building a namespace as the pool does");

        let own_dir = scratch.path().join("own");
        std::fs::create_dir_all(&own_dir).unwrap();
        let (mut holder, holder_pid) = crate::commands::common::spawn_namespace_holder()
            .await
            .expect("spawning a clone's holder");
        let mut own = PastaNetwork::new("own-build".into(), "tap-own".into(), Vec::new())
            .with_pid_dir(own_dir)
            .with_restore_mode();
        own.build_namespace(holder_pid)
            .await
            .expect("building the links");
        // A bridge is created with a carrier and loses it once it has ports and none of
        // them forwards, which the kernel works out through its link watch some time after
        // the ports are added (0.1 to 2.1 s in six builds on an idle host). The clone's own
        // namespace has no attached TAP yet, so its bridge settles without one: read it
        // then, not during the time it still shows the carrier it was created with.
        let own_agent = netns_agent::client(holder_pid).unwrap();
        let settle_by = tokio::time::Instant::now() + Duration::from_secs(20);
        let own_fingerprint = loop {
            let now = own_agent
                .fingerprint("tap-own")
                .await
                .expect("fingerprinting the clone's own namespace");
            if !bridge_has_carrier(&now) {
                break now;
            }
            assert!(
                tokio::time::Instant::now() < settle_by,
                "the clone's own bridge kept a carrier with no attached port:\n{now}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        assert!(
            pooled.built_as.contains("link tap-pool "),
            "{}",
            pooled.built_as
        );
        assert!(
            pooled.built_as.contains("link pasta0 "),
            "{}",
            pooled.built_as
        );
        assert!(
            pooled.built_as.contains("addr br0 10.0.2.1/24"),
            "{}",
            pooled.built_as
        );
        // The one difference: the pooled TAP is attached from its build on, by its holder,
        // and has a carrier; a clone's own is attached when its VMM starts. Each bridge
        // follows its ports: the pooled one has a carrier, the clone's own has none.
        assert!(tap_flags(&pooled.built_as, proto::TAP) & CARRIER == CARRIER);
        assert!(tap_flags(&own_fingerprint, "tap-own") & CARRIER == 0);
        assert!(bridge_has_carrier(&pooled.built_as), "{}", pooled.built_as);
        assert!(!bridge_has_carrier(&own_fingerprint), "{own_fingerprint}");
        assert_eq!(
            comparable(&pooled.built_as, proto::TAP),
            comparable(&own_fingerprint, "tap-own"),
        );

        let _ = own.cleanup().await;
        let _ = holder.kill().await;
        netns_agent::forget(holder_pid);
        crate::companion::forget(holder_pid);
        pooled.destroy().await;
    }

    /// IFF_LOWER_UP: the flag of a link with a carrier that a fingerprint keeps.
    const CARRIER: u32 = 0x1_0000;

    /// The flags on a fingerprint's `link` line, when it is one.
    fn link_flags(line: &str) -> Option<u32> {
        let flags = line.strip_prefix("link ")?.split("flags=0x").nth(1)?;
        u32::from_str_radix(flags.split_whitespace().next()?, 16).ok()
    }

    /// Whether a fingerprint's bridge shows a carrier.
    fn bridge_has_carrier(fingerprint: &str) -> bool {
        let bridge = fingerprint
            .lines()
            .find(|line| line.ends_with("kind=bridge"))
            .unwrap_or_else(|| panic!("no bridge: {fingerprint}"));
        link_flags(bridge).unwrap() & CARRIER != 0
    }

    /// The flags on the fingerprint's line for the link `tap`.
    fn tap_flags(fingerprint: &str, tap: &str) -> u32 {
        fingerprint
            .lines()
            .find(|line| line.starts_with(&format!("link {tap} ")))
            .and_then(link_flags)
            .unwrap_or_else(|| panic!("no link {tap}: {fingerprint}"))
    }

    /// A fingerprint with what differs between any two namespaces taken out: the VMM's
    /// TAP's name, the MAC the kernel drew for each TAP, whether the VMM's TAP has a
    /// carrier yet, and with it the bridge's, which follows its ports'.
    fn comparable(fingerprint: &str, tap: &str) -> String {
        let flags = tap_flags(fingerprint, tap);
        let mut text = fingerprint
            .replace(
                &format!("link {tap} flags={flags:#x} "),
                &format!("link {tap} flags={:#x} ", flags & !CARRIER),
            )
            .replace(tap, "TAP")
            .lines()
            .map(|line| match link_flags(line) {
                Some(flags) if line.ends_with("kind=bridge") => line.replacen(
                    &format!("flags={flags:#x} "),
                    &format!("flags={:#x} ", flags & !CARRIER),
                    1,
                ),
                _ => line.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        if fingerprint.ends_with('\n') {
            text.push('\n');
        }
        let drawn: Vec<(String, String)> = text
            .lines()
            .filter(|line| line.starts_with("link ") && line.ends_with("kind=tun"))
            .filter_map(|line| {
                let name = line.split_whitespace().nth(1)?;
                let mac = line.split("mac=").nth(1)?.split_whitespace().next()?;
                Some((mac.to_string(), format!("MAC-OF-{name}")))
            })
            .collect();
        assert_eq!(drawn.len(), 2, "two TAPs: {fingerprint}");
        for (mac, name) in drawn {
            text = text.replace(&mac, &name);
        }
        text
    }

    /// A claimer talks only to a pool that runs as its own user: the reply names namespaces
    /// it then enters.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pool_socket_served_by_another_user_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pool.sock");
        let _listener = listen(&path).unwrap();
        let connection = super::super::client::connect(&path)
            .unwrap()
            .expect("a listening socket");
        let own = nix::unistd::geteuid().as_raw();
        super::super::client::require_peer(&connection, own).unwrap();
        let refused = super::super::client::require_peer(&connection, own + 1).unwrap_err();
        assert!(
            format!("{refused:#}").contains("not by this user"),
            "{refused:#}"
        );
    }

    #[test]
    fn a_difference_names_what_left_and_what_came() {
        let built = "addr br0 10.0.2.1/24\nlink tap-pool flags=0x1003\n";
        let found = "addr br0 10.0.2.1/24\nlink tap-pool flags=0x11003\nroute 192.0.2.0/24\n";
        assert_eq!(
            difference(built, found),
            "- link tap-pool flags=0x1003\n+ link tap-pool flags=0x11003\n+ route 192.0.2.0/24"
        );
    }
}
