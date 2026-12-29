//! The GPU hosts, pages mode's host and the Starts host. The coordinator launches and terminates them
//! itself, from the launch templates of each host group ([`HostConfig`]): none while the
//! fleet is asleep, `awake_hosts` in all its regions together otherwise. Each group runs its
//! own [`run`] over the same power state, and lists, launches and terminates only its own
//! class's instances ([`HostClass`]), so its on-demand count and cap and its degraded
//! component are its own. Pages mode's host group is one host in one region, with an
//! on-demand cap of one; it reports nothing a wake's record or the wall's tiling counts GPU
//! hosts by. The Starts host's group is one spot host in one region, never on demand, and
//! follows the demand for it instead of the power state: awake while a visible viewer shows
//! Starts mode and 120 s longer, asleep otherwise and while the fleet sleeps
//! (`fleet_core::state::StartsDemand`). It reports nothing of the wall's either.
//!
//! A group's regions are preferences, in the order given (`--host-template`, the first
//! template of each region places it). A group short of hosts asks EC2 for the shortfall on
//! spot in each region in turn (EC2 Fleet, `CreateFleet` of type `instant`, over every host
//! template and subnet of the region, so EC2 picks the spot pool), each region asked for what
//! the ones before it did not launch. The answer names the instances it launched and, for
//! the rest, why not; when spot was refused for capacity (`InsufficientInstanceCapacity`,
//! `MaxSpotInstanceCountExceeded`, ...) the same pass asks for the remainder on demand, again
//! in each region in turn, while this fleet runs fewer than `on_demand_max` on-demand hosts in
//! all regions together. So the fallback costs one more API call per region, not a wait. A
//! region that refuses (no capacity, a quota) or cannot be listed is passed over and the next
//! one asked. A region that cannot be listed counts the hosts its last list named and those
//! launched there since (none before its first list), so a failed listing launches nothing
//! twice, and while one cannot be counted no region falls back to on demand. A request that
//! fails may have launched: its count is asked of no other region until its token answers. A group still short after every region and both markets
//! (no capacity in either market, or the on-demand cap reached) asks again after
//! `capacity_retry`, spot in the first region first. A launch left short by the account's
//! quota (`VcpuLimitExceeded`, `MaxSpotInstanceCountExceeded`) also marks the coordinator
//! degraded (`scale` for the GPU hosts, `scale-renders` for pages mode's host,
//! `scale-starts` for the Starts host). Hosts over
//! `awake_hosts` are terminated on demand first, pending before running, and in a later
//! region before an earlier one; only the hosts of regions listed in the pass count for it.
//! Asleep, every host of the fleet is terminated; the next wake tries spot first again. With
//! one region, all of this is what it was when each region ran `awake_hosts` of its own.
//!
//! This replaced Auto Scaling groups whose desired capacity the coordinator set: Auto
//! Scaling took 6 to 14 s to start a launch after the desired capacity was raised, recorded a
//! refused spot launch about 10 s after that, and never moved a spot group's capacity to on
//! demand itself.
//!
//! Hosts are found by their tags (`Purpose=fcvm-fleet-host`, `fcvm-fleet-renders` for
//! pages mode's host or `fcvm-fleet-starts` for the Starts host, and `Fleet=<fleet>`), so a restarted coordinator keeps the hosts an
//! earlier one launched. A host that is reclaimed (spot) or
//! stops is replaced: the regions are listed every `poll` while a wake's hosts come up and
//! every `liveness` while they run. An instance just launched counts as pending while lists
//! leave it out, for up to a minute, so DescribeInstances lagging behind CreateFleet does not
//! launch it twice; a launch whose answer is lost is asked again with the same idempotency
//! token, so EC2 answers with what it launched instead of launching more.
//!
//! With more than one awake host, a host whose agent reported a spot interruption notice
//! (`draining`, from the state) is not counted: its replacement is launched at the notice,
//! not when EC2 takes the instance two minutes later, and the draining host is terminated
//! once the listed regions again run the awake hosts without it. Asleep, it is terminated
//! with the rest. With one, the replacement waits for EC2 to take the instance, as a
//! region's spot quota usually holds one host.
//!
//! A host one of whose GPUs left the PCIe link is replaced the same way with any number of
//! awake hosts, except that it still serves: it is terminated only once the state has it
//! draining too, which is when its replacement's GPUs render.
//!
//! With `--host-spread az` each host is launched on its own, into the subnets of availability
//! zones no live host of the region is in (a draining host's zone included), so one zone's
//! spot reclaim or capacity shortage takes at most one host. When every zone holds a host,
//! the zones of draining hosts are allowed again, then every zone; a tier that both markets
//! refused for capacity falls through to the next in the same pass, since a second host in a
//! used zone shows more of the wall than none. Each tier asks spot in every region (in that
//! region's zones of the tier) before on demand in any; a region with no live host offers
//! every zone in the first tier ([`zone_levels`]).
//!
//! A host that EC2 lists as running and whose agent has not said hello within
//! `agent_deadline` of this process first seeing it run is terminated, and the region's
//! shortfall launches its replacement on the next pass. The clock starts in this process, so
//! a restarted coordinator gives every host a full deadline (agents say hello again on
//! reconnecting); a host whose agent said hello once is never terminated for this, and a
//! draining host or an asleep fleet is left to the rules above. The clock starts when the
//! region's list returns. A listing of its region that fails, in a pass or in an agent's hello
//! check (`HelloListingFailures`), keeps a host's clock, but spares the host until
//! `HELLO_RETRY` after the region's latest failed listing: a hello refused meanwhile is dialed
//! again and checked within it. The extension is capped at `HELLO_RETRY` past the deadline, so
//! a region that keeps failing delays a late host by that much at most, and a host whose
//! region lists again after a longer outage is terminated at once. Just before the terminates
//! of a pass, every late
//! host's console (EC2 GetConsoleOutput) is read once, all at the same time, and its last
//! `CONSOLE_LINES` lines are logged at warn, each cut to `CONSOLE_LINE_CHARS` characters, as
//! GPU hosts ship no logs; a read that fails or gets no answer within `REQUEST_TIMEOUT` is
//! logged and the host is terminated anyway.
//!
//! With `console_probe`, the console of a running host not heard from is also read every
//! `console_probe` before its deadline, each read on a task of its own. A host whose console
//! shows cloud-init finding no network interface ([`NO_NIC`]) never runs its user data, so
//! its agent can never say hello (#2766): it is terminated when a read shows it, and the
//! shortfall replaces it on the next pass. At most `awake_hosts` hosts go this way in one
//! wake; a later one waits for its deadline as every host did before. A host whose console
//! does not show it keeps the whole deadline. When a host is given up on, the console lines
//! that name its network device (the cloud-init line, `ena`, PCI network device and `pciehp`
//! lines) are logged before its last lines, from the deadline's read and from its first read
//! before the deadline, which still holds the early boot that later retries push out of the
//! 64 KB of console EC2 keeps.

use super::aws::{set_items, signed, xml_tag, CredentialChain};
use super::sigv4::uri_encode;
use super::Handle;
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use fleet_core::event::ScaleInstance;
use fleet_core::state::StartsStep;
use fleet_core::Event;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

/// A `<region>:<name>` argument (a launch template or a subnet of a region).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Regional {
    pub region: String,
    pub name: String,
}

impl std::str::FromStr for Regional {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let (region, name) = s
            .split_once(':')
            .filter(|(r, n)| !r.is_empty() && !n.is_empty())
            .ok_or_else(|| format!("{s:?} is not <region>:<name>"))?;
        Ok(Regional {
            region: region.into(),
            name: name.into(),
        })
    }
}

/// How a region's hosts are placed across its availability zones (`--host-spread`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum HostSpread {
    /// One request for the region's whole shortfall; EC2 picks the subnets.
    #[default]
    None,
    /// One host per request, into a zone no live host of the region is in when the region
    /// has a subnet in one.
    Az,
}

/// A host group's class: what its instances are for. Each group lists, launches and
/// terminates only the instances tagged with its class's `Purpose`, so its counts (awake,
/// on demand, excess) are its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostClass {
    /// The GPU hosts of the wall and the GPU modes (`--host-template`).
    Gpu,
    /// The CPU host that runs pages mode alone (`--renders-template`): no GPU, no place on
    /// the wall and no part in a wake's record.
    Renders,
    /// The CPU host that runs the Starts demo alone (`--starts-template`), only while it is
    /// watched: no GPU, no place on the wall and no part in a wake's record.
    Starts,
}

impl HostClass {
    /// Every class.
    pub const ALL: [HostClass; 3] = [HostClass::Gpu, HostClass::Renders, HostClass::Starts];

    /// The `Purpose` tag of the class's instances.
    pub fn purpose(self) -> &'static str {
        match self {
            HostClass::Gpu => "fcvm-fleet-host",
            HostClass::Renders => "fcvm-fleet-renders",
            HostClass::Starts => "fcvm-fleet-starts",
        }
    }

    /// The coordinator component a quota or launch failure of the class marks degraded.
    pub fn component(self) -> &'static str {
        match self {
            HostClass::Gpu => "scale",
            HostClass::Renders => "scale-renders",
            HostClass::Starts => "scale-starts",
        }
    }

    /// The class's hosts, as the log names them.
    pub fn noun(self) -> &'static str {
        match self {
            HostClass::Gpu => "GPU host",
            HostClass::Renders => "renders host",
            HostClass::Starts => "Starts host",
        }
    }

    /// The class's launch template and subnet flags, for errors.
    fn flags(self) -> (&'static str, &'static str) {
        match self {
            HostClass::Gpu => ("--host-template", "--host-subnet"),
            HostClass::Renders => ("--renders-template", "--renders-subnet"),
            HostClass::Starts => ("--starts-template", "--starts-subnet"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Market {
    Spot,
    OnDemand,
}

impl Market {
    pub fn name(self) -> &'static str {
        match self {
            Market::Spot => "spot",
            Market::OnDemand => "on-demand",
        }
    }
}

/// One host instance of this fleet.
#[derive(Debug, Clone, PartialEq)]
pub struct Host {
    pub id: String,
    /// The EC2 state name (`pending`, `running`, `shutting-down`, `terminated`, `stopping`,
    /// `stopped`).
    pub state: String,
    pub market: Market,
    /// Where a connection from this instance can come from: its public IPv4 address, its IPv6
    /// addresses, and its delegated IPv6 prefixes as `<address>/<length>`.
    pub sources: Vec<String>,
    /// Its availability zone, when known.
    pub zone: Option<String>,
}

impl Host {
    /// Pending or running: it is, or will be, a host.
    pub fn live(&self) -> bool {
        matches!(self.state.as_str(), "pending" | "running")
    }
    /// Not terminated and not on its way there: billed, and ours to terminate.
    pub fn present(&self) -> bool {
        !matches!(self.state.as_str(), "shutting-down" | "terminated")
    }
}

/// What a launch request got: the instances EC2 launched, and for the rest the refusals
/// for capacity (`refused`, which a spot request falls back on) and every other error
/// (`failed`).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Launch {
    pub ids: Vec<String>,
    pub refused: Vec<String>,
    pub failed: Vec<String>,
    /// The availability zone of each launched instance the answer places.
    pub zones: BTreeMap<String, String>,
}

#[async_trait]
pub trait HostDriver: Send + Sync {
    /// This fleet's hosts of the driver's class in `region`, in any state EC2 still lists.
    async fn hosts(&self, region: &str) -> Result<Vec<Host>>;
    /// The availability zones of `region`'s host subnets, each once.
    async fn zones(&self, region: &str) -> Result<Vec<String>>;
    /// Launch `count` hosts in `region` in `market`, in the subnets of `zones` (every subnet
    /// when empty). `token` is the request's idempotency token: the same token with the same
    /// count answers what the first request launched instead of launching again. An error is a
    /// request that did not reach a decision (no answer, refused credentials), which may still
    /// have launched; EC2's per-instance refusals come back in [`Launch`].
    async fn launch(
        &self,
        region: &str,
        market: Market,
        count: u32,
        token: &str,
        zones: &[String],
    ) -> Result<Launch>;
    async fn terminate(&self, region: &str, ids: &[String]) -> Result<()>;
    /// The latest console output of instance `id` in `region`, as text (empty when EC2 has
    /// none).
    async fn console(&self, region: &str, id: &str) -> Result<String>;
}

/// The host regions, their awake capacity, and the on-demand cap.
pub struct HostConfig {
    /// What the group's hosts are for.
    pub class: HostClass,
    pub driver: Arc<dyn HostDriver>,
    /// The host regions, most preferred first: each pass asks them in this order.
    pub regions: Vec<String>,
    /// Hosts in all regions together while the fleet is awake.
    pub awake_hosts: u32,
    /// How a region's hosts are placed across its availability zones.
    pub spread: HostSpread,
    /// At most this many on-demand hosts in all regions together.
    pub on_demand_max: u32,
    /// How often the regions are listed while hosts come up or go away.
    pub poll: Duration,
    /// How often they are listed while every host runs.
    pub liveness: Duration,
    /// How long a region that neither market could fill waits before it asks again.
    pub capacity_retry: Duration,
    /// How long a lost launch's token is asked again. By then a list names whatever it
    /// launched (`LIST_GRACE`), so dropping it launches nothing twice, and a token whose
    /// retry never gets an answer stops holding its region's launches.
    pub lost_launch_ttl: Duration,
    /// How long a host may run, from this process first listing it running, before its
    /// agent says hello; past it the host is terminated and replaced. `None`: no deadline.
    pub agent_deadline: Option<Duration>,
    /// How often the console of a running host whose agent has not said hello is read
    /// before its agent deadline. A host whose console shows cloud-init finding no network
    /// interface ([`NO_NIC`]) never gets its user data, so it is replaced then rather than at
    /// the deadline, once per awake host in a wake (#2766). `None`: the console is read only
    /// at the deadline.
    pub console_probe: Option<Duration>,
    /// The listing failures of the agent hello checks of this group's hosts.
    pub hello_failures: HelloListingFailures,
}

/// A region a host class has no template in any more, which may still run hosts an earlier
/// start of the coordinator launched there: no [`run`] lists it, so [`retire`] does.
pub struct RetiredHosts {
    pub class: HostClass,
    pub region: String,
    pub driver: Arc<dyn HostDriver>,
    /// Set by [`retire`] when it is done with the region, which the spend meter then drops.
    pub emptied: Arc<AtomicBool>,
}

/// What the coordinator does about its hosts: the groups it launches, and the regions it only
/// empties.
#[derive(Default)]
pub struct HostGroups {
    pub launched: Vec<HostConfig>,
    pub retired: Vec<RetiredHosts>,
}

impl From<Vec<HostConfig>> for HostGroups {
    fn from(launched: Vec<HostConfig>) -> Self {
        HostGroups {
            launched,
            retired: Vec::new(),
        }
    }
}

impl HostGroups {
    /// `launched`, and every region of `known` (`Fleet::host_regions`) that no group of it
    /// covers, each with the driver `driver` makes for its class.
    pub fn with_retired(
        launched: Vec<HostConfig>,
        known: &BTreeMap<String, BTreeSet<String>>,
        driver: impl Fn(HostClass) -> Result<Arc<dyn HostDriver>>,
    ) -> Result<Self> {
        let mut retired = Vec::new();
        for class in HostClass::ALL {
            for region in known.get(class.purpose()).into_iter().flatten() {
                let covered = |g: &HostConfig| g.class == class && g.regions.contains(region);
                if !launched.iter().any(covered) {
                    retired.push(RetiredHosts {
                        class,
                        region: region.clone(),
                        driver: driver(class)?,
                        emptied: Default::default(),
                    });
                }
            }
        }
        Ok(HostGroups { launched, retired })
    }
}

/// The failed listings of a group's regions in its agents' hello checks
/// (`agents::FleetHosts::check`): a hello refused for one spares its host as a failed listing
/// of [`run`]'s own does. Each region keeps only its latest failure, so a check reports
/// without waiting and no report is lost, however many arrive before [`run`] reads them.
#[derive(Clone, Default)]
pub struct HelloListingFailures {
    latest: Arc<Mutex<HashMap<String, Instant>>>,
    wake: Arc<tokio::sync::Notify>,
}

impl HelloListingFailures {
    /// What a hello check reports its failed listings of this group's regions to.
    pub fn reporter(&self) -> HelloListingFailures {
        self.clone()
    }

    /// Records that `region`'s listing failed at `at`, and wakes [`run`].
    pub fn report(&self, region: String, at: Instant) {
        note_failure(&mut self.latest.lock().unwrap(), region, at);
        self.wake.notify_one();
    }

    /// Moves every failure reported since the last call into `failed`.
    pub(super) fn drain_into(&self, failed: &mut HashMap<String, Instant>) {
        for (region, at) in self.latest.lock().unwrap().drain() {
            note_failure(failed, region, at);
        }
    }
}

/// A running host whose agent has not said hello, since this process first listed it running.
struct Unheard {
    region: String,
    since: Instant,
    /// Terminated for its deadline: not asked again while lists still show it running.
    terminated: bool,
    /// A terminate of it was sent, whatever the answer was: one whose answer is lost may have
    /// taken effect.
    given_up: bool,
    /// Its console was read before its terminate: not read again for a retried terminate.
    /// Cleared when the host is deferred, so its console is read again when it is due.
    console_read: bool,
    /// When its console is next read before its deadline (`console_probe`).
    next_probe: Instant,
    /// A console read before its deadline is in flight.
    probing: bool,
    /// A console read showed [`NO_NIC`].
    no_nic: bool,
    /// Logged that it is kept until its deadline as the wake's early replacements are spent.
    kept_logged: bool,
    /// An early terminate of it was sent, so it holds one of the wake's early replacements
    /// whatever the answer was: a retry is not charged again.
    charged: bool,
    /// The device lines ([`names_the_nic`]) of its first console read before its deadline,
    /// with how long after its clock started that read was asked: logged when it is given up
    /// on, as by then cloud-init's retries can have pushed them out of the console.
    first_read: Option<(Duration, Vec<String>)>,
}

impl Unheard {
    fn new(region: String, since: Instant, probe: Option<Duration>) -> Self {
        Unheard {
            region,
            since,
            terminated: false,
            given_up: false,
            console_read: false,
            next_probe: since + probe.unwrap_or_default(),
            probing: false,
            no_nic: false,
            kept_logged: false,
            charged: false,
            first_read: None,
        }
    }
}

/// A host past its agent deadline, or one whose console showed [`NO_NIC`] before it.
#[derive(Debug, Clone, PartialEq)]
struct Late {
    id: String,
    /// How long it has run unheard.
    waited: Duration,
    /// Chosen before it was due because its console showed [`NO_NIC`]. Whether its
    /// terminate is early, and so charged to the wake, is decided when it is sent.
    no_nic: bool,
}

/// A console read made before a host's deadline: `None` when it failed or got no answer.
struct ConsoleRead {
    id: String,
    asked: Instant,
    text: Option<String>,
}

/// How long the AWS driver waits for each EC2 request, and for a console read.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// How long after a region's listing failed its hosts are spared: a hello refused while its
/// region could not be listed is dialed again within the agent's longest redial wait
/// ([`BACKOFF_MAX`](crate::fleet::agent::dial::BACKOFF_MAX)) and checked within one request
/// timeout (`agents::FleetHosts::check` lists its regions concurrently).
const HELLO_RETRY: Duration = Duration::from_secs(
    crate::fleet::agent::dial::BACKOFF_MAX.as_secs() + REQUEST_TIMEOUT.as_secs(),
);

/// How many of a late host's last console lines are logged.
const CONSOLE_LINES: usize = 40;

/// How many characters of one console line are logged.
const CONSOLE_LINE_CHARS: usize = 1000;

/// What cloud-init's EC2 datasource logs when it starts with no network interface: it then
/// falls back to no datasource, so the host's user data never runs and its agent is never
/// configured (#2766, and #2174 for the same fallback after a late driver).
pub const NO_NIC: &str = "The instance must have at least one eligible NIC";

/// When a host is late: `deadline` after its clock started, or [`HELLO_RETRY`] after its
/// region's latest failed listing since then (`failed`) if that is later, but no more than
/// `HELLO_RETRY` past the deadline.
fn due(u: &Unheard, failed: Option<Instant>, deadline: Duration) -> Instant {
    let due = u.since + deadline;
    match failed {
        Some(f) if f > u.since => due.max((f + HELLO_RETRY).min(due + HELLO_RETRY)),
        _ => due,
    }
}

/// The running hosts of `hosts` that are [`due`] at `now`, each with how long it has run
/// unheard: not draining, never heard from, not already terminated for it, and not in `ids`
/// (terminated by this pass for another reason). `failed` holds each region's latest failed
/// listing. A host not due whose console showed [`NO_NIC`] is late too while `no_nic_left`
/// (the wake's early replacements left) allows, and takes one of them, or when an early
/// terminate of it was already sent (`charged`).
#[allow(clippy::too_many_arguments)]
fn late_agents(
    hosts: &[Host],
    unheard: &HashMap<String, Unheard>,
    heard: &HashMap<String, Instant>,
    drained: &BTreeSet<String>,
    failed: &HashMap<String, Instant>,
    ids: &[String],
    deadline: Duration,
    now: Instant,
    no_nic_left: &mut u32,
) -> Vec<Late> {
    hosts
        .iter()
        .filter(|h| {
            h.state == "running"
                && !drained.contains(&h.id)
                && !heard.contains_key(&h.id)
                && !ids.contains(&h.id)
        })
        .filter_map(|h| {
            let u = unheard.get(&h.id).filter(|u| !u.terminated)?;
            let no_nic = if now >= due(u, failed.get(&u.region).copied(), deadline) {
                false
            } else if u.no_nic && (u.charged || *no_nic_left > 0) {
                if !u.charged {
                    *no_nic_left -= 1;
                }
                true
            } else {
                return None;
            };
            Some(Late {
                id: h.id.clone(),
                waited: now.saturating_duration_since(u.since),
                no_nic,
            })
        })
        .collect()
}

/// How long an instance a launch named counts as pending while no list names it.
const LIST_GRACE: Duration = Duration::from_millis(fleet_core::state::HOST_LAUNCH_KEEP_MS);

/// How often an asleep fleet with no host left is listed (a host launched by a coordinator
/// that died mid-launch is found and terminated within this).
const ASLEEP_CHECK: Duration = Duration::from_secs(300);

/// An instance a launch named, retained through the launch visibility grace even after it runs.
pub struct Recent {
    region: String,
    market: Market,
    /// Its availability zone, when the launch's answer placed it.
    zone: Option<String>,
    /// When the launch was asked for.
    asked: Instant,
    /// The first running observation has already been logged.
    running_reported: bool,
    /// The state was told of it (`Event::HostLaunched`).
    told: bool,
}

/// What a launcher is told of a host. The variants are in the order they are sent in: a host
/// that drains because of a replacement is known to be the one that goes first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum HostNotice {
    /// A GPU of it left the PCIe link: launch a host beside it, and keep it until it drains.
    Replace(String),
    /// `host` was to be replaced and stays: it counts again, and `surplus`, the host launched
    /// beside it, does not, and is kept until it drains.
    Keep { host: String, surplus: String },
    /// It drains: its agent reported a spot interruption notice, or its replacement serves.
    Draining(String),
}

/// The group's progress through a wake, in all its regions together.
#[derive(Debug, Default)]
struct Watch {
    /// Woken and not yet holding the awake capacity running.
    coming_up: bool,
    /// When the wake began (Unix ms), for the log.
    since: Option<u64>,
    /// No launch before this (both markets refused).
    next_launch: Option<Instant>,
    /// The account's quota refused the last launch attempt: reported as degraded on every
    /// pass, including the polls between attempts, until an attempt is refused for something
    /// else or the listed regions hold the awake hosts.
    quota: Option<String>,
    /// EC2 refused the last launch attempt for want of capacity or for its price alone
    /// ([`shortage`]), kept as `quota` is.
    shortage: Option<Vec<String>>,
    /// A terminate was sent for a host because its agent never said hello, whatever the answer
    /// was, so a refused replacement is not the whole reason that there is none.
    silent: bool,
    /// Hosts terminated before their agent deadline because their console showed
    /// [`NO_NIC`]: at most `awake_hosts` in a wake, so a fault that every host shows costs
    /// the deadline per host again rather than a launch every console read.
    no_nic_replaced: u32,
    /// Hosts terminated because their agents never said hello while a host with a dead GPU
    /// waited for its replacement. At `awake_hosts`, no more is launched for it in this wake.
    lost_replacements: u32,
}

/// The hosts of `listed` plus the instances `recent` launched in `region` that this list
/// does not name and that are younger than [`LIST_GRACE`] (as pending). A list that named an
/// instance once can omit it the next time (EC2's describe calls are eventually consistent),
/// so the grace holds whether or not an earlier list named it.
fn with_recent(
    region: &str,
    listed: Vec<Host>,
    recent: &mut HashMap<String, Recent>,
    now: Instant,
) -> Vec<Host> {
    let mut out = listed;
    let named: std::collections::HashSet<String> = out.iter().map(|h| h.id.clone()).collect();
    recent.retain(|id, r| {
        if r.region != region || named.contains(id) {
            return true;
        }
        if now.duration_since(r.asked) >= LIST_GRACE {
            return false;
        }
        out.push(Host {
            id: id.clone(),
            state: "pending".into(),
            market: r.market,
            sources: Vec::new(),
            zone: r.zone.clone(),
        });
        true
    });
    out
}

/// Which hosts to terminate so that `live` keeps at most `want`: on-demand before spot, and
/// pending before running.
pub fn excess(hosts: &[Host], want: u32) -> Vec<String> {
    excess_across(&[Some(hosts.to_vec())], want)
}

/// [`excess`] over the hosts of every listed region (`None`: not listed, and not counted),
/// most preferred region first: on-demand before spot, pending before running, and a later
/// region's host before an earlier one's.
pub fn excess_across(listed: &[Option<Vec<Host>>], want: u32) -> Vec<String> {
    let mut live: Vec<(usize, &Host)> = listed
        .iter()
        .enumerate()
        .filter_map(|(i, l)| Some((i, l.as_ref()?)))
        .flat_map(|(i, hosts)| hosts.iter().filter(|h| h.live()).map(move |h| (i, h)))
        .collect();
    let n = live.len().saturating_sub(want as usize);
    live.sort_by_key(|(i, h)| {
        (
            h.market == Market::Spot,
            h.state == "running",
            std::cmp::Reverse(*i),
            h.id.clone(),
        )
    });
    live.into_iter()
        .take(n)
        .map(|(_, h)| h.id.clone())
        .collect()
}

/// The hosts of `hosts` that serve: pending or running, and not draining.
pub fn serving(hosts: &[Host], draining: &BTreeSet<String>) -> Vec<Host> {
    hosts
        .iter()
        .filter(|h| h.live() && !draining.contains(&h.id))
        .cloned()
        .collect()
}

/// The hosts the launcher keeps for `want` in all regions together, by instance id, sorted:
/// the regions' serving hosts (pending or running, not draining) less those over the
/// capacity ([`excess_across`]). `None` while any region is unlisted, or the regions together
/// are short of `want`, or asleep.
pub fn expected_hosts(
    listed: &[Option<Vec<Host>>],
    want: u32,
    draining: &BTreeSet<String>,
) -> Option<Vec<String>> {
    if want == 0 {
        return None;
    }
    let serving: Vec<Option<Vec<Host>>> = listed
        .iter()
        .map(|l| l.as_ref().map(|hosts| serving(hosts, draining)))
        .collect::<Option<Vec<Vec<Host>>>>()?
        .into_iter()
        .map(Some)
        .collect();
    let over = excess_across(&serving, want);
    let mut ids: Vec<String> = serving
        .iter()
        .flatten()
        .flatten()
        .filter(|h| h.live() && !over.contains(&h.id))
        .map(|h| h.id.clone())
        .collect();
    if ids.len() < want as usize {
        return None;
    }
    ids.sort();
    Some(ids)
}

/// Which of a wake's running hosts came from which market.
pub fn path_name(spot: u32, on_demand: u32) -> &'static str {
    match (spot > 0, on_demand > 0) {
        (true, false) => "spot",
        (false, true) => "on-demand",
        (true, true) => "spot and on-demand",
        (false, false) => "none",
    }
}

fn lifecycle(state: &str) -> &'static str {
    match state {
        "pending" => "Pending",
        "running" => "InService",
        "stopping" => "Stopping",
        "stopped" => "Stopped",
        _ => "Terminating",
    }
}

/// Per region and market: the token and count of a launch whose outcome is unknown, when it
/// was first asked, and when it was last asked.
type Tokens = HashMap<(String, Market), (String, u32, Instant, Instant)>;

/// What a lost launch's token does in a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenStep {
    /// Asked again with its token.
    Ask,
    /// Not asked any more, but its region still launches nothing new and its on-demand count
    /// stays reserved: its last ask may have launched a host no list names yet.
    Hold,
    /// Forgotten: every ask was long enough ago for a list to name what it launched.
    Drop,
}

/// A token is asked again while younger than `ttl`, then held until `ttl` has passed since its
/// last ask as well (`ttl` is longer than `LIST_GRACE`), then dropped. A retry that is never
/// answered so holds its region for at most twice `ttl`.
fn token_step(first: Instant, last: Instant, now: Instant, ttl: Duration) -> TokenStep {
    if now.duration_since(first) < ttl {
        TokenStep::Ask
    } else if now.duration_since(last) < ttl {
        TokenStep::Hold
    } else {
        TokenStep::Drop
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Follow the fleet's power state: launch the shortfall of all regions together (spot in each
/// region in order, then on demand in each, in the same pass), terminate what is over, report
/// the instances while a wake's hosts come
/// up, and terminate every host while the fleet sleeps. `draining` carries the host of each
/// spot interruption notice an agent reported, `hellos` the host of each agent hello, and
/// `owned` whether this coordinator owns the state object (no host is listed, launched or
/// terminated before it does).
pub async fn run(
    cfg: HostConfig,
    power: watch::Receiver<String>,
    draining: tokio::sync::mpsc::UnboundedReceiver<HostNotice>,
    hellos: tokio::sync::mpsc::UnboundedReceiver<String>,
    owned: watch::Receiver<bool>,
    handle: Handle,
) {
    run_from(cfg, power, draining, hellos, owned, HashMap::new(), handle).await
}

/// The hosts of `class` in `regions` that `launches` (`Fleet::host_launches`) holds at
/// `now_ms`, for [`run_from`]. Only the lists of its region drop a launch, so one in a region
/// the group does not list is [`retire`]'s alone.
pub fn launched_before(
    launches: &BTreeMap<String, fleet_core::state::HostLaunch>,
    class: HostClass,
    regions: &[String],
    now_ms: u64,
) -> HashMap<String, Recent> {
    let now = Instant::now();
    let of_group = launches
        .iter()
        .filter(|(_, l)| l.class == class.purpose() && regions.contains(&l.region));
    of_group
        .filter_map(|(id, l)| {
            let age = Duration::from_millis(now_ms.saturating_sub(l.at));
            let recent = Recent {
                region: l.region.clone(),
                market: if l.on_demand {
                    Market::OnDemand
                } else {
                    Market::Spot
                },
                zone: l.zone.clone(),
                // `None` only on a machine up for less than the age: its launch is dropped,
                // as one past the grace is.
                asked: now.checked_sub(age)?,
                running_reported: false,
                told: true,
            };
            Some((id.clone(), recent))
        })
        .collect()
}

/// [`run`], with the hosts a coordinator before this one launched (`recent`,
/// [`launched_before`]): each counts as this process's own launches do until
/// [`LIST_GRACE`] after it, so a list that does not name it yet launches nothing twice.
pub async fn run_from(
    cfg: HostConfig,
    mut power: watch::Receiver<String>,
    mut draining: tokio::sync::mpsc::UnboundedReceiver<HostNotice>,
    mut hellos: tokio::sync::mpsc::UnboundedReceiver<String>,
    mut owned: watch::Receiver<bool>,
    mut recent: HashMap<String, Recent>,
    handle: Handle,
) {
    // Read before the wait below: a wake that arrives during it is one this process saw begin.
    let awake_at_start = *power.borrow() != "asleep";
    // As the tiles' drivers: nothing before this coordinator's first write is stored, since
    // one that lost the state object to another coordinator would terminate that one's hosts.
    // The agent deadline's clocks start no earlier either: until then agents may be
    // connected to another coordinator.
    if !super::wait_owned(&mut owned).await {
        return;
    }
    let mut watch = Watch::default();
    // Each region's serving hosts as its last successful list counted them, less those
    // terminated since: a region that cannot be listed counts these, and the hosts launched
    // there since, toward the awake hosts, so a failed listing does not launch its hosts again
    // elsewhere, and a host known gone does not hold a launch back.
    let mut last_serving: Vec<BTreeSet<String>> =
        cfg.regions.iter().map(|_| BTreeSet::new()).collect();
    // Per region and market, a launch whose outcome is unknown: its token and count.
    let mut tokens: Tokens = HashMap::new();
    let mut last_want: Option<u32> = None;
    let mut last_expected: Option<Option<Vec<String>>> = None;
    // Every host an agent reported draining, kept until no list names it live: its agent can
    // disconnect before EC2's lists show the instance going, and counted as serving then it
    // would put the region over its capacity and get its replacement terminated.
    let mut drained: BTreeSet<String> = BTreeSet::new();
    // The hosts to replace because a GPU of theirs left the PCIe link, until they have gone
    // while the fleet sleeps: awake, one that a list leaves out once and names again must not
    // count as serving.
    let mut replacing: BTreeSet<String> = BTreeSet::new();
    let note = |notice, replacing: &mut BTreeSet<String>, drained: &mut BTreeSet<String>| {
        match notice {
            HostNotice::Replace(id) => replacing.insert(id),
            HostNotice::Keep { host, surplus } => {
                replacing.remove(&host);
                replacing.insert(surplus)
            }
            HostNotice::Draining(id) => drained.insert(id),
        };
    };
    // A degraded `scale` was reported and not cleared yet.
    let mut reported = false;
    // What the state was last told of a shortage of the Starts host.
    let mut told_shortage: Option<Vec<String>> = None;
    // None until this launcher has said anything: a stored record it did not make is replaced.
    let mut told_boot: Option<(Option<StartsStep>, Option<String>)> = None;
    // Every host whose agent said hello in this process, with when a list last named it (or
    // the hello, if later): kept while lists name it, so one hello is enough, and dropped once
    // no list has named it for the agent deadline (hellos of other groups' hosts included).
    let mut heard: HashMap<String, Instant> = HashMap::new();
    // Every running host not heard from, since this process first listed it running.
    let mut unheard: HashMap<String, Unheard> = HashMap::new();
    // When each region's listing last failed: the end of a pass of this loop that could not
    // list it, or a failed listing of a hello check.
    let mut failed: HashMap<String, Instant> = HashMap::new();
    let hello_failures = cfg.hello_failures.clone();
    let hello_memory = cfg.agent_deadline.unwrap_or(LIST_GRACE);
    // The answers of console reads made before a host's deadline (`console_probe`), each
    // read on a task of its own so that one that hangs holds up no pass.
    let (read_tx, mut read_rx) = tokio::sync::mpsc::unbounded_channel::<ConsoleRead>();
    let noun = cfg.class.noun();
    loop {
        let state = power.borrow_and_update().clone();
        while let Ok(notice) = draining.try_recv() {
            note(notice, &mut replacing, &mut drained);
        }
        while let Ok(id) = hellos.try_recv() {
            heard.insert(id, Instant::now());
        }
        while let Ok(read) = read_rx.try_recv() {
            take_read(&mut unheard, &heard, read, noun);
        }
        hello_failures.drain_into(&mut failed);
        let want = if state == "asleep" {
            0
        } else {
            cfg.awake_hosts
        };
        let changed = last_want != Some(want);
        if changed {
            // A process that starts while the fleet is awake cannot know how many early
            // replacements the wake has spent, so it allows none until the next wake.
            let started_awake = last_want.is_none() && want > 0 && awake_at_start;
            if started_awake && cfg.console_probe.is_some() {
                tracing::info!(class = cfg.class.noun(),
                    "the fleet was awake when this process started: no host is replaced before its hello deadline until the next wake");
            }
            watch = Watch {
                coming_up: want > 0,
                since: (want > 0).then_some(unix_ms()),
                next_launch: None,
                quota: None,
                shortage: None,
                silent: false,
                no_nic_replaced: if started_awake { cfg.awake_hosts } else { 0 },
                lost_replacements: 0,
            };
            last_want = Some(want);
            tracing::info!(power = %state, hosts = want, regions = ?cfg.regions, class = cfg.class.noun(), "hosts set for the power state");
        }
        let now = Instant::now();
        // Tokens are kept across power changes (an asleep pass terminates what a lost launch
        // started), but not for ever.
        tokens.retain(|(region, market), (_, count, first, last)| {
            let keep = token_step(*first, *last, now, cfg.lost_launch_ttl) != TokenStep::Drop;
            if !keep {
                tracing::warn!(%region, market = market.name(), hosts = *count,
                    "a lost {} launch got no answer in time; the hosts lists name what it launched", cfg.class.noun());
            }
            keep
        });
        // Whether this pass reports the instances: decided before any region's watch ends, so
        // the pass that sees a wake's last host running still publishes it, after the EC2 half
        // alone made the fleet awake too.
        let watching = state == "waking" || watch.coming_up;
        let mut errors: Vec<String> = Vec::new();
        // Every region's hosts; `None` for a region that could not be listed.
        let mut listed: Vec<Option<Vec<Host>>> = Vec::new();
        // When each region's list returned: a host's agent clock starts there, not at the
        // start of the pass, so a slow list does not shorten it.
        let mut listed_at: Vec<Instant> = Vec::new();
        for region in &cfg.regions {
            let got = cfg.driver.hosts(region).await;
            listed_at.push(Instant::now());
            match got {
                Ok(h) => listed.push(Some(with_recent(region, h, &mut recent, now))),
                Err(e) => {
                    tracing::warn!(%region, error = %format!("{e:#}"), "listing the {}s failed", cfg.class.noun());
                    errors.push(format!("{region}: {e:#}"));
                    listed.push(None);
                }
            }
        }
        // A region whose list fails is skipped below, so its hosts' clocks are neither
        // started nor acted on in that pass.
        if listed.iter().all(Option::is_some) {
            // The coordinator tells each notice once, so one stays while its host may still
            // serve a wake that comes before the host has gone.
            if want == 0 {
                replacing.retain(|id| {
                    let mut hosts = listed.iter().flatten().flatten();
                    hosts.any(|h| h.id == *id && h.live())
                });
            }
            drained.retain(|id| {
                replacing.contains(id)
                    || listed
                        .iter()
                        .flatten()
                        .flatten()
                        .any(|h| h.id == *id && h.live())
            });
            for (id, seen) in heard.iter_mut() {
                if listed
                    .iter()
                    .flatten()
                    .flatten()
                    .any(|h| h.id == *id && h.present())
                {
                    *seen = (*seen).max(now);
                }
            }
            heard.retain(|_, seen| now.saturating_duration_since(*seen) < hello_memory);
        }
        // With one awake host per region a notice changes nothing here: the replacement is
        // launched when EC2 takes the instance, since a region's spot quota usually holds one
        // host and a launch beside it would fall back to on demand. A host with a dead GPU
        // still serves, so its replacement is launched beside it there too.
        let mut leaving = if cfg.awake_hosts > 1 {
            drained.clone()
        } else {
            BTreeSet::new()
        };
        // Once the wake's replacements are spent, one that does not drain counts again.
        let spent = watch.lost_replacements >= cfg.awake_hosts;
        let replaceable = |id: &&String| !spent || drained.contains(*id);
        leaving.extend(replacing.iter().filter(replaceable).cloned());
        // The fleet's on-demand hosts, when every region could be counted.
        let mut on_demand: Option<u32> = listed.iter().try_fold(0u32, |n, l| {
            l.as_ref().map(|hosts| {
                n + hosts
                    .iter()
                    .filter(|h| h.market == Market::OnDemand && h.present())
                    .count() as u32
            })
        });
        // An on-demand launch whose answer was lost may have launched: its count stays
        // reserved until a retry with its token answers.
        if let Some(n) = on_demand.as_mut() {
            *n += tokens
                .iter()
                .filter(|((_, m), _)| *m == Market::OnDemand)
                .map(|(_, (_, c, _, _))| *c)
                .sum::<u32>();
        }
        // Every listed region's serving hosts, and which of them are over the awake hosts.
        // Only listed hosts count here: a host of a region that could not be listed is
        // neither terminated nor counted, so a terminate never rests on a stale count.
        let serving_of: Vec<Option<Vec<Host>>> = listed
            .iter()
            .map(|l| l.as_ref().map(|hosts| serving(hosts, &leaving)))
            .collect();
        let over: BTreeSet<String> = if want > 0 {
            excess_across(&serving_of, want).into_iter().collect()
        } else {
            BTreeSet::new()
        };
        // The cache an unlisted region is counted from is every successful list's, asleep
        // passes included: a wake must not count a host an asleep pass saw go.
        for (i, kept) in serving_of.iter().enumerate() {
            if let Some(kept) = kept {
                last_serving[i] = kept.iter().map(|h| h.id.clone()).collect();
            }
        }
        // A draining host goes once the listed regions run the awake hosts without it. A host
        // that waits for its own replacement still runs, so it holds up no other's end.
        let replaced = listed
            .iter()
            .flatten()
            .flatten()
            .filter(|h| h.state == "running")
            .filter(|h| !leaving.contains(&h.id) || !drained.contains(&h.id))
            .count() as u32
            >= want;
        let mut report = Vec::new();
        let mut busy = false;
        // Each region's hosts past their agent deadline, terminated after the region loop.
        let mut late_by_region: Vec<(String, Vec<Late>)> = Vec::new();
        let mut no_nic_left = cfg.awake_hosts.saturating_sub(watch.no_nic_replaced);
        for (i, region) in cfg.regions.iter().enumerate() {
            let Some(hosts) = &listed[i] else {
                busy = true;
                // Its hosts' hellos may be refused while it cannot be listed: their clocks
                // run on, and none is due until a redial and a check after it (`due`), up to
                // HELLO_RETRY past its deadline, so one failed listing costs a redial, not a
                // whole deadline.
                continue;
            };
            report.extend(hosts.iter().filter(|h| h.present()).map(|h| ScaleInstance {
                id: h.id.clone(),
                lifecycle: lifecycle(&h.state).into(),
            }));
            // Log the first running observation, retaining visibility protection through
            // the launch grace period.
            for h in hosts.iter().filter(|h| h.state == "running") {
                if let Some(r) = recent.get_mut(&h.id) {
                    if !r.running_reported {
                        tracing::info!(%region, instance = %h.id, market = h.market.name(),
                            request_to_running_ms = now.duration_since(r.asked).as_millis() as u64,
                            "wake: host running");
                        r.running_reported = true;
                    }
                }
            }
            recent.retain(|id, r| {
                r.region != *region
                    || hosts.iter().any(|h| {
                        h.id == *id
                            && (h.state == "pending"
                                || (h.state == "running"
                                    && now.duration_since(r.asked) < LIST_GRACE))
                    })
            });
            // The agent deadline's clock: from the first list of this process that shows the
            // host running. A list that leaves it out restarts it, which only delays it.
            unheard.retain(|id, u| {
                u.region != *region || hosts.iter().any(|h| h.id == *id && h.state == "running")
            });
            for h in hosts.iter().filter(|h| h.state == "running") {
                unheard.entry(h.id.clone()).or_insert_with(|| {
                    Unheard::new(region.clone(), listed_at[i], cfg.console_probe)
                });
            }
            // Stopped or stopping hosts serve nothing: terminate them, as everything when
            // asleep, and what is over the awake capacity. A draining host goes once the
            // listed regions run the awake hosts without it: its GPUs left the wall at the
            // notice.
            let kept = serving_of[i].as_deref().unwrap_or_default();
            let mut ids: Vec<String> = hosts
                .iter()
                .filter(|h| {
                    let goes = leaving.contains(&h.id) && drained.contains(&h.id);
                    h.present() && (want == 0 || !h.live() || (replaced && goes))
                })
                .map(|h| h.id.clone())
                .collect();
            if want > 0 {
                ids.extend(
                    kept.iter()
                        .filter(|h| over.contains(&h.id))
                        .map(|h| h.id.clone()),
                );
            }
            if !ids.is_empty() {
                busy = true;
                match cfg.driver.terminate(region, &ids).await {
                    Ok(()) => {
                        tracing::info!(%region, instances = ?ids, power = %state, "terminating {}s", cfg.class.noun());
                        last_serving[i].retain(|id| !ids.contains(id));
                        recent.retain(|id, _| !ids.contains(id));
                    }
                    Err(e) => {
                        tracing::warn!(%region, error = %format!("{e:#}"), "terminating {}s failed", cfg.class.noun());
                        errors.push(format!("{region}: {e:#}"));
                    }
                }
            }
            // A running host whose agent never said hello serves no tile: on 2026-12-09 one
            // such host kept every GPU tile of a wake from running for 90 minutes. Terminated
            // here, it is replaced by the shortfall launch of the next pass.
            // Asleep, every present host is already in `ids`, which `late_agents` leaves out.
            if let Some(deadline) = cfg.agent_deadline {
                // A hello accepted since the pass began spares its host, and a failed listing
                // of a hello check since then is counted.
                while let Ok(id) = hellos.try_recv() {
                    heard.insert(id, Instant::now());
                }
                hello_failures.drain_into(&mut failed);
                while let Ok(read) = read_rx.try_recv() {
                    take_read(&mut unheard, &heard, read, noun);
                }
                let late = late_agents(
                    hosts,
                    &unheard,
                    &heard,
                    &drained,
                    &failed,
                    &ids,
                    deadline,
                    Instant::now(),
                    &mut no_nic_left,
                );
                // A host whose console showed no NIC after the wake's early replacements
                // were spent waits for its deadline, as every host did before.
                for (id, u) in unheard.iter_mut().filter(|(id, u)| {
                    u.region == *region
                        && u.no_nic
                        && !u.terminated
                        && !u.kept_logged
                        && !heard.contains_key(*id)
                        && !drained.contains(*id)
                        && !ids.contains(*id)
                        && !late.iter().any(|l| l.id == **id)
                }) {
                    tracing::warn!(%region, instance = %id, replaced = watch.no_nic_replaced,
                        "the console of a {noun} shows it booted with no network interface, and the early replacements of this wake are spent; keeping it until its hello deadline");
                    u.kept_logged = true;
                }
                if !late.is_empty() {
                    busy = true;
                    late_by_region.push((region.clone(), late));
                }
            }
            if want == 0 {
                // A launch whose answer was lost may have launched a host that no list names
                // yet: ask again with its token to learn it, and terminate it now.
                let lost = reconcile(
                    &cfg,
                    region,
                    hosts,
                    &mut tokens,
                    &mut on_demand,
                    &mut recent,
                    &mut errors,
                )
                .await
                .unwrap_or_default();
                let lost: Vec<String> = lost.into_iter().filter(|id| !ids.contains(id)).collect();
                if !lost.is_empty() {
                    busy = true;
                    match cfg.driver.terminate(region, &lost).await {
                        Ok(()) => {
                            tracing::info!(%region, instances = ?lost, power = %state, "terminating {}s of lost launches", cfg.class.noun());
                            last_serving[i].retain(|id| !lost.contains(id));
                            recent.retain(|id, _| !lost.contains(id));
                        }
                        Err(e) => {
                            tracing::warn!(%region, error = %format!("{e:#}"), "terminating {}s failed", cfg.class.noun());
                            errors.push(format!("{region}: {e:#}"));
                        }
                    }
                }
            }
        }
        // The awake hosts, in all regions together: each listed region's lost launches are
        // asked again first, then the shortfall is asked of the regions in order
        // (`launch_regions`).
        if want > 0 {
            // The listed regions' serving hosts.
            let mut live: u32 = serving_of.iter().flatten().map(|k| k.len() as u32).sum();
            // Hosts counted without a list of this pass: what an unlisted region's last list
            // named and what was launched there since, and the lost launches no answer of
            // this pass settled.
            let mut assumed: u32 = cfg
                .regions
                .iter()
                .enumerate()
                .filter(|(i, _)| serving_of[*i].is_none())
                .map(|(i, region)| {
                    let since = recent
                        .iter()
                        .filter(|(id, r)| r.region == *region && !leaving.contains(*id))
                        .map(|(id, _)| id);
                    let hosts: BTreeSet<&String> = last_serving[i]
                        .iter()
                        .filter(|id| !leaving.contains(*id))
                        .chain(since)
                        .collect();
                    hosts.len() as u32 + lost_in(&tokens, region)
                })
                .sum();
            if live + assumed >= want || watch.next_launch.is_none_or(|t| now >= t) {
                busy |= live + assumed < want;
                // The regions launches may be asked of in this pass: listed, with no lost
                // launch left unsettled.
                let mut open: Vec<usize> = Vec::new();
                for (i, region) in cfg.regions.iter().enumerate() {
                    let Some(hosts) = &listed[i] else {
                        continue;
                    };
                    // Lost launches first, each asked again with its own token and count, so
                    // EC2 answers with what it launched; only the shortfall left after them is
                    // new.
                    match reconcile(
                        &cfg,
                        region,
                        hosts,
                        &mut tokens,
                        &mut on_demand,
                        &mut recent,
                        &mut errors,
                    )
                    .await
                    {
                        Some(found) => {
                            let found = found.len() as u32;
                            live += found;
                            busy |= found > 0;
                            open.push(i);
                        }
                        None => assumed += lost_in(&tokens, region),
                    }
                }
                if !open.is_empty() && live + assumed < want {
                    let short = want - live - assumed;
                    let mut targets: Vec<Target> = open
                        .iter()
                        .map(|&i| {
                            Target::new(
                                &cfg.regions[i],
                                listed[i].as_deref().unwrap_or_default(),
                                &leaving,
                                &recent,
                            )
                        })
                        .collect();
                    let mut quota = None;
                    let mut short_of = None;
                    let mut pass = Pass {
                        on_demand: &mut on_demand,
                        recent: &mut recent,
                        tokens: &mut tokens,
                        errors: &mut errors,
                        quota: &mut quota,
                        shortage: &mut short_of,
                    };
                    let (launched, retry) =
                        launch_regions(&cfg, &mut targets, short, &mut pass).await;
                    watch.next_launch =
                        (launched < short && retry).then(|| now + cfg.capacity_retry);
                    // This attempt's answer replaces the last one's.
                    watch.quota = quota;
                    watch.shortage = short_of;
                }
            }
            if live >= want {
                watch.quota = None;
                watch.shortage = None;
            }
            // A pass that listed no region asked nothing: its listing errors say why.
            if let (Some(q), true) = (&watch.quota, serving_of.iter().any(Option::is_some)) {
                errors.push(q.clone());
            }
            let running: Vec<(&str, &Host)> = cfg
                .regions
                .iter()
                .zip(&serving_of)
                .filter_map(|(r, kept)| Some((r.as_str(), kept.as_ref()?)))
                .flat_map(|(r, kept)| kept.iter().map(move |h| (r, h)))
                .filter(|(_, h)| h.state == "running")
                .collect();
            let count = |m: Market| running.iter().filter(|(_, h)| h.market == m).count() as u32;
            let (spot, od) = (count(Market::Spot), count(Market::OnDemand));
            if spot + od >= want {
                if watch.coming_up {
                    let mut regions: Vec<&str> = Vec::new();
                    for &(r, _) in &running {
                        if !regions.contains(&r) {
                            regions.push(r);
                        }
                    }
                    tracing::info!(
                        region = %regions.join(","), path = path_name(spot, od), spot, on_demand = od,
                        since_wake_ms = watch.since.map(|t| unix_ms().saturating_sub(t)),
                        "wake: host capacity in service"
                    );
                }
                watch.coming_up = false;
            } else {
                busy = true;
            }
        }
        // Stored, so a coordinator that takes over before a list names them counts them.
        for (id, r) in recent.iter_mut().filter(|(_, r)| !r.told) {
            r.told = true;
            handle
                .send(Event::HostLaunched {
                    at: 0,
                    id: id.clone(),
                    class: cfg.class.purpose().into(),
                    region: r.region.clone(),
                    on_demand: r.market == Market::OnDemand,
                    zone: r.zone.clone(),
                })
                .await;
        }
        if let Some(deadline) = cfg.agent_deadline {
            let ended = |hosts: &HashMap<String, Unheard>| {
                hosts.values().filter(|u| u.terminated).count() as u32
            };
            let ended_before = ended(&unheard);
            watch.no_nic_replaced += terminate_late(
                &cfg,
                late_by_region,
                &mut unheard,
                &mut heard,
                &mut hellos,
                &mut read_rx,
                &mut failed,
                &hello_failures,
                deadline,
                &mut errors,
            )
            .await;
            watch.silent |= unheard.values().any(|u| u.given_up);
            if want > 0 && !spent && !replacing.is_subset(&drained) {
                watch.lost_replacements += ended(&unheard).saturating_sub(ended_before);
                if watch.lost_replacements >= cfg.awake_hosts {
                    tracing::warn!(hosts = ?replacing, lost = watch.lost_replacements,
                        "no replacement's agent said hello: keeping the host with a dead GPU until the next wake");
                }
            }
            let gone = |id: &String| unheard.get(id).is_some_and(|u| u.terminated);
            for cached in &mut last_serving {
                cached.retain(|id| !gone(id));
            }
            recent.retain(|id, _| !gone(id));
            if let (true, Some(every)) = (want > 0, cfg.console_probe) {
                start_reads(&cfg, every, &mut unheard, &heard, &drained, &read_tx);
            }
        }
        let ended = Instant::now();
        for (region, hosts) in cfg.regions.iter().zip(&listed) {
            if hosts.is_none() {
                note_failure(&mut failed, region.clone(), ended);
            }
        }
        // The hosts kept for the awake capacity, once every region is listed and holds that
        // many: the side then needs no place for a GPU no connected host listed (#1517).
        // Only the GPU hosts are the wall's: pages mode's host and the Starts host have no
        // GPU, and are no hosts of a wake's record.
        let gpu = cfg.class == HostClass::Gpu;
        let expected = expected_hosts(&listed, want, &leaving);
        if gpu && last_expected.as_ref() != Some(&expected) {
            handle
                .send(Event::HostsExpected {
                    at: 0,
                    hosts: expected.clone(),
                })
                .await;
            last_expected = Some(expected);
        }
        if gpu && watching {
            handle
                .send(Event::ScaleInstances {
                    at: 0,
                    instances: report,
                })
                .await;
        }
        // The state says that EC2 is short of the Starts host, which the GPU hosts stand in for.
        if cfg.class == HostClass::Starts {
            let known = errors.is_empty() && !watch.silent;
            let now_short = watch.shortage.clone().filter(|_| known);
            if now_short != told_shortage {
                handle
                    .send(Event::StartsShortage {
                        at: 0,
                        codes: now_short.clone().unwrap_or_default(),
                    })
                    .await;
                told_shortage = now_short;
            }
            // How far EC2 has got with it, for the page to say while the GPU hosts stand in.
            // Whatever else went wrong: a host that is gone must not be timed on. Only a
            // region that was not listed leaves it unknown.
            let host_in = |state: &str| {
                let mut hosts = listed.iter().flatten().flatten();
                hosts.find(|h| h.state == state).map(|h| h.id.clone())
            };
            let boot = if want == 0 {
                Some((None, None))
            } else if let Some(id) = host_in("running") {
                Some((Some(StartsStep::Booted), Some(id)))
            } else if let Some(id) = host_in("pending").or_else(|| recent.keys().next().cloned()) {
                Some((Some(StartsStep::InstancePending), Some(id)))
            } else {
                listed.iter().all(Option::is_some).then_some((None, None))
            };
            if boot.is_some() && boot != told_boot {
                let (step, instance) = boot.clone().unwrap_or_default();
                let event = Event::StartsBoot {
                    at: 0,
                    step,
                    instance,
                };
                handle.send(event).await;
                told_boot = boot;
            }
        }
        if !errors.is_empty() {
            reported = true;
            degraded(&handle, cfg.class.component(), &errors.join("; ")).await;
        } else if reported || changed {
            reported = false;
            healthy(&handle, cfg.class.component()).await;
        }
        let mut wait = if state == "waking" || busy || !errors.is_empty() {
            cfg.poll
        } else if want == 0 {
            // A lost launch, or a launched host no list has shown going, is followed at `poll`.
            if tokens.is_empty() && recent.is_empty() {
                ASLEEP_CHECK
            } else {
                cfg.poll
            }
        } else {
            cfg.liveness
        };
        // The next agent deadline still ahead ends the wait: one already passed was acted on
        // in this pass, or its terminate failed and waits for the next poll.
        if let (true, Some(deadline)) = (want > 0, cfg.agent_deadline) {
            let next = unheard
                .iter()
                .filter(|(id, u)| {
                    !u.terminated && !heard.contains_key(*id) && !drained.contains(*id)
                })
                .map(|(_, u)| due(u, failed.get(&u.region).copied(), deadline))
                .filter(|t| *t > now)
                .min();
            if let Some(t) = next {
                wait = wait.min(t.saturating_duration_since(Instant::now()));
            }
            // So does the next console read before a deadline.
            let next = unheard
                .iter()
                .filter(|(id, u)| {
                    cfg.console_probe.is_some()
                        && !u.terminated
                        && !u.no_nic
                        && !u.probing
                        && !heard.contains_key(*id)
                        && !drained.contains(*id)
                })
                .map(|(_, u)| u.next_probe)
                .filter(|t| *t > now)
                .min();
            if let Some(t) = next {
                wait = wait.min(t.saturating_duration_since(Instant::now()));
            }
        }
        // A hello only spares a host, so it is recorded without starting a pass.
        let until = Instant::now() + wait;
        loop {
            tokio::select! {
                r = power.changed() => { if r.is_err() { return } break }
                notice = draining.recv() => {
                    let Some(notice) = notice else { return };
                    note(notice, &mut replacing, &mut drained);
                    break
                },
                id = hellos.recv() => match id {
                    Some(id) => { heard.insert(id, Instant::now()); }
                    None => return,
                },
                _ = hello_failures.wake.notified() => hello_failures.drain_into(&mut failed),
                // A console that shows no NIC starts a pass, which replaces the host.
                Some(read) = read_rx.recv() => {
                    if take_read(&mut unheard, &heard, read, noun) { break }
                },
                _ = tokio::time::sleep_until(until) => break,
            }
        }
    }
}

/// How often [`retire`] lists a region that shows no host, or cannot be listed.
const RETIRE_CHECK: Duration = Duration::from_secs(15);

/// How long the coordinator a deploy replaces may still run, and launch, beside this one. ECS
/// takes it from its load balancer first (`deregistration_delay`, 10 s for the coordinators'
/// target groups in ejc3/aws), then stops it, and kills it at the task's `stopTimeout`: unset
/// there, so 30 s, and counted here at the 120 s that Fargate allows at most.
const PREDECESSOR_DRAIN: Duration = Duration::from_secs(10 + 120);

/// How long a retired region's lists must show no host before it is done with: the last launch
/// of the coordinator before this one, and [`LIST_GRACE`] for the lists to name it.
const RETIRE_QUIET: Duration =
    Duration::from_secs(PREDECESSOR_DRAIN.as_secs() + LIST_GRACE.as_secs());

/// Terminate every host of `r`'s class left in its region, then report the region empty
/// (`Event::HostsRetired`) once its lists have shown none for [`RETIRE_QUIET`]. Starts once
/// this coordinator owns the state object: before that another coordinator, which may still
/// have the class's templates, may be running these hosts.
pub async fn retire(r: RetiredHosts, mut owned: watch::Receiver<bool>, handle: Handle) {
    if owned.wait_for(|o| *o).await.is_err() {
        return;
    }
    let (class, region) = (r.class, r.region.as_str());
    let component = format!("{}-retired-{region}", class.component());
    tracing::info!(%region, class = class.noun(),
        "no template of this class names the region any more; terminating the hosts left there");
    let mut empty_since: Option<Instant> = None;
    let mut reported = false;
    while !handle.cmds.is_closed() {
        let ids = r.driver.hosts(region).await.map(|hosts| {
            let present = hosts.into_iter().filter(Host::present);
            present.map(|h| h.id).collect::<Vec<_>>()
        });
        let mut wait = RETIRE_CHECK;
        let failed = match ids {
            Ok(ids) if ids.is_empty() => {
                let since = *empty_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= RETIRE_QUIET {
                    if reported {
                        healthy(&handle, &component).await;
                    }
                    tracing::info!(%region, class = class.noun(), "no host left in the region");
                    r.emptied.store(true, Ordering::Relaxed);
                    handle
                        .send(Event::HostsRetired {
                            at: 0,
                            class: class.purpose().into(),
                            region: region.into(),
                        })
                        .await;
                    return;
                }
                None
            }
            Ok(ids) => {
                empty_since = None;
                match r.driver.terminate(region, &ids).await {
                    Ok(()) => {
                        tracing::info!(%region, instances = ?ids, "terminating {}s of a class with no template here", class.noun());
                        wait = Duration::from_secs(2);
                        None
                    }
                    Err(e) => Some(format!("{region}: terminating {}: {e:#}", ids.join(", "))),
                }
            }
            Err(e) => {
                empty_since = None;
                Some(format!("{region}: {e:#}"))
            }
        };
        if let Some(why) = &failed {
            tracing::warn!(%region, error = %why, "emptying a region of its {}s failed", class.noun());
            degraded(&handle, &component, why).await;
        } else if reported {
            healthy(&handle, &component).await;
        }
        reported = failed.is_some();
        tokio::time::sleep(wait).await;
    }
}

/// Read the console of every host of `unheard` whose read before its deadline is due (one
/// task each, bounded by [`REQUEST_TIMEOUT`], answering on `tx`), and set its next read
/// `every` later: not terminated, not heard from, not draining, not already showing
/// [`NO_NIC`], and with no read in flight.
fn start_reads(
    cfg: &HostConfig,
    every: Duration,
    unheard: &mut HashMap<String, Unheard>,
    heard: &HashMap<String, Instant>,
    drained: &BTreeSet<String>,
    tx: &tokio::sync::mpsc::UnboundedSender<ConsoleRead>,
) {
    let now = Instant::now();
    for (id, u) in unheard.iter_mut().filter(|(id, u)| {
        !u.terminated
            && !u.no_nic
            && !u.probing
            && now >= u.next_probe
            && !heard.contains_key(*id)
            && !drained.contains(*id)
    }) {
        u.probing = true;
        u.next_probe = now + every;
        let (driver, tx, region, id) =
            (cfg.driver.clone(), tx.clone(), u.region.clone(), id.clone());
        tokio::spawn(async move {
            let text = match tokio::time::timeout(REQUEST_TIMEOUT, driver.console(&region, &id))
                .await
            {
                Ok(Ok(text)) => Some(text),
                Ok(Err(e)) => {
                    tracing::debug!(%region, instance = %id, error = %format!("{e:#}"),
                        "reading the console of a host not heard from yet failed");
                    None
                }
                Err(_) => {
                    tracing::debug!(%region, instance = %id, timeout_s = REQUEST_TIMEOUT.as_secs(),
                        "reading the console of a host not heard from yet got no answer");
                    None
                }
            };
            let _ = tx.send(ConsoleRead {
                id,
                asked: now,
                text,
            });
        });
    }
}

/// Take in a console read made before a host's deadline: keep the device lines of its first
/// answer, and mark the host when the console shows [`NO_NIC`]. True when it newly shows it
/// for a host still waited on (not terminated, not heard from).
fn take_read(
    unheard: &mut HashMap<String, Unheard>,
    heard: &HashMap<String, Instant>,
    read: ConsoleRead,
    noun: &str,
) -> bool {
    let Some(u) = unheard.get_mut(&read.id) else {
        return false;
    };
    u.probing = false;
    let Some(text) = read.text else {
        return false;
    };
    if u.first_read.is_none() && !text.is_empty() {
        let lines = device_lines(&text)
            .into_iter()
            .map(|l| cut_line(l).0.to_string())
            .collect();
        u.first_read = Some((read.asked.saturating_duration_since(u.since), lines));
    }
    if u.no_nic || u.terminated || heard.contains_key(&read.id) || !text.contains(NO_NIC) {
        return false;
    }
    u.no_nic = true;
    tracing::warn!(region = %u.region, instance = %read.id,
        waited_s = read.asked.saturating_duration_since(u.since).as_secs(), cause = NO_NIC,
        "the console of a {noun} whose agent has not said hello shows it booted with no network interface");
    true
}

/// Record a failed listing of `region` at `at`, keeping the latest.
fn note_failure(failed: &mut HashMap<String, Instant>, region: String, at: Instant) {
    let t = failed.entry(region).or_insert(at);
    *t = (*t).max(at);
}

/// Terminate the hosts of `late` (by region) whose agent never said hello. First every one's
/// console is read and logged, once per terminate it is due for (again after a deferral) and
/// all at the same time ([`log_consoles`]), so
/// a pass waits one request timeout for them however many regions it covers. Then, just
/// before each region's request, the hellos and the hello checks' failed listings that
/// arrived meanwhile are taken in: a host heard from is kept, and so is one whose region's
/// listing failed so that it is no longer [`due`]. What remains is the window of a request's
/// own setup (credentials, signing, the round trip), and a hello lost in it costs one
/// replacement boot, for a host silent for the whole deadline. A host whose console showed
/// [`NO_NIC`] is not deferred for a failed listing, as its agent cannot dial at all. Its
/// terminate is early only if it is sent before the host is due; each host terminated early
/// is charged to the wake once, before the request, and stays charged whatever the answer,
/// as a request whose answer is lost may have taken effect. Returns how many it charged.
/// The device lines of each host's first console read before its deadline are logged after
/// the deadline's reads, and after the reads that answered meanwhile are taken in.
#[allow(clippy::too_many_arguments)]
async fn terminate_late(
    cfg: &HostConfig,
    late: Vec<(String, Vec<Late>)>,
    unheard: &mut HashMap<String, Unheard>,
    heard: &mut HashMap<String, Instant>,
    hellos: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    reads: &mut tokio::sync::mpsc::UnboundedReceiver<ConsoleRead>,
    failed: &mut HashMap<String, Instant>,
    hello_failures: &HelloListingFailures,
    deadline: Duration,
    errors: &mut Vec<String>,
) -> u32 {
    let mut early = 0;
    if late.is_empty() {
        return early;
    }
    let noun = cfg.class.noun();
    let unread: Vec<(String, String)> = late
        .iter()
        .flat_map(|(region, hosts)| hosts.iter().map(move |l| (region, &l.id)))
        .filter(|(_, id)| unheard.get(*id).is_some_and(|u| !u.console_read))
        .map(|(region, id)| (region.clone(), id.clone()))
        .collect();
    log_consoles(&*cfg.driver, &unread, noun).await;
    // A first read before the deadline can answer while the deadline's reads run.
    while let Ok(read) = reads.try_recv() {
        take_read(unheard, heard, read, noun);
    }
    for (region, id) in &unread {
        if let Some((after, lines)) = unheard.get(id).and_then(|u| u.first_read.as_ref()) {
            for line in lines {
                tracing::warn!(%region, instance = %id, read_after_s = after.as_secs(),
                    console = ?line,
                    "a line of an earlier console read names the network device of a {noun} whose agent never said hello");
            }
        }
    }
    for (_, id) in &unread {
        if let Some(u) = unheard.get_mut(id) {
            u.console_read = true;
        }
    }
    for (region, hosts) in late {
        while let Ok(id) = hellos.try_recv() {
            heard.insert(id, Instant::now());
        }
        hello_failures.drain_into(failed);
        let now = Instant::now();
        let failed_at = failed.get(&region).copied();
        let (hosts, deferred): (Vec<_>, Vec<_>) = hosts.into_iter().partition(|l| {
            l.no_nic
                || unheard
                    .get(&l.id)
                    .is_none_or(|u| now >= due(u, failed_at, deadline))
        });
        for Late { id, .. } in &deferred {
            // Its console is read again when it is terminated, so the log holds what it
            // printed during the redial it was kept for.
            if let Some(u) = unheard.get_mut(id) {
                u.console_read = false;
            }
            tracing::info!(%region, instance = %id,
                "a listing of its region failed while a {noun}'s deadline terminate was prepared; keeping it until its agent can dial again");
        }
        let (hosts, spared): (Vec<_>, Vec<_>) =
            hosts.into_iter().partition(|l| !heard.contains_key(&l.id));
        for Late { id, .. } in &spared {
            tracing::info!(%region, instance = %id,
                "the agent of a {noun} said hello just before its deadline terminate; keeping it");
        }
        if hosts.is_empty() {
            continue;
        }
        let ids: Vec<String> = hosts.iter().map(|l| l.id.clone()).collect();
        // Early is decided now, against the deadline: a host chosen early whose deadline
        // passed while its console was read goes as a deadline terminate.
        let mut sent_early: Vec<&str> = Vec::new();
        for l in hosts.iter().filter(|l| l.no_nic) {
            let Some(u) = unheard.get_mut(&l.id) else {
                continue;
            };
            if u.charged || now < due(u, failed_at, deadline) {
                sent_early.push(&l.id);
                if !u.charged {
                    u.charged = true;
                    early += 1;
                }
            }
        }
        for id in &ids {
            if let Some(u) = unheard.get_mut(id) {
                u.given_up = true;
            }
        }
        match cfg.driver.terminate(&region, &ids).await {
            Ok(()) => {
                for Late { id, waited, .. } in &hosts {
                    if sent_early.contains(&id.as_str()) {
                        tracing::warn!(%region, instance = %id, waited_s = waited.as_secs(),
                            deadline_s = deadline.as_secs(), cause = NO_NIC,
                            "terminating a {noun} whose agent never said hello before its deadline: its console shows it booted with no network interface");
                    } else {
                        tracing::warn!(%region, instance = %id, waited_s = waited.as_secs(),
                            deadline_s = deadline.as_secs(),
                            "terminating a {noun} whose agent never said hello");
                    }
                    if let Some(u) = unheard.get_mut(id) {
                        u.terminated = true;
                    }
                }
            }
            Err(e) => {
                tracing::warn!(%region, instances = ?ids, error = %format!("{e:#}"),
                    "terminating {noun}s whose agent never said hello failed");
                errors.push(format!("{region}: {e:#}"));
            }
        }
    }
    early
}

/// Read the console of each (region, instance) of `hosts` (one call each, all at the same
/// time, each bounded by [`REQUEST_TIMEOUT`]) and log its last [`CONSOLE_LINES`] lines at
/// warn, one event per line naming the instance, so each survives a log pipeline that splits
/// on newlines; a line longer than [`CONSOLE_LINE_CHARS`] characters is cut there and says
/// so. Before them, the first [`CONSOLE_LINES`] lines anywhere in the console that name the
/// network device ([`names_the_nic`]) are logged the same way, or that none does: when a
/// host booted with no NIC its last lines are all cloud-init's retries. A read that fails or
/// gets no answer is logged once; the caller terminates regardless.
async fn log_consoles(driver: &dyn HostDriver, hosts: &[(String, String)], noun: &str) {
    let reads = hosts.iter().map(|(region, id)| async move {
        (
            region,
            id,
            tokio::time::timeout(REQUEST_TIMEOUT, driver.console(region, id)).await,
        )
    });
    for (region, id, got) in futures_util::future::join_all(reads).await {
        let text = match got {
            Ok(Ok(text)) => text,
            Ok(Err(e)) => {
                tracing::warn!(%region, instance = %id, error = %format!("{e:#}"),
                    "reading the console of a {noun} whose agent never said hello failed; terminating it anyway");
                continue;
            }
            Err(_) => {
                tracing::warn!(%region, instance = %id, timeout_s = REQUEST_TIMEOUT.as_secs(),
                    "reading the console of a {noun} whose agent never said hello got no answer; terminating it anyway");
                continue;
            }
        };
        let devices = device_lines(&text);
        if devices.is_empty() && !text.is_empty() {
            tracing::warn!(%region, instance = %id,
                "the console of a {noun} whose agent never said hello names no network device (no eligible NIC, ena, PCI network device or pciehp line)");
        }
        for line in devices {
            match cut_line(line) {
                (line, None) => tracing::warn!(%region, instance = %id, console = ?line,
                    "a console line names the network device of a {noun} whose agent never said hello"),
                (line, Some(chars)) => tracing::warn!(%region, instance = %id, console = ?line,
                    truncated_from_chars = chars,
                    "a console line names the network device of a {noun} whose agent never said hello"),
            }
        }
        let lines = last_lines(&text, CONSOLE_LINES);
        if lines.is_empty() {
            tracing::warn!(%region, instance = %id, "the console of a {noun} whose agent never said hello is empty");
        }
        for (n, line) in lines.iter().enumerate() {
            match line.char_indices().nth(CONSOLE_LINE_CHARS) {
                None => tracing::warn!(%region, instance = %id, line = n + 1, lines = lines.len(),
                    console = ?line, "console of a {noun} whose agent never said hello"),
                Some((cut, _)) => tracing::warn!(%region, instance = %id, line = n + 1,
                    lines = lines.len(), console = ?&line[..cut],
                    truncated_from_chars = line.chars().count(),
                    "console of a {noun} whose agent never said hello"),
            }
        }
    }
}

/// `line` cut to [`CONSOLE_LINE_CHARS`] characters on a character boundary, with its length
/// in characters when it was cut.
fn cut_line(line: &str) -> (&str, Option<usize>) {
    match line.char_indices().nth(CONSOLE_LINE_CHARS) {
        None => (line, None),
        Some((cut, _)) => (&line[..cut], Some(line.chars().count())),
    }
}

/// Whether a console line says whether the host's network device came up: cloud-init's
/// [`NO_NIC`], the ENA driver (an `ena` line, "Elastic Network Adapter"), the PCI
/// enumeration of an Amazon network device (`1d0f:ec20`, `1d0f:ec21`, `1d0f:0ec2`,
/// `1d0f:1ec2`) or of any Ethernet controller (class `0x0200`), and PCIe hotplug (`pciehp`).
fn names_the_nic(line: &str) -> bool {
    const MARKS: [&str; 8] = [
        NO_NIC,
        "Elastic Network Adapter",
        "pciehp",
        "1d0f:ec20",
        "1d0f:ec21",
        "1d0f:0ec2",
        "1d0f:1ec2",
        "class 0x0200",
    ];
    MARKS.iter().any(|m| line.contains(m))
        || line
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|w| w == "ena")
}

/// The first [`CONSOLE_LINES`] lines of `text` that [`names_the_nic`], oldest first.
fn device_lines(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| names_the_nic(l))
        .take(CONSOLE_LINES)
        .collect()
}

/// The last `n` lines of `text`, oldest first.
fn last_lines(text: &str, n: usize) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().rev().take(n).collect();
    lines.reverse();
    lines
}

/// Ask `region`'s lost launches again with their tokens. Returns the instances they launched
/// that `hosts` does not list yet (now followed as pending), or `None` when one still has no
/// answer (asked again at the next poll, and nothing new is launched).
async fn reconcile(
    cfg: &HostConfig,
    region: &str,
    hosts: &[Host],
    tokens: &mut Tokens,
    on_demand: &mut Option<u32>,
    recent: &mut HashMap<String, Recent>,
    errors: &mut Vec<String>,
) -> Option<Vec<String>> {
    let mut found = Vec::new();
    let mut held = false;
    for market in [Market::Spot, Market::OnDemand] {
        let key = (region.to_string(), market);
        let Some((token, count, first, last)) = tokens.get(&key).cloned() else {
            continue;
        };
        let asked = Instant::now();
        if token_step(first, last, asked, cfg.lost_launch_ttl) != TokenStep::Ask {
            held = true;
            continue;
        }
        if let Some(t) = tokens.get_mut(&key) {
            t.3 = asked;
        }
        // A known token sends its first request's parameters again, zones included.
        match cfg.driver.launch(region, market, count, &token, &[]).await {
            Ok(got) => {
                tokens.remove(&key);
                let new: Vec<&String> = got
                    .ids
                    .iter()
                    .filter(|id| !hosts.iter().any(|h| h.id == **id))
                    .collect();
                // A listed host can disappear from the next eventually consistent list.
                // Remember every recovered live host, not only those still unlisted.
                for id in got
                    .ids
                    .iter()
                    .filter(|id| !hosts.iter().any(|h| h.id == **id && !h.live()))
                {
                    recent.entry(id.clone()).or_insert_with(|| {
                        tracing::info!(%region, instance = %id, market = market.name(), "wake: host launch accepted (answer of a lost request)");
                        Recent {
                            region: region.to_string(),
                            market,
                            zone: got.zones.get(id).cloned(),
                            asked,
                            running_reported: false,
                            told: false,
                        }
                    });
                }
                if market == Market::OnDemand {
                    // The reservation gives way to the hosts the list does not count yet.
                    if let Some(n) = on_demand.as_mut() {
                        *n = n.saturating_sub(count) + new.len() as u32;
                    }
                }
                found.extend(new.into_iter().cloned());
            }
            Err(e) => {
                tracing::warn!(%region, market = market.name(), error = %format!("{e:#}"), "asking a lost {} launch again failed", cfg.class.noun());
                errors.push(format!("{region} {}: {e:#}", market.name()));
                return None;
            }
        }
    }
    // A held token's last ask may have launched what no list names yet: launch nothing new.
    (!held).then_some(found)
}

/// What one pass of [`run`] carries through its launches.
struct Pass<'a> {
    /// The fleet's on-demand hosts, `None` when a region could not be counted.
    on_demand: &'a mut Option<u32>,
    recent: &'a mut HashMap<String, Recent>,
    tokens: &'a mut Tokens,
    errors: &'a mut Vec<String>,
    /// Set when a launch is left short by the account's quota (see [`QUOTA_CODES`]).
    quota: &'a mut Option<String>,
    /// Set when a launch is left short and every refusal is a [`shortage`].
    shortage: &'a mut Option<Vec<String>>,
}

/// The hosts the lost launches of `region` may have launched: the count of each token not
/// settled yet.
fn lost_in(tokens: &Tokens, region: &str) -> u32 {
    tokens
        .iter()
        .filter(|((r, _), _)| r == region)
        .map(|(_, (_, count, _, _))| *count)
        .sum()
}

/// A region a pass may ask to launch: listed, with no lost launch left unsettled.
struct Target<'a> {
    region: &'a str,
    /// Its host subnets' zones, read at its first spread launch of the pass.
    zones: Option<Vec<String>>,
    /// The zones of its live hosts, and of those of them that are not draining.
    every: BTreeSet<String>,
    kept: BTreeSet<String>,
    /// A request to it failed in this pass: it is asked nothing more.
    out: bool,
}

impl<'a> Target<'a> {
    /// `region`, whose list named `hosts`, with the zones of its live hosts and of the
    /// instances `recent` launched there.
    fn new(
        region: &'a str,
        hosts: &[Host],
        leaving: &BTreeSet<String>,
        recent: &HashMap<String, Recent>,
    ) -> Self {
        let mut every = BTreeSet::new();
        let mut kept = BTreeSet::new();
        let recent = recent
            .iter()
            .filter(|(_, r)| r.region == region)
            .filter_map(|(id, r)| Some((id.as_str(), r.zone.as_deref()?)));
        for (id, zone) in hosts
            .iter()
            .filter(|h| h.live())
            .filter_map(|h| Some((h.id.as_str(), h.zone.as_deref()?)))
            .chain(recent)
        {
            every.insert(zone.to_string());
            if !leaving.contains(id) {
                kept.insert(zone.to_string());
            }
        }
        Target {
            region,
            zones: None,
            every,
            kept,
            out: false,
        }
    }
}

/// Launch `short` hosts over `targets`, the open regions most preferred first: spot in each
/// region in turn, then, when spot was refused for capacity, on demand in each region in
/// turn within the fleet's on-demand cap. With `--host-spread az` each host is launched on
/// its own, one tier of [`zone_levels`] at a time, each tier asking spot in every region
/// before on demand in any. A region whose request fails is asked nothing more in the pass.
/// What it asked for may have launched, so it is asked of no other region or market in the
/// pass either: [`reconcile`] asks again with its token, and until that answers the region's
/// count is taken as launched. A refusal (no capacity, a quota) leaves the rest to the next
/// region. Returns how many were launched and whether the rest waits for capacity (as
/// opposed to an error, retried at the next poll).
async fn launch_regions(
    cfg: &HostConfig,
    targets: &mut [Target<'_>],
    short: u32,
    pass: &mut Pass<'_>,
) -> (u32, bool) {
    if cfg.spread == HostSpread::None {
        let tier = launch_tier(cfg, targets, short, None, pass).await;
        return (tier.launched, !tier.failed);
    }
    let mut launched = 0;
    let mut failed = false;
    for _ in 0..short {
        let mut placed = false;
        for level in 0..ZONE_LEVELS {
            let tier = launch_tier(cfg, targets, 1, Some(level), pass).await;
            if tier.launched > 0 {
                placed = true;
                break;
            }
            // A launch that got no answer may have placed the host: it is not asked of
            // another tier or region in this pass.
            if tier.lost > 0 {
                failed = true;
                for i in tier.failed_in {
                    targets[i].out = true;
                }
                break;
            }
            // A tier that failed and placed nothing ends the regions it failed in.
            if tier.failed {
                failed = true;
                for i in tier.failed_in {
                    targets[i].out = true;
                }
            }
        }
        if !placed {
            break;
        }
        launched += 1;
    }
    (launched, !failed)
}

/// What one tier of [`launch_regions`] got.
struct Tier {
    launched: u32,
    /// Hosts asked for by a launch that got no answer: it may have launched them, so they are
    /// not asked of another region or market in the pass. [`reconcile`] asks again.
    lost: u32,
    /// A request failed or got an answer that named no reason: retried at the next poll.
    failed: bool,
    /// The targets it failed in.
    failed_in: Vec<usize>,
}

/// Launch `count` hosts over `targets` in their zones of spread tier `level` (every subnet
/// when `None`): spot in each region in turn, then what spot refused for capacity on demand
/// in each region in turn, within the fleet's on-demand cap.
async fn launch_tier(
    cfg: &HostConfig,
    targets: &mut [Target<'_>],
    count: u32,
    level: Option<usize>,
    pass: &mut Pass<'_>,
) -> Tier {
    // Each open target's zones at this tier; a target the tier offers nothing new is skipped.
    let mut zones_of: Vec<Option<Vec<String>>> = Vec::new();
    for t in targets.iter_mut() {
        let zones = match level {
            _ if t.out => None,
            None => Some(Vec::new()),
            Some(k) => {
                if t.zones.is_none() {
                    t.zones = Some(match cfg.driver.zones(t.region).await {
                        Ok(z) => z,
                        Err(e) => {
                            // Without the zones, launch over every subnet rather than not at all.
                            tracing::warn!(region = %t.region, error = %format!("{e:#}"), "the host subnets' zones could not be read; launching without the spread");
                            pass.errors.push(format!("{} zones: {e:#}", t.region));
                            Vec::new()
                        }
                    });
                }
                let zones = t.zones.as_deref().unwrap_or_default();
                zone_levels(zones, &t.every, &t.kept)[k].clone()
            }
        };
        zones_of.push(zones);
    }
    let mut tier = Tier {
        launched: 0,
        lost: 0,
        failed: false,
        failed_in: Vec::new(),
    };
    if zones_of.iter().all(Option::is_none) {
        return tier;
    }
    let Pass {
        on_demand,
        recent,
        tokens,
        errors,
        quota: quota_refusal,
        shortage: short_of,
    } = pass;
    // Only this attempt's answer counts.
    **quota_refusal = None;
    **short_of = None;
    // Each region's refusals by the last market it was asked.
    let mut last: Vec<(String, Market, Vec<String>)> = Vec::new();
    // Spot's refusals for capacity, which on demand falls back on.
    let mut spot_refused: Vec<String> = Vec::new();
    let mut asked: Vec<(String, Vec<String>)> = Vec::new();
    for market in [Market::Spot, Market::OnDemand] {
        if tier.launched + tier.lost == count {
            break;
        }
        if market == Market::OnDemand {
            // Only what spot refused for capacity falls back, within the cap.
            if spot_refused.is_empty() {
                break;
            }
            let Some(n) = **on_demand else {
                // Asked again at the next poll, not after the capacity retry.
                tracing::warn!(regions = ?asked.iter().map(|(r, _)| r).collect::<Vec<_>>(),
                    "the fleet's on-demand hosts could not all be counted; not launching on demand");
                tier.failed = true;
                break;
            };
            let room = cfg.on_demand_max.saturating_sub(n);
            if room == 0 {
                tracing::warn!(region = %region_names(&asked), on_demand = n, cap = cfg.on_demand_max, reason = %spot_refused.join("; "),
                    "spot refused and the on-demand cap is reached; waiting for capacity");
                break;
            }
            tracing::warn!(region = %region_names(&asked), hosts = (count - tier.launched - tier.lost).min(room), reason = %spot_refused.join("; "),
                "spot launch refused; launching on demand now");
        }
        let mut round: Vec<(String, Market, Vec<String>)> = Vec::new();
        let mut asked_market = false;
        let mut asked_now: Vec<String> = Vec::new();
        for (i, t) in targets.iter_mut().enumerate() {
            let Some(zones) = &zones_of[i] else {
                continue;
            };
            if t.out {
                continue;
            }
            let region = t.region;
            let ask = count - tier.launched - tier.lost;
            if ask == 0 {
                break;
            }
            let ask = if market == Market::OnDemand {
                let room = on_demand.map_or(0, |n| cfg.on_demand_max.saturating_sub(n));
                if room == 0 {
                    break;
                }
                ask.min(room)
            } else {
                ask
            };
            if !asked.iter().any(|(r, _)| r == region) {
                asked.push((region.to_string(), zones.clone()));
            }
            asked_market = true;
            asked_now.push(region.to_string());
            let token = uuid::Uuid::new_v4().to_string();
            let at = Instant::now();
            let got = match cfg.driver.launch(region, market, ask, &token, zones).await {
                Ok(g) => g,
                Err(e) => {
                    // It may have launched: [`reconcile`] asks again with this token, and an
                    // on-demand count is reserved against the cap until then.
                    tokens.insert((region.to_string(), market), (token, ask, at, at));
                    if market == Market::OnDemand {
                        if let Some(n) = on_demand.as_mut() {
                            *n += ask;
                        }
                    }
                    tracing::warn!(%region, market = market.name(), error = %format!("{e:#}"), "launching {}s failed", cfg.class.noun());
                    errors.push(format!("{region} {}: {e:#}", market.name()));
                    t.out = true;
                    tier.failed = true;
                    tier.failed_in.push(i);
                    tier.lost += ask;
                    continue;
                }
            };
            let request_ms = at.elapsed().as_millis() as u64;
            for id in &got.ids {
                let zone = got.zones.get(id).cloned();
                tracing::info!(%region, instance = %id, market = market.name(), zone = ?zone, request_ms, "wake: host launch accepted");
                if let (Some(_), Some(z)) = (level, &zone) {
                    t.every.insert(z.clone());
                    t.kept.insert(z.clone());
                }
                recent.insert(
                    id.clone(),
                    Recent {
                        region: region.to_string(),
                        market,
                        zone,
                        asked: at,
                        running_reported: false,
                        told: false,
                    },
                );
            }
            if market == Market::OnDemand {
                if let Some(n) = on_demand.as_mut() {
                    *n += got.ids.len() as u32;
                }
            }
            tier.launched += got.ids.len() as u32;
            if !got.failed.is_empty() {
                let why = got.failed.join("; ");
                tracing::warn!(%region, market = market.name(), error = %why, "EC2 refused a {} launch", cfg.class.noun());
                errors.push(format!("{region} {}: {why}", market.name()));
                tier.failed = true;
                tier.failed_in.push(i);
            }
            if tier.launched + tier.lost < count && got.refused.is_empty() && got.failed.is_empty()
            {
                tier.failed = true;
                tier.failed_in.push(i);
                errors.push(format!(
                    "{region} {}: launched {} of {ask} and named no error",
                    market.name(),
                    got.ids.len()
                ));
            }
            if !got.refused.is_empty() {
                if market == Market::Spot {
                    spot_refused.extend(got.refused.iter().cloned());
                }
                round.push((region.to_string(), market, got.refused));
            }
        }
        // Each region keeps the refusal of the last market it was asked: one not asked on
        // demand (the cap was reached) keeps its spot refusal.
        if asked_market {
            last.retain(|(r, _, _)| !asked_now.contains(r));
            last.extend(round);
        }
    }
    if tier.launched + tier.lost < count {
        // `last` is each region's last market's: on demand's where spot fell back to it. A launch that
        // failed (not refused for capacity) is asked again at the next poll and has been
        // logged above: there is no capacity retry to name.
        let reason: Vec<&str> = last
            .iter()
            .flat_map(|(_, _, r)| r.iter().map(String::as_str))
            .collect();
        if !tier.failed {
            let zones: Vec<&Vec<String>> = asked.iter().map(|(_, z)| z).collect();
            tracing::warn!(region = %region_names(&asked), launched = tier.launched, short = count, zones = ?zones, reason = %reason.join("; "),
                "{}s still short; asking again after the capacity retry", cfg.class.noun());
            **short_of = shortage(&reason);
        }
        // A quota refusal is this account's limit, not EC2's capacity: it holds until the
        // quota is raised or the account's other hosts finish shutting down. It is reported
        // (the `scale` failure, kept by `run` until an attempt is not refused for quota, and
        // the line the degraded alarms match), and the group still asks again after the
        // capacity retry.
        let mut quota = Vec::new();
        for (region, market, refused) in &last {
            let codes: Vec<&str> = refused
                .iter()
                .map(String::as_str)
                .filter(|r| QUOTA_CODES.iter().any(|c| r.split(':').next() == Some(*c)))
                .collect();
            if !codes.is_empty() {
                let why = codes.join("; ");
                tracing::warn!(%region, market = market.name(), error = %why, "EC2 refused a {} launch", cfg.class.noun());
                quota.push(format!("{region} {}: {why}", market.name()));
            }
        }
        if !quota.is_empty() {
            **quota_refusal = Some(quota.join("; "));
        }
    }
    tier
}

/// The regions of `asked`, in the order asked, for the log.
fn region_names(asked: &[(String, Vec<String>)]) -> String {
    asked
        .iter()
        .map(|(r, _)| r.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

/// The spread tiers of [`zone_levels`].
const ZONE_LEVELS: usize = 3;

/// The zones a spread launch tries in one region, in order: those no live host of the region
/// is in, then those no serving (not draining) host is in, then every zone (empty: no
/// restriction). A tier equal to every zone, or empty, is left out; the last tier is always
/// every zone. [`zone_levels`] places these tiers at their levels, which is what a launch
/// asks by.
pub fn zone_tiers(
    zones: &[String],
    every: &BTreeSet<String>,
    serving: &BTreeSet<String>,
) -> Vec<Vec<String>> {
    let mut tiers: Vec<Vec<String>> = Vec::new();
    for avoid in [every, serving] {
        let t: Vec<String> = zones
            .iter()
            .filter(|z| !avoid.contains(*z))
            .cloned()
            .collect();
        if !t.is_empty() && t.len() < zones.len() && !tiers.contains(&t) {
            tiers.push(t);
        }
    }
    tiers.push(Vec::new());
    tiers
}

/// [`zone_tiers`] by tier: the zones no live host of the region is in, those no serving host
/// is in, and every zone, each `None` where it is empty or no different from an earlier
/// tier, and empty (no restriction) where it is every zone. A region with no live host so
/// offers every zone at the first tier, which is where a spread launch over several regions
/// asks it: spot there comes before on demand in a region whose zones all hold hosts.
pub fn zone_levels(
    zones: &[String],
    every: &BTreeSet<String>,
    serving: &BTreeSet<String>,
) -> [Option<Vec<String>>; ZONE_LEVELS] {
    let mut out: [Option<Vec<String>>; ZONE_LEVELS] = Default::default();
    // Zones that could not be read leave one launch over every subnet, at the first tier:
    // there is nothing to spread over, and a later tier would put another region's on
    // demand ahead of this region's spot.
    if zones.is_empty() {
        out[0] = Some(Vec::new());
        return out;
    }
    let mut tried: Vec<Vec<String>> = Vec::new();
    for (k, avoid) in [Some(every), Some(serving), None].into_iter().enumerate() {
        let t: Vec<String> = zones
            .iter()
            .filter(|z| avoid.is_none_or(|a| !a.contains(*z)))
            .cloned()
            .collect();
        if avoid.is_some() && t.is_empty() {
            continue;
        }
        let t = if t.len() == zones.len() {
            Vec::new()
        } else {
            t
        };
        if tried.contains(&t) {
            continue;
        }
        tried.push(t.clone());
        out[k] = Some(t);
    }
    out
}

async fn degraded(handle: &Handle, component: &str, reason: &str) {
    handle
        .send(Event::Degraded {
            at: 0,
            component: component.into(),
            reason: Some(reason.to_string()),
        })
        .await;
}

async fn healthy(handle: &Handle, component: &str) {
    handle
        .send(Event::Degraded {
            at: 0,
            component: component.into(),
            reason: None,
        })
        .await;
}

/// Errors EC2 gives when it has no capacity (or no quota) for a market, as opposed to a
/// broken request: a spot request refused with one of these falls back to on demand.
pub const CAPACITY_CODES: &[&str] = &[
    "InsufficientInstanceCapacity",
    "InsufficientCapacity",
    "InsufficientHostCapacity",
    "UnfulfillableCapacity",
    "MaxSpotInstanceCountExceeded",
    "SpotMaxPriceTooLow",
    "VcpuLimitExceeded",
    "Unsupported",
];

/// The [`CAPACITY_CODES`] that are this account's quotas rather than EC2's capacity: a pass
/// left short by one of them marks the coordinator degraded.
pub const QUOTA_CODES: &[&str] = &["VcpuLimitExceeded", "MaxSpotInstanceCountExceeded"];

/// The [`CAPACITY_CODES`] that say EC2 has no such instance to give, or none at the price: neither
/// a quota nor `Unsupported`, which is a type its zones do not offer.
pub const SHORTAGE_CODES: &[&str] = &[
    "InsufficientInstanceCapacity",
    "InsufficientCapacity",
    "InsufficientHostCapacity",
    "UnfulfillableCapacity",
    "SpotMaxPriceTooLow",
];

/// The codes of `refusals` (each `<code>: <message>`), without repeats, when every one of them is
/// a shortage; `None` with any other among them, or with none at all.
fn shortage(refusals: &[&str]) -> Option<Vec<String>> {
    let mut codes: Vec<String> = Vec::new();
    for r in refusals {
        let code = r.split(':').next().unwrap_or_default();
        if !SHORTAGE_CODES.contains(&code) {
            return None;
        }
        if !codes.iter().any(|c| c == code) {
            codes.push(code.to_string());
        }
    }
    (!codes.is_empty()).then_some(codes)
}

/// EC2 on AWS: `CreateFleet` (type `instant`) over the region's host templates and
/// subnets, `DescribeInstances` by tag, `TerminateInstances`.
pub struct AwsHosts {
    /// The host launch templates of each region.
    pub templates: BTreeMap<String, Vec<String>>,
    /// The template regions, in the order their first template was given: the order a
    /// group asks them in.
    order: Vec<String>,
    /// The subnets of each region hosts may launch in.
    pub subnets: BTreeMap<String, Vec<String>>,
    /// Tagged on every host (`Fleet=<name>`); only this fleet's hosts are listed.
    pub fleet: String,
    /// Tagged on every host as `Purpose=<class purpose>`; only the class's hosts are listed.
    pub class: HostClass,
    /// Per-region API base; default `https://ec2.<region>.amazonaws.com`.
    pub endpoints: BTreeMap<String, String>,
    /// How long a template's instance type is reused before it is read again.
    pub template_type_ttl: Duration,
    /// Each template's instance type, as its validated default says, and when it was read.
    types: Mutex<HashMap<(String, String), (String, Instant)>>,
    /// The on-demand rate of every type the group may launch (built in, and `--spend-rates`):
    /// the spend meter and the daily cap price instances by it, so a template whose type has
    /// none is not launched ([`unpriced_launch`]).
    rates: BTreeMap<String, f64>,
    /// By ClientToken, the parameters of each CreateFleet that got no decision, and when they
    /// were sent. A retry with the token sends them again unchanged: EC2 refuses a token with
    /// other parameters (IdempotentParameterMismatch), and the template's instance type can
    /// change between the two requests.
    unanswered: Mutex<HashMap<String, (QueryParams, Instant)>>,
    /// Per region, each host subnet's availability zone, read once (a subnet never moves).
    subnet_zones: Mutex<HashMap<String, BTreeMap<String, String>>>,
    chain: CredentialChain,
    http: reqwest::Client,
}

/// How long a template's instance type is reused before it is read again, by default.
const TEMPLATE_TYPE_TTL: Duration = Duration::from_secs(300);

/// An EC2 query request's parameters, in order.
type QueryParams = Vec<(String, String)>;

/// How long an unanswered CreateFleet's parameters are kept for a retry with its token.
const UNANSWERED_TTL: Duration = Duration::from_secs(24 * 3600);

impl AwsHosts {
    /// The GPU hosts' driver.
    pub fn new(templates: &[Regional], subnets: &[Regional], fleet: String) -> Result<Self> {
        AwsHosts::for_class(templates, subnets, fleet, HostClass::Gpu)
    }

    /// A driver that lists and terminates `class`'s hosts and launches none: it has no
    /// template in any region.
    pub fn without_templates(fleet: String, class: HostClass) -> Result<Self> {
        AwsHosts::for_class(&[], &[], fleet, class)
    }

    /// The driver of `class`'s hosts, launching only types the built-in rates price
    /// ([`AwsHosts::priced_by`] gives it the coordinator's).
    pub fn for_class(
        templates: &[Regional],
        subnets: &[Regional],
        fleet: String,
        class: HostClass,
    ) -> Result<Self> {
        let (template_flag, subnet_flag) = class.flags();
        let mut t: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut order: Vec<String> = Vec::new();
        for r in templates {
            if !t.contains_key(&r.region) {
                order.push(r.region.clone());
            }
            t.entry(r.region.clone()).or_default().push(r.name.clone());
        }
        let mut s: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for r in subnets {
            s.entry(r.region.clone()).or_default().push(r.name.clone());
        }
        for region in t.keys() {
            anyhow::ensure!(
                s.contains_key(region),
                "{template_flag} in {region} needs a {subnet_flag} in {region}"
            );
        }
        for region in s.keys() {
            anyhow::ensure!(
                t.contains_key(region),
                "{subnet_flag} in {region} has no {template_flag} in {region}"
            );
        }
        Ok(AwsHosts {
            templates: t,
            order,
            subnets: s,
            fleet,
            class,
            endpoints: BTreeMap::new(),
            template_type_ttl: TEMPLATE_TYPE_TTL,
            types: Mutex::new(HashMap::new()),
            rates: super::spend::DEFAULT_ON_DEMAND
                .iter()
                .map(|(t, r)| (t.to_string(), *r))
                .collect(),
            unanswered: Mutex::new(HashMap::new()),
            subnet_zones: Mutex::new(HashMap::new()),
            chain: CredentialChain::new()?,
            http: crate::tls_provider::client_builder()
                .timeout(REQUEST_TIMEOUT)
                .build()?,
        })
    }

    /// The driver, launching only types `rates` prices (built in and `--spend-rates`).
    pub fn priced_by(mut self, rates: BTreeMap<String, f64>) -> Self {
        self.rates = rates;
        self
    }

    /// Whether this driver may launch `instance_type`: its table has a rate for it.
    pub fn prices(&self, instance_type: &str) -> bool {
        self.rates.contains_key(instance_type)
    }

    /// The regions with host templates, in the order their first template was given: most
    /// preferred first.
    pub fn regions(&self) -> Vec<String> {
        self.order.clone()
    }

    fn base(&self, region: &str) -> String {
        self.endpoints
            .get(region)
            .cloned()
            .unwrap_or_else(|| format!("https://ec2.{region}.amazonaws.com"))
    }

    /// One EC2 query call; the answer's XML, or its error code and message.
    async fn call(
        &self,
        region: &str,
        params: &[(String, String)],
    ) -> Result<String, (String, String)> {
        let mut body = String::from("Version=2016-11-15");
        for (k, v) in params {
            body.push('&');
            body.push_str(&uri_encode(k));
            body.push('=');
            body.push_str(&uri_encode(v));
        }
        let (status, bytes) = signed(
            &self.chain,
            &self.http,
            &self.base(region),
            reqwest::Method::POST,
            "/",
            "",
            region,
            "ec2",
            &[(
                "content-type",
                "application/x-www-form-urlencoded; charset=utf-8".into(),
            )],
            body.into_bytes(),
        )
        .await
        .map_err(|e| (String::new(), format!("{e:#}")))?;
        let xml = String::from_utf8_lossy(&bytes).to_string();
        if status.is_success() {
            return Ok(xml);
        }
        Err((
            xml_tag(&xml, "Code").unwrap_or_default(),
            format!(
                "EC2 in {region} answered {status}: {}",
                xml_tag(&xml, "Message").unwrap_or_default()
            ),
        ))
    }

    /// The instance type of `template`'s validated default in `region`, read at most once per
    /// `template_type_ttl`.
    async fn template_type(&self, region: &str, template: &str) -> Result<String> {
        let key = (region.to_string(), template.to_string());
        if let Some((ty, at)) = self.types.lock().unwrap().get(&key) {
            if at.elapsed() < self.template_type_ttl {
                return Ok(ty.clone());
            }
        }
        let xml = self
            .call_ok(
                region,
                &[
                    p("Action", "DescribeLaunchTemplateVersions"),
                    p("LaunchTemplateName", template),
                    p("LaunchTemplateVersion.1", "$Default"),
                ],
            )
            .await
            .with_context(|| format!("reading launch template {template} in {region}"))?;
        let ty = xml_tag(&xml, "instanceType")
            .filter(|t| !t.is_empty())
            .with_context(|| {
                format!("launch template {template} in {region} names no instance type")
            })?;
        self.types
            .lock()
            .unwrap()
            .insert(key, (ty.clone(), Instant::now()));
        Ok(ty)
    }

    /// Each host subnet of `region` and its availability zone (DescribeSubnets), read once.
    async fn subnet_zones(&self, region: &str) -> Result<BTreeMap<String, String>> {
        if let Some(z) = self.subnet_zones.lock().unwrap().get(region) {
            return Ok(z.clone());
        }
        let subnets = self
            .subnets
            .get(region)
            .with_context(|| format!("no host subnet in {region}"))?;
        let mut params = vec![p("Action", "DescribeSubnets")];
        for (i, s) in subnets.iter().enumerate() {
            params.push(p(format!("SubnetId.{}", i + 1), s.as_str()));
        }
        let xml = self
            .call_ok(region, &params)
            .await
            .with_context(|| format!("reading the host subnets of {region}"))?;
        let zones = parse_subnet_zones(&xml);
        if let Some(s) = subnets.iter().find(|s| !zones.contains_key(*s)) {
            bail!("DescribeSubnets in {region} did not name the zone of {s}");
        }
        self.subnet_zones
            .lock()
            .unwrap()
            .insert(region.to_string(), zones.clone());
        Ok(zones)
    }

    async fn call_ok(&self, region: &str, params: &[(String, String)]) -> Result<String> {
        self.call(region, params)
            .await
            .map_err(|(code, msg)| anyhow::anyhow!("{code}: {msg}"))
    }
}

fn p(k: impl Into<String>, v: impl Into<String>) -> (String, String) {
    (k.into(), v.into())
}

/// Why a launch over `templates` (each template name with its instance type) in `region` is
/// refused, or `None`: every type needs an on-demand rate in `rates`. The spend meter charges
/// an instance at its type's rate and the daily cap is computed from the rates, so launching a
/// type the coordinator cannot price would leave the cap without a bound on it. An instance
/// already running with such a type is still metered, at the highest rate known.
pub fn unpriced_launch(
    region: &str,
    templates: &[(String, String)],
    rates: &BTreeMap<String, f64>,
) -> Option<String> {
    let (template, ty) = templates.iter().find(|(_, ty)| !rates.contains_key(ty))?;
    Some(format!(
        "launch template {template} in {region} starts {ty}, which has no on-demand rate: not \
         launched; add it with --spend-rates {ty}=<USD per hour> or to spend::DEFAULT_ON_DEMAND"
    ))
}

/// The `CreateFleet` (instant) parameters for `count` hosts in `market` over `templates` x
/// `subnets`, tagged for `fleet` and `purpose` (the class's `Purpose`). `templates` pairs each template name with its instance
/// type, which every override names: IAM checks `ec2:InstanceType` on the fleet's instances,
/// and for `CreateFleet` it takes that key only from the request, not from the template.
pub fn create_fleet_params(
    templates: &[(String, String)],
    subnets: &[String],
    market: Market,
    count: u32,
    fleet: &str,
    purpose: &str,
    token: &str,
) -> Vec<(String, String)> {
    let mut v = vec![
        p("Action", "CreateFleet"),
        p("Type", "instant"),
        p("ClientToken", token),
        p(
            "TargetCapacitySpecification.TotalTargetCapacity",
            count.to_string(),
        ),
        p(
            "TargetCapacitySpecification.DefaultTargetCapacityType",
            market.name(),
        ),
    ];
    match market {
        Market::Spot => {
            v.push(p(
                "TargetCapacitySpecification.SpotTargetCapacity",
                count.to_string(),
            ));
            v.push(p(
                "SpotOptions.AllocationStrategy",
                "price-capacity-optimized",
            ));
            v.push(p("SpotOptions.InstanceInterruptionBehavior", "terminate"));
        }
        Market::OnDemand => {
            v.push(p(
                "TargetCapacitySpecification.OnDemandTargetCapacity",
                count.to_string(),
            ));
        }
    }
    for (i, (t, ty)) in templates.iter().enumerate() {
        let c = format!("LaunchTemplateConfigs.{}", i + 1);
        v.push(p(
            format!("{c}.LaunchTemplateSpecification.LaunchTemplateName"),
            t.as_str(),
        ));
        v.push(p(
            format!("{c}.LaunchTemplateSpecification.Version"),
            "$Default",
        ));
        for (j, s) in subnets.iter().enumerate() {
            v.push(p(format!("{c}.Overrides.{}.SubnetId", j + 1), s.as_str()));
            v.push(p(
                format!("{c}.Overrides.{}.InstanceType", j + 1),
                ty.as_str(),
            ));
        }
    }
    for (i, (k, val)) in [
        ("Name", purpose),
        ("Purpose", purpose),
        ("Fleet", fleet),
        ("Market", market.name()),
    ]
    .into_iter()
    .enumerate()
    {
        let n = i + 1;
        if n == 1 {
            v.push(p("TagSpecification.1.ResourceType", "instance"));
        }
        v.push(p(format!("TagSpecification.1.Tag.{n}.Key"), k));
        v.push(p(format!("TagSpecification.1.Tag.{n}.Value"), val));
    }
    v
}

/// Every `<item>` value of every `<name>` list of `xml`.
fn items_of(xml: &str, name: &str) -> Vec<String> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        let Some(end) = after.find(&close) else { break };
        let mut inner = &after[..end];
        while let Some(j) = inner.find("<item>") {
            let a = &inner[j + "<item>".len()..];
            let Some(k) = a.find("</item>") else { break };
            out.push(a[..k].trim().to_string());
            inner = &a[k..];
        }
        rest = &after[end..];
    }
    out
}

/// The text of a GetConsoleOutput answer: its `output` element, base64, decoded (lossily, as
/// a console can print anything). No `output` is an empty console.
pub fn parse_console_output(xml: &str) -> Result<String> {
    let Some(b64) = xml_tag(xml, "output") else {
        return Ok(String::new());
    };
    let url: String = b64
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            c => c,
        })
        .collect();
    let bytes =
        super::admission::b64url_decode(&url).context("GetConsoleOutput's output is not base64")?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Each subnet of a DescribeSubnets answer and its availability zone.
pub fn parse_subnet_zones(xml: &str) -> BTreeMap<String, String> {
    set_items(xml, "subnetSet")
        .into_iter()
        .filter_map(|seg| Some((xml_tag(seg, "subnetId")?, xml_tag(seg, "availabilityZone")?)))
        .collect()
}

/// A `CreateFleet` (instant) answer: the instances launched, and its errors split into
/// capacity refusals and everything else, each `<code>: <message>`, without repeats. Each
/// instance's zone is its subnet's in `subnet_zones` (the answer names the override's subnet).
pub fn parse_create_fleet(xml: &str, subnet_zones: &BTreeMap<String, String>) -> Launch {
    let mut out = Launch {
        ids: items_of(xml, "instanceIds"),
        ..Launch::default()
    };
    for item in set_items(xml, "fleetInstanceSet") {
        let Some(zone) = xml_tag(item, "subnetId").and_then(|s| subnet_zones.get(&s).cloned())
        else {
            continue;
        };
        for id in items_of(item, "instanceIds") {
            out.zones.insert(id, zone.clone());
        }
    }
    for item in set_items(xml, "errorSet") {
        let Some(code) = xml_tag(item, "errorCode") else {
            continue;
        };
        let msg = xml_tag(item, "errorMessage").unwrap_or_default();
        let line = format!("{code}: {msg}");
        let list = if CAPACITY_CODES.contains(&code.as_str()) {
            &mut out.refused
        } else {
            &mut out.failed
        };
        if !list.contains(&line) {
            list.push(line);
        }
    }
    out
}

/// The instances of a DescribeInstances answer, one per item of its `instancesSet` lists
/// (EC2 does not promise the order of an item's elements, so the item bounds an instance),
/// with their state and market (an instance with `<instanceLifecycle>spot` is spot; one
/// without is on demand).
/// The text of every `<name>` element in `xml`.
fn xml_all(xml: &str, name: &str) -> Vec<String> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let body = &rest[i + open.len()..];
        let Some(end) = body.find(&close) else { break };
        out.push(body[..end].trim().to_string());
        rest = &body[end..];
    }
    out
}

pub fn parse_hosts(xml: &str) -> Vec<Host> {
    set_items(xml, "instancesSet")
        .into_iter()
        .filter_map(|seg| {
            Some(Host {
                id: xml_tag(seg, "instanceId")?,
                state: xml_tag(seg, "instanceState")
                    .and_then(|s| xml_tag(&s, "name"))
                    .unwrap_or_default(),
                market: if xml_tag(seg, "instanceLifecycle").as_deref() == Some("spot") {
                    Market::Spot
                } else {
                    Market::OnDemand
                },
                sources: ["ipAddress", "publicIp", "ipv6Address", "ipv6Prefix"]
                    .iter()
                    .flat_map(|t| xml_all(seg, t))
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                zone: xml_tag(seg, "placement").and_then(|p| xml_tag(&p, "availabilityZone")),
            })
        })
        .collect()
}

#[async_trait]
impl HostDriver for AwsHosts {
    async fn hosts(&self, region: &str) -> Result<Vec<Host>> {
        let mut out: Vec<Host> = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let mut params = vec![
                p("Action", "DescribeInstances"),
                p("Filter.1.Name", "tag:Purpose"),
                p("Filter.1.Value.1", self.class.purpose()),
                p("Filter.2.Name", "tag:Fleet"),
                p("Filter.2.Value.1", self.fleet.as_str()),
            ];
            if let Some(t) = &next {
                params.push(p("NextToken", t.as_str()));
            }
            let xml = self.call_ok(region, &params).await?;
            out.extend(parse_hosts(&xml));
            next = xml_tag(&xml, "nextToken").filter(|t| !t.is_empty());
            if next.is_none() {
                break;
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out.dedup_by(|a, b| a.id == b.id);
        Ok(out)
    }

    async fn zones(&self, region: &str) -> Result<Vec<String>> {
        let zones = self.subnet_zones(region).await?;
        let mut out: Vec<String> = Vec::new();
        for s in self.subnets.get(region).into_iter().flatten() {
            if let Some(z) = zones.get(s).filter(|z| !out.contains(z)) {
                out.push(z.clone());
            }
        }
        Ok(out)
    }

    async fn launch(
        &self,
        region: &str,
        market: Market,
        count: u32,
        token: &str,
        zones: &[String],
    ) -> Result<Launch> {
        let kept = self
            .unanswered
            .lock()
            .unwrap()
            .get(token)
            .map(|(params, _)| params.clone());
        let params = match kept {
            Some(params) => params,
            None => {
                // A failure before CreateFleet is sent is a definitive one: nothing is
                // launched and no token is kept, so the next region is asked in its place.
                let not_sent = |why: String| Launch {
                    failed: vec![why],
                    ..Launch::default()
                };
                let Some(templates) = self.templates.get(region) else {
                    return Ok(not_sent(format!("no host template in {region}")));
                };
                let Some(subnets) = self.subnets.get(region) else {
                    return Ok(not_sent(format!("no host subnet in {region}")));
                };
                // The zones come from `zones`, which read the subnets' zones; a request that
                // names none of them launches over every subnet.
                let by_zone = self
                    .subnet_zones
                    .lock()
                    .unwrap()
                    .get(region)
                    .cloned()
                    .unwrap_or_default();
                let within: Vec<String> = subnets
                    .iter()
                    .filter(|s| by_zone.get(*s).is_some_and(|z| zones.contains(z)))
                    .cloned()
                    .collect();
                let subnets = if within.is_empty() {
                    subnets.clone()
                } else {
                    within
                };
                let mut typed = Vec::with_capacity(templates.len());
                for t in templates {
                    match self.template_type(region, t).await {
                        Ok(ty) => typed.push((t.clone(), ty)),
                        Err(e) => return Ok(not_sent(format!("{e:#}"))),
                    }
                }
                // Refused before any request: nothing is launched and no token is kept.
                if let Some(why) = unpriced_launch(region, &typed, &self.rates) {
                    return Ok(not_sent(why));
                }
                create_fleet_params(
                    &typed,
                    &subnets,
                    market,
                    count,
                    &self.fleet,
                    self.class.purpose(),
                    token,
                )
            }
        };
        let answer = self.call(region, &params).await;
        // Zones are named when the subnets' zones were read (`zones`, the spread's first call).
        let subnet_zones = self
            .subnet_zones
            .lock()
            .unwrap()
            .get(region)
            .cloned()
            .unwrap_or_default();
        let mut unanswered = self.unanswered.lock().unwrap();
        match answer {
            Ok(xml) => {
                unanswered.remove(token);
                Ok(parse_create_fleet(&xml, &subnet_zones))
            }
            // A request refused as a whole for capacity is a refusal like a per-pool one.
            Err((code, msg)) if CAPACITY_CODES.contains(&code.as_str()) => {
                unanswered.remove(token);
                Ok(Launch {
                    refused: vec![format!("{code}: {msg}")],
                    ..Launch::default()
                })
            }
            // No decision: the caller asks again with this token, and gets these parameters.
            Err((code, msg)) => {
                unanswered.retain(|_, (_, at)| at.elapsed() < UNANSWERED_TTL);
                unanswered
                    .entry(token.to_string())
                    .or_insert_with(|| (params, Instant::now()));
                bail!("CreateFleet: {code}: {msg}")
            }
        }
    }

    async fn terminate(&self, region: &str, ids: &[String]) -> Result<()> {
        let mut params = vec![p("Action", "TerminateInstances")];
        for (i, id) in ids.iter().enumerate() {
            params.push(p(format!("InstanceId.{}", i + 1), id.as_str()));
        }
        self.call_ok(region, &params).await.map(|_| ())
    }

    async fn console(&self, region: &str, id: &str) -> Result<String> {
        let xml = self
            .call_ok(
                region,
                &[
                    p("Action", "GetConsoleOutput"),
                    p("InstanceId", id),
                    p("Latest", "true"),
                ],
            )
            .await
            .with_context(|| format!("reading the console of {id} in {region}"))?;
        parse_console_output(&xml)
    }
}

/// Hosts in memory. Each region's spot and on-demand capacity is set by the test (`None`:
/// unlimited); a launch beyond it is refused with `InsufficientInstanceCapacity`, or with the
/// market's entry in `refusal` (e.g. `VcpuLimitExceeded: ...`) when it has one. Launched
/// hosts start in `launch_state` (default `pending`); `set_state` moves them. Every call is
/// recorded in `calls`, in order: `list <region>`, `launch <region> <market> <count>`,
/// `terminate <region> <ids>`. `fail_lists` makes that many next lists of a region fail.
/// A launch is idempotent by its token. `ambiguous` makes that many next launches that launch
/// something fail after launching, as a request whose answer is lost. `hide_new` (show, hide): each launched
/// instance is named by its region's next `show` lists, left out of the `hide` after them,
/// then named again, as an eventually consistent DescribeInstances. `stuck` makes that many
/// next launches with a new token fail without launching, and every later request with one of
/// their tokens fail too, as a retry EC2 never answers. `zones` are each region's
/// availability zones: a launch places each instance in the first of the zones it may use
/// (the request's, or every zone of the region) that `zone_capacity` (region, zone, market;
/// unlimited when absent) still has room in, and records ` in <zones>` when it named zones.
/// A console read records `console <region> <id>` and answers the host's `console_of`, or
/// `console_text` when it has none, waiting
/// `console_delay` first and failing with `fail_console` when set.
#[derive(Default)]
pub struct FakeHosts {
    pub hosts: Mutex<BTreeMap<String, Vec<Host>>>,
    pub capacity: Mutex<HashMap<(String, Market), u32>>,
    pub zones: Mutex<HashMap<String, Vec<String>>>,
    pub zone_capacity: Mutex<HashMap<(String, String, Market), u32>>,
    /// Every list waits for this lock after recording its call: a test that holds it keeps
    /// the launcher inside a list.
    pub hold_lists: Arc<tokio::sync::Mutex<()>>,
    pub launch_state: Mutex<Option<String>>,
    pub calls: Mutex<Vec<String>>,
    pub fail_lists: Mutex<HashMap<String, u32>>,
    pub ambiguous: Mutex<u32>,
    pub hide_new: Mutex<Option<(u32, u32)>>,
    pub stuck: Mutex<u32>,
    pub refusal: Mutex<HashMap<Market, String>>,
    /// A launch is refused before any request, as for a type with no rate: it comes back
    /// failed with this text.
    pub fail_launch: Mutex<Option<String>>,
    /// That many next terminates fail and change nothing.
    pub fail_terminate: Mutex<u32>,
    /// That many next terminates take effect and then fail, as a request whose answer is
    /// lost.
    pub lost_terminate: Mutex<u32>,
    /// Every terminate waits for this lock after recording its call: a test that holds it
    /// keeps the launcher inside a terminate request.
    pub hold_terminates: Arc<tokio::sync::Mutex<()>>,
    /// Every region's lists wait this long after recording their call, as a slow request.
    pub list_delay: Mutex<HashMap<String, Duration>>,
    /// Per region (n, count): every nth list of the region fails, counted from when set.
    pub fail_every: Mutex<HashMap<String, (u32, u32)>>,
    pub console_text: Mutex<String>,
    /// A host's own console, answered instead of `console_text` for that host.
    pub console_of: Mutex<HashMap<String, String>>,
    pub fail_console: Mutex<Option<String>>,
    pub console_delay: Mutex<Option<Duration>>,
    stuck_tokens: Mutex<std::collections::HashSet<String>>,
    by_token: Mutex<HashMap<String, Launch>>,
    visibility: Mutex<HashMap<String, (u32, u32)>>,
    next: std::sync::atomic::AtomicU64,
}

impl FakeHosts {
    /// Hosts whose instance ids start at `first` (`i-` and 17 hex digits), so two fakes, one
    /// per host group, mint ids that differ as two classes' instances do.
    pub fn numbered_from(first: u64) -> Self {
        FakeHosts {
            next: std::sync::atomic::AtomicU64::new(first),
            ..FakeHosts::default()
        }
    }

    /// Every host of `region` in a present state (not shutting down or terminated).
    pub fn present(&self, region: &str) -> Vec<Host> {
        self.hosts
            .lock()
            .unwrap()
            .get(region)
            .map(|v| v.iter().filter(|h| h.present()).cloned().collect())
            .unwrap_or_default()
    }

    /// Move every host of `region` in `from` to `to`.
    pub fn set_state(&self, region: &str, from: &str, to: &str) {
        if let Some(v) = self.hosts.lock().unwrap().get_mut(region) {
            for h in v.iter_mut().filter(|h| h.state == from) {
                h.state = to.into();
            }
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    /// The zone of each live host of `region`, by instance id.
    pub fn live_zones(&self, region: &str) -> BTreeMap<String, Option<String>> {
        self.present(region)
            .into_iter()
            .filter(|h| h.live())
            .map(|h| (h.id, h.zone))
            .collect()
    }
}

#[async_trait]
impl HostDriver for FakeHosts {
    async fn hosts(&self, region: &str) -> Result<Vec<Host>> {
        self.calls.lock().unwrap().push(format!("list {region}"));
        drop(self.hold_lists.lock().await);
        let delay = self.list_delay.lock().unwrap().get(region).copied();
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        if let Some(n) = self.fail_lists.lock().unwrap().get_mut(region) {
            if *n > 0 {
                *n -= 1;
                bail!("injected list failure in {region}");
            }
        }
        if let Some((n, count)) = self.fail_every.lock().unwrap().get_mut(region) {
            *count += 1;
            if *count % *n == 0 {
                bail!("injected periodic list failure in {region}");
            }
        }
        let all = self
            .hosts
            .lock()
            .unwrap()
            .get(region)
            .cloned()
            .unwrap_or_default();
        let mut vis = self.visibility.lock().unwrap();
        Ok(all
            .into_iter()
            .filter(|h| match vis.get_mut(&h.id) {
                Some((show, _)) if *show > 0 => {
                    *show -= 1;
                    true
                }
                Some((_, hide)) if *hide > 0 => {
                    *hide -= 1;
                    false
                }
                _ => true,
            })
            .collect())
    }

    async fn zones(&self, region: &str) -> Result<Vec<String>> {
        Ok(self
            .zones
            .lock()
            .unwrap()
            .get(region)
            .cloned()
            .unwrap_or_default())
    }

    async fn launch(
        &self,
        region: &str,
        market: Market,
        count: u32,
        token: &str,
        zones: &[String],
    ) -> Result<Launch> {
        let named = if zones.is_empty() {
            String::new()
        } else {
            format!(" in {}", zones.join(","))
        };
        self.calls
            .lock()
            .unwrap()
            .push(format!("launch {region} {} {count}{named}", market.name()));
        if let Some(l) = self.by_token.lock().unwrap().get(token) {
            return Ok(l.clone());
        }
        if let Some(why) = self.fail_launch.lock().unwrap().clone() {
            return Ok(Launch {
                failed: vec![why],
                ..Launch::default()
            });
        }
        {
            let mut stuck = self.stuck.lock().unwrap();
            let mut tokens = self.stuck_tokens.lock().unwrap();
            if *stuck > 0 && !tokens.contains(token) {
                *stuck -= 1;
                tokens.insert(token.to_string());
            }
            if tokens.contains(token) {
                bail!("injected: no answer for this token");
            }
        }
        let n = {
            let mut cap = self.capacity.lock().unwrap();
            match cap.get_mut(&(region.to_string(), market)) {
                Some(c) => {
                    let n = count.min(*c);
                    *c -= n;
                    n
                }
                None => count,
            }
        };
        let state = self
            .launch_state
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "pending".into());
        let allowed: Vec<String> = if zones.is_empty() {
            self.zones
                .lock()
                .unwrap()
                .get(region)
                .cloned()
                .unwrap_or_default()
        } else {
            zones.to_vec()
        };
        let mut out = Launch::default();
        let mut placed = 0;
        for _ in 0..n {
            // The first allowed zone with room; none at all when the region has no zones.
            let zone = {
                let mut cap = self.zone_capacity.lock().unwrap();
                let mut pick = None;
                for z in &allowed {
                    match cap.get_mut(&(region.to_string(), z.clone(), market)) {
                        Some(0) => continue,
                        Some(c) => {
                            *c -= 1;
                            pick = Some(z.clone());
                            break;
                        }
                        None => {
                            pick = Some(z.clone());
                            break;
                        }
                    }
                }
                if pick.is_none() && !allowed.is_empty() {
                    continue;
                }
                pick
            };
            placed += 1;
            let id = format!(
                "i-{:017x}",
                self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            if let Some(z) = &zone {
                out.zones.insert(id.clone(), z.clone());
            }
            self.hosts
                .lock()
                .unwrap()
                .entry(region.to_string())
                .or_default()
                .push(Host {
                    id: id.clone(),
                    state: state.clone(),
                    market,
                    sources: Vec::new(),
                    zone,
                });
            if let Some(v) = *self.hide_new.lock().unwrap() {
                self.visibility.lock().unwrap().insert(id.clone(), v);
            }
            out.ids.push(id);
        }
        if placed < n {
            // What the zones had no room for stays in the region's capacity.
            if let Some(c) = self
                .capacity
                .lock()
                .unwrap()
                .get_mut(&(region.to_string(), market))
            {
                *c += n - placed;
            }
        }
        if placed < count {
            let why = self.refusal.lock().unwrap().get(&market).cloned();
            out.refused.push(why.unwrap_or_else(|| {
                format!(
                    "InsufficientInstanceCapacity: no {} capacity",
                    market.name()
                )
            }));
        }
        self.by_token
            .lock()
            .unwrap()
            .insert(token.to_string(), out.clone());
        let mut amb = self.ambiguous.lock().unwrap();
        if *amb > 0 && placed > 0 {
            *amb -= 1;
            bail!("injected: the launch's answer was lost");
        }
        Ok(out)
    }

    async fn terminate(&self, region: &str, ids: &[String]) -> Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("terminate {region} {}", ids.join(",")));
        drop(self.hold_terminates.lock().await);
        {
            let mut fail = self.fail_terminate.lock().unwrap();
            if *fail > 0 {
                *fail -= 1;
                bail!("injected terminate failure in {region}");
            }
        }
        if let Some(v) = self.hosts.lock().unwrap().get_mut(region) {
            for h in v.iter_mut().filter(|h| ids.contains(&h.id)) {
                h.state = "shutting-down".into();
            }
        }
        let mut lost = self.lost_terminate.lock().unwrap();
        if *lost > 0 {
            *lost -= 1;
            bail!("injected: the terminate's answer was lost");
        }
        Ok(())
    }

    async fn console(&self, region: &str, id: &str) -> Result<String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("console {region} {id}"));
        let delay = *self.console_delay.lock().unwrap();
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        if let Some(why) = self.fail_console.lock().unwrap().clone() {
            bail!("{why}");
        }
        if let Some(text) = self.console_of.lock().unwrap().get(id) {
            return Ok(text.clone());
        }
        Ok(self.console_text.lock().unwrap().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spend meter and the daily cap price every instance by its type's on-demand rate,
    /// so a group launches only types the effective table (built in, and `--spend-rates`)
    /// prices: a type without one is a launch that names the type and how to price it.
    #[test]
    fn a_launch_type_needs_an_on_demand_rate() {
        let typed = vec![("tpl-a".to_string(), "x9z.metal".to_string())];
        let builtin = super::super::spend::on_demand_rates(&[]).unwrap();
        let why = unpriced_launch("us-east-1", &typed, &builtin).expect("refused");
        assert!(why.contains("x9z.metal"), "{why}");
        assert!(why.contains("tpl-a"), "{why}");
        assert!(
            why.contains("--spend-rates x9z.metal=<USD per hour>"),
            "{why}"
        );
        let given = super::super::spend::on_demand_rates(&["x9z.metal=3.5".into()]).unwrap();
        assert_eq!(unpriced_launch("us-east-1", &typed, &given), None);
        // pages mode's host launches on the built-in rate
        let renders = vec![("tpl-r".to_string(), "m8gd.metal-24xl".to_string())];
        assert_eq!(unpriced_launch("us-east-1", &renders, &builtin), None);
        // one unpriced template of several holds the whole request
        let mixed = vec![
            ("tpl-g".to_string(), "g4dn.metal".to_string()),
            ("tpl-a".to_string(), "x9z.metal".to_string()),
        ];
        assert!(unpriced_launch("us-east-1", &mixed, &builtin).is_some());
    }

    /// A group whose template starts an unpriced type sends no CreateFleet: the launch comes
    /// back failed (the class's degraded component carries the text), with no token kept for
    /// a retry, as no request was sent.
    #[tokio::test]
    async fn a_template_whose_type_has_no_rate_launches_nothing() {
        let regional = |name: &str| Regional {
            region: "us-east-1".into(),
            name: name.into(),
        };
        let mut d = AwsHosts::for_class(
            &[regional("tpl-a")],
            &[regional("subnet-a")],
            "stage".into(),
            HostClass::Renders,
        )
        .unwrap()
        .priced_by(super::super::spend::on_demand_rates(&[]).unwrap());
        // nothing listens here: a request that went out would fail, not come back failed
        d.endpoints
            .insert("us-east-1".into(), "http://127.0.0.1:9".into());
        d.types.lock().unwrap().insert(
            ("us-east-1".into(), "tpl-a".into()),
            ("x9z.metal".into(), Instant::now()),
        );
        let got = d
            .launch("us-east-1", Market::Spot, 1, "token-1", &[])
            .await
            .expect("a refusal, not an undecided request");
        assert!(got.ids.is_empty() && got.refused.is_empty(), "{got:?}");
        assert_eq!(got.failed.len(), 1, "{got:?}");
        assert!(got.failed[0].contains("x9z.metal"), "{got:?}");
        assert!(d.unanswered.lock().unwrap().is_empty());
    }

    /// A launch template whose type cannot be read fails the launch before CreateFleet is
    /// sent: the launch comes back failed, not undecided, and keeps no token, so the pass asks
    /// the next region rather than holding the host for a request that never went out.
    #[tokio::test]
    async fn a_template_that_cannot_be_read_fails_the_launch_before_a_request() {
        let regional = |name: &str| Regional {
            region: "us-east-1".into(),
            name: name.into(),
        };
        let mut d = AwsHosts::new(
            &[regional("tpl-a")],
            &[regional("subnet-a")],
            "stage".into(),
        )
        .unwrap();
        // Nothing listens here: DescribeLaunchTemplateVersions fails.
        d.endpoints
            .insert("us-east-1".into(), "http://127.0.0.1:9".into());
        let got = d
            .launch("us-east-1", Market::Spot, 1, "token-1", &[])
            .await
            .expect("a definitive failure, not an undecided request");
        assert!(got.ids.is_empty() && got.refused.is_empty(), "{got:?}");
        assert_eq!(got.failed.len(), 1, "{got:?}");
        assert!(got.failed[0].contains("tpl-a"), "{got:?}");
        assert!(d.unanswered.lock().unwrap().is_empty());
    }

    /// A region whose zones could not be read is offered one launch over every subnet at the
    /// first tier, so its spot is asked before another region's on demand.
    #[test]
    fn zones_that_could_not_be_read_are_one_launch_at_the_first_tier() {
        let none = BTreeSet::new();
        assert_eq!(
            zone_levels(&[], &none, &none),
            [Some(Vec::new()), None, None]
        );
    }

    /// Each region keeps the refusal of the last market it was asked. With spot refused for
    /// quota in both regions and the on-demand cap reached by the first region's fallback, the
    /// second region was never asked on demand: its spot quota refusal is still reported.
    #[tokio::test]
    async fn a_region_not_asked_on_demand_keeps_its_spot_refusal() {
        let fake = Arc::new(FakeHosts::default());
        for r in ["a", "b"] {
            fake.capacity
                .lock()
                .unwrap()
                .insert((r.into(), Market::Spot), 0);
        }
        fake.refusal.lock().unwrap().insert(
            Market::Spot,
            "MaxSpotInstanceCountExceeded: max spot instance count exceeded".into(),
        );
        let cfg = HostConfig {
            class: HostClass::Gpu,
            driver: fake.clone(),
            regions: vec!["a".into(), "b".into()],
            awake_hosts: 2,
            spread: HostSpread::None,
            on_demand_max: 1,
            poll: Duration::from_millis(50),
            liveness: Duration::from_millis(50),
            capacity_retry: Duration::from_millis(50),
            lost_launch_ttl: Duration::from_secs(120),
            agent_deadline: None,
            console_probe: None,
            hello_failures: Default::default(),
        };
        let (mut on_demand, mut recent, mut tokens, mut errors, mut quota, mut shortage) = (
            Some(0),
            HashMap::new(),
            HashMap::new(),
            Vec::new(),
            None,
            None,
        );
        let mut pass = Pass {
            on_demand: &mut on_demand,
            recent: &mut recent,
            tokens: &mut tokens,
            errors: &mut errors,
            quota: &mut quota,
            shortage: &mut shortage,
        };
        let none = BTreeSet::new();
        let mut targets = [
            Target::new("a", &[], &none, &HashMap::new()),
            Target::new("b", &[], &none, &HashMap::new()),
        ];
        let (launched, _) = launch_regions(&cfg, &mut targets, 2, &mut pass).await;
        assert_eq!(launched, 1, "{:?}", fake.calls());
        assert_eq!(
            fake.calls()
                .into_iter()
                .filter(|c| c.starts_with("launch"))
                .collect::<Vec<_>>(),
            ["launch a spot 2", "launch b spot 2", "launch a on-demand 1"]
        );
        let quota = quota.expect("the spot quota refusals are reported");
        assert!(
            quota.contains("b spot: MaxSpotInstanceCountExceeded"),
            "{quota}"
        );
    }

    /// A shortage is one only when every zone's refusal says so, and its codes are capacity codes
    /// that are no quota's.
    #[test]
    fn only_refusals_for_capacity_or_price_are_a_shortage() {
        let (none, price) = ("InsufficientInstanceCapacity", "SpotMaxPriceTooLow");
        let said = |codes: &[&str]| {
            let lines: Vec<String> = codes.iter().map(|c| format!("{c}: in a zone")).collect();
            shortage(&lines.iter().map(String::as_str).collect::<Vec<_>>())
        };
        assert_eq!(
            said(&[none, price, none]),
            Some(vec![none.into(), price.into()])
        );
        assert_eq!(said(&[]), None);
        for other in QUOTA_CODES.iter().chain(&["Unsupported", "Other", ""]) {
            assert_eq!(said(&[none, other]), None, "{other}");
        }
        for code in SHORTAGE_CODES {
            assert!(CAPACITY_CODES.contains(code) && !QUOTA_CODES.contains(code));
        }
    }

    /// A token whose last ask launched a host just before its time ran out is held, not
    /// dropped: dropping it then would release its on-demand reservation while that host is
    /// still missing from the lists, and another region could take the place (Codex on #1585).
    #[test]
    fn a_token_is_held_after_its_last_ask_until_a_list_can_name_what_it_launched() {
        let ttl = Duration::from_secs(120);
        let first = Instant::now();
        let at = |s: u64| first + Duration::from_secs(s);
        assert_eq!(token_step(first, first, at(119), ttl), TokenStep::Ask);
        // Asked last at 118 s: asked no more at 120 s, but held until 238 s.
        assert_eq!(token_step(first, at(118), at(120), ttl), TokenStep::Hold);
        assert_eq!(token_step(first, at(118), at(237), ttl), TokenStep::Hold);
        assert_eq!(token_step(first, at(118), at(238), ttl), TokenStep::Drop);
        // A token that never got an answer and was last asked at 119 s goes at 239 s.
        assert_eq!(token_step(first, at(119), at(239), ttl), TokenStep::Drop);
    }

    fn host(id: &str, state: &str, market: Market) -> Host {
        Host {
            id: id.into(),
            state: state.into(),
            market,
            sources: Vec::new(),
            zone: None,
        }
    }

    /// One launch pass for one host in a region where both markets have no room, on demand
    /// refused with `od_refusal` (EC2's capacity refusal when `None`): what it logged, the
    /// errors it reported, the quota refusal it reported, and whether the rest waits for
    /// capacity.
    async fn short_pass(od_refusal: Option<&str>) -> (String, Vec<String>, Option<String>, bool) {
        short_pass_with(od_refusal, None).await
    }

    /// `short_pass`, with every launch failing before a request when `fail_launch` is set.
    async fn short_pass_with(
        od_refusal: Option<&str>,
        fail_launch: Option<&str>,
    ) -> (String, Vec<String>, Option<String>, bool) {
        #[derive(Clone)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let w = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_writer(move || w.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(sub);
        let fake = Arc::new(FakeHosts::default());
        *fake.fail_launch.lock().unwrap() = fail_launch.map(str::to_string);
        for m in [Market::Spot, Market::OnDemand] {
            fake.capacity.lock().unwrap().insert(("r".into(), m), 0);
        }
        if let Some(r) = od_refusal {
            fake.refusal
                .lock()
                .unwrap()
                .insert(Market::OnDemand, r.into());
        }
        let cfg = HostConfig {
            class: HostClass::Gpu,
            driver: fake.clone(),
            regions: vec!["r".into()],
            awake_hosts: 1,
            spread: HostSpread::None,
            on_demand_max: 8,
            poll: Duration::from_millis(50),
            liveness: Duration::from_millis(50),
            capacity_retry: Duration::from_millis(50),
            lost_launch_ttl: Duration::from_secs(120),
            agent_deadline: None,
            console_probe: None,
            hello_failures: Default::default(),
        };
        let (mut on_demand, mut recent, mut tokens, mut errors, mut quota, mut shortage) = (
            Some(0),
            HashMap::new(),
            HashMap::new(),
            Vec::new(),
            None,
            None,
        );
        let mut pass = Pass {
            on_demand: &mut on_demand,
            recent: &mut recent,
            tokens: &mut tokens,
            errors: &mut errors,
            quota: &mut quota,
            shortage: &mut shortage,
        };
        let mut targets = [Target::new("r", &[], &BTreeSet::new(), &HashMap::new())];
        let (launched, retry) = launch_regions(&cfg, &mut targets, 1, &mut pass).await;
        assert_eq!(launched, 0);
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        (out, errors, quota, retry)
    }

    /// A pass that leaves a region short says why its last market refused: on 2026-11-05
    /// the wall's host waited 13 minutes and the log named only spot's refusal, while on
    /// demand was refused with VcpuLimitExceeded (#1257).
    #[tokio::test(flavor = "current_thread")]
    async fn a_region_still_short_logs_the_on_demand_refusal() {
        let (out, errors, quota, retry) = short_pass(None).await;
        let line = out
            .lines()
            .find(|l| l.contains("GPU hosts still short"))
            .unwrap_or_else(|| panic!("{out}"));
        assert!(line.contains("no on-demand capacity"), "{line}");
        // EC2 had no capacity: the region waits for it, and nothing is degraded.
        assert!(retry);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(quota, None);
        assert!(!out.contains("EC2 refused a GPU host launch"), "{out}");
    }

    /// A launch that fails before EC2 is asked (a template's type has no rate) is retried at
    /// the next poll: the log does not say it waits for the capacity retry.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_launch_does_not_log_a_capacity_retry() {
        let (out, errors, _quota, retry) = short_pass_with(
            None,
            Some("template t starts x9z.metal, which has no on-demand rate"),
        )
        .await;
        assert!(!retry, "an error is retried at the next poll");
        assert!(!errors.is_empty());
        assert!(!out.contains("still short"), "{out}");
        assert!(!out.contains("capacity retry"), "{out}");
    }

    /// A launch that the account's vCPU quota refuses is reported, not only retried. On
    /// 2026-11-22 staging's wake was refused on demand with VcpuLimitExceeded every 10 s for
    /// 15 minutes (the G quota was 384 vCPUs, production held two hosts and terminated hosts
    /// were still shutting down), and nothing but a WARN line said so: no `scale` failure in
    /// the state and no match for the coordinator's degraded alarm, which matches
    /// "EC2 refused a GPU host launch". The same refusal had blocked staging's wakes for
    /// 12 to 27 minutes at a time on 2026-11-07.
    #[tokio::test(flavor = "current_thread")]
    async fn an_on_demand_quota_refusal_marks_the_scale_degraded() {
        let quota = "VcpuLimitExceeded: You have requested more vCPU capacity than your \
                     current vCPU limit of 384 allows";
        let (out, errors, reported, retry) = short_pass(Some(quota)).await;
        // The quota can free (a terminated host finishes shutting down): ask again after the
        // capacity retry, as for capacity. `run` reports it as degraded
        // (a_quota_refused_launch_stays_degraded_between_attempts).
        assert!(retry);
        assert!(errors.is_empty(), "{errors:?}");
        let reported = reported.expect("the quota refusal is reported");
        assert!(
            reported.starts_with("r on-demand: VcpuLimitExceeded"),
            "{reported}"
        );
        let line = out
            .lines()
            .find(|l| l.contains("EC2 refused a GPU host launch"))
            .unwrap_or_else(|| panic!("{out}"));
        assert!(line.contains("VcpuLimitExceeded"), "{line}");
    }

    /// Every region listed and the regions together at the capacity: their live hosts less
    /// the excess, which goes on demand first, then a later region's. A region unlisted, the
    /// regions together short, or asleep, says nothing.
    #[test]
    fn expected_hosts_are_the_kept_hosts_of_all_regions_together() {
        let a = vec![
            host("i-2", "running", Market::Spot),
            host("i-1", "pending", Market::OnDemand),
            host("i-0", "shutting-down", Market::Spot),
        ];
        let b = vec![host("i-3", "running", Market::Spot)];
        let none = BTreeSet::new();
        let ids = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let both = [Some(a.clone()), Some(b.clone())];
        assert_eq!(
            expected_hosts(&both, 1, &none),
            ids(&["i-2"]),
            "the on-demand host goes first, then the later region's"
        );
        assert_eq!(expected_hosts(&both, 2, &none), ids(&["i-2", "i-3"]));
        assert_eq!(expected_hosts(&both, 3, &none), ids(&["i-1", "i-2", "i-3"]));
        assert_eq!(expected_hosts(&both, 4, &none), None);
        assert_eq!(expected_hosts(&[Some(a.clone()), None], 1, &none), None);
        assert_eq!(expected_hosts(&both, 0, &none), None);
        assert_eq!(expected_hosts(&[Some(vec![])], 1, &none), None);
        // A draining host is not kept: the regions are short until the replacement is listed.
        let leaving: BTreeSet<String> = ["i-3".to_string()].into();
        assert_eq!(expected_hosts(&both, 2, &leaving), ids(&["i-1", "i-2"]));
        assert_eq!(expected_hosts(&both, 3, &leaving), None);
    }

    /// A group asks its regions in the order their first templates are given, not in name
    /// order (#2114): the deployment's list order is its order of preference.
    #[test]
    fn the_regions_are_in_the_order_their_templates_are_given() {
        let regional = |s: &str| s.parse::<Regional>().unwrap();
        let d = AwsHosts::new(
            &[
                regional("us-west-2:tpl-x86"),
                regional("us-east-1:tpl-x86"),
                regional("us-west-2:tpl-arm"),
            ],
            &[
                regional("us-east-1:subnet-a"),
                regional("us-west-2:subnet-b"),
            ],
            "stage".into(),
        )
        .unwrap();
        assert_eq!(d.regions(), ["us-west-2", "us-east-1"]);
        assert_eq!(d.templates["us-west-2"], ["tpl-x86", "tpl-arm"]);
    }

    /// Flattened, a region's tiers by level are its spread tiers, whatever its live and
    /// serving hosts' zones: one region is asked in the same order as before the levels.
    #[test]
    fn zone_levels_flatten_to_the_spread_tiers() {
        let zones: Vec<String> = ["a", "b", "c"].iter().map(|z| z.to_string()).collect();
        let subsets: Vec<BTreeSet<String>> = (0..8u8)
            .map(|m| {
                zones
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| m & (1 << i) != 0)
                    .map(|(_, z)| z.clone())
                    .collect()
            })
            .collect();
        for every in &subsets {
            for serving in subsets.iter().filter(|s| s.is_subset(every)) {
                for zs in [&zones[..], &zones[..2], &[][..]] {
                    let flat: Vec<Vec<String>> = zone_levels(zs, every, serving)
                        .into_iter()
                        .flatten()
                        .collect();
                    assert_eq!(
                        flat,
                        zone_tiers(zs, every, serving),
                        "{every:?} {serving:?}"
                    );
                }
            }
        }
        // A region with no live host offers every zone at the first tier.
        let free = zone_levels(&zones, &BTreeSet::new(), &BTreeSet::new());
        assert_eq!(free, [Some(vec![]), None, None]);
    }

    fn zoned(z: &[&str]) -> BTreeSet<String> {
        z.iter().map(|z| z.to_string()).collect()
    }

    /// A spread launch tries the zones no live host is in, then those no serving host is in
    /// (a draining host's zone allowed again), then every zone; a tier that is every zone or
    /// none is left out, and the last is always every zone.
    #[test]
    fn spread_tiers_avoid_live_zones_then_serving_zones() {
        let zones: Vec<String> = ["a", "b", "c"].iter().map(|z| z.to_string()).collect();
        let s = |v: &[&str]| v.iter().map(|z| z.to_string()).collect::<Vec<_>>();
        assert_eq!(
            zone_tiers(&zones, &zoned(&["a", "b"]), &zoned(&["a"])),
            vec![s(&["c"]), s(&["b", "c"]), vec![]]
        );
        // Two zones, one serving host in a and one draining in b: b first, then any.
        let two = s(&["a", "b"]);
        assert_eq!(
            zone_tiers(&two, &zoned(&["a", "b"]), &zoned(&["a"])),
            vec![s(&["b"]), vec![]]
        );
        // No host yet: every zone, once.
        let any: Vec<Vec<String>> = vec![vec![]];
        assert_eq!(zone_tiers(&zones, &zoned(&[]), &zoned(&[])), any);
        // Zones unknown: no restriction.
        assert_eq!(zone_tiers(&[], &zoned(&["a"]), &zoned(&["a"])), any);
    }

    #[test]
    fn subnets_and_launches_carry_their_zones() {
        let xml = r#"<DescribeSubnetsResponse><subnetSet>
  <item><subnetId>subnet-1</subnetId><availabilityZone>us-east-1a</availabilityZone></item>
  <item><availabilityZone>us-east-1b</availabilityZone><subnetId>subnet-2</subnetId></item>
</subnetSet></DescribeSubnetsResponse>"#;
        let zones = parse_subnet_zones(xml);
        assert_eq!(
            zones.get("subnet-2").map(String::as_str),
            Some("us-east-1b")
        );
        let fleet = r#"<CreateFleetResponse><fleetInstanceSet>
  <item><launchTemplateAndOverrides><overrides><subnetId>subnet-2</subnetId></overrides></launchTemplateAndOverrides>
    <lifecycle>spot</lifecycle><instanceIds><item>i-0123456789abcdef0</item></instanceIds></item>
</fleetInstanceSet></CreateFleetResponse>"#;
        let got = parse_create_fleet(fleet, &zones);
        assert_eq!(
            got.zones.get("i-0123456789abcdef0").map(String::as_str),
            Some("us-east-1b")
        );
        let described = r#"<DescribeInstancesResponse><reservationSet><item><instancesSet>
  <item><instanceId>i-0123456789abcdef0</instanceId><instanceState><code>16</code><name>running</name></instanceState>
    <placement><availabilityZone>us-east-1b</availabilityZone><tenancy>default</tenancy></placement></item>
</instancesSet></item></reservationSet></DescribeInstancesResponse>"#;
        assert_eq!(
            parse_hosts(described)[0].zone.as_deref(),
            Some("us-east-1b")
        );
    }

    #[test]
    fn regional_arguments_parse() {
        let r: Regional = "us-east-1:fcvm-fleet-host-x86_64".parse().unwrap();
        assert_eq!(r.region, "us-east-1");
        assert_eq!(r.name, "fcvm-fleet-host-x86_64");
        assert!("fcvm-fleet-host-x86_64".parse::<Regional>().is_err());
        assert!(":x".parse::<Regional>().is_err());
    }

    /// The request names every template with every subnet as an override, asks for the
    /// market's capacity, and tags the instances with the fleet and the market.
    #[test]
    fn create_fleet_asks_for_the_market_over_every_template_and_subnet() {
        let got = create_fleet_params(
            &[
                ("tpl-a".into(), "g4dn.metal".into()),
                ("tpl-b".into(), "g5g.metal".into()),
            ],
            &["subnet-1".into(), "subnet-2".into()],
            Market::Spot,
            2,
            "stage",
            "fcvm-fleet-host",
            "token",
        );
        let get = |k: &str| {
            got.iter()
                .find(|(a, _)| a == k)
                .map(|(_, v)| v.as_str())
                .unwrap_or_else(|| panic!("no {k} in {got:?}"))
        };
        assert_eq!(get("Type"), "instant");
        assert_eq!(get("TargetCapacitySpecification.TotalTargetCapacity"), "2");
        assert_eq!(get("TargetCapacitySpecification.SpotTargetCapacity"), "2");
        assert_eq!(
            get("TargetCapacitySpecification.DefaultTargetCapacityType"),
            "spot"
        );
        assert_eq!(
            get("SpotOptions.AllocationStrategy"),
            "price-capacity-optimized"
        );
        assert_eq!(
            get("LaunchTemplateConfigs.2.LaunchTemplateSpecification.LaunchTemplateName"),
            "tpl-b"
        );
        assert_eq!(
            get("LaunchTemplateConfigs.2.Overrides.2.SubnetId"),
            "subnet-2"
        );
        assert_eq!(
            get("LaunchTemplateConfigs.1.Overrides.2.InstanceType"),
            "g4dn.metal"
        );
        assert_eq!(
            get("LaunchTemplateConfigs.2.Overrides.1.InstanceType"),
            "g5g.metal"
        );
        assert_eq!(get("TagSpecification.1.ResourceType"), "instance");
        assert_eq!(get("TagSpecification.1.Tag.3.Key"), "Fleet");
        assert_eq!(get("TagSpecification.1.Tag.3.Value"), "stage");
        let od = create_fleet_params(
            &[("t".into(), "g4dn.metal".into())],
            &["s".into()],
            Market::OnDemand,
            1,
            "stage",
            "fcvm-fleet-host",
            "x",
        );
        assert!(od
            .iter()
            .any(|(k, v)| k == "TargetCapacitySpecification.OnDemandTargetCapacity" && v == "1"));
        assert!(!od.iter().any(|(k, _)| k.starts_with("SpotOptions")));
        assert!(od.iter().any(|(k, v)| k
            == "TargetCapacitySpecification.DefaultTargetCapacityType"
            && v == "on-demand"));
    }

    /// An instant fleet's answer, in the shape the EC2 API reference gives for CreateFleet
    /// (ids replaced): one instance launched, two pools refused for capacity, one error
    /// that is not capacity.
    #[test]
    fn create_fleet_answers_parse_to_instances_and_refusals() {
        let xml = r#"<CreateFleetResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <requestId>r-0</requestId><fleetId>fleet-0123456789abcdef0</fleetId>
  <errorSet>
    <item><launchTemplateAndOverrides><overrides><subnetId>subnet-1</subnetId></overrides></launchTemplateAndOverrides>
      <lifecycle>spot</lifecycle><errorCode>InsufficientInstanceCapacity</errorCode>
      <errorMessage>There is no Spot capacity available that matches your request.</errorMessage></item>
    <item><lifecycle>spot</lifecycle><errorCode>InsufficientInstanceCapacity</errorCode>
      <errorMessage>There is no Spot capacity available that matches your request.</errorMessage></item>
    <item><errorCode>InvalidLaunchTemplateName.NotFoundException</errorCode><errorMessage>no such template</errorMessage></item>
  </errorSet>
  <fleetInstanceSet>
    <item><launchTemplateAndOverrides><overrides><subnetId>subnet-2</subnetId></overrides></launchTemplateAndOverrides>
      <lifecycle>spot</lifecycle><instanceIds><item>i-0123456789abcdef0</item></instanceIds>
      <instanceType>g4dn.metal</instanceType></item>
  </fleetInstanceSet>
</CreateFleetResponse>"#;
        let got = parse_create_fleet(xml, &BTreeMap::new());
        assert_eq!(got.ids, vec!["i-0123456789abcdef0".to_string()]);
        assert_eq!(got.refused.len(), 1, "{got:?}");
        assert!(got.refused[0].starts_with("InsufficientInstanceCapacity: "));
        assert_eq!(got.failed.len(), 1, "{got:?}");
        let none = parse_create_fleet(
            "<CreateFleetResponse><fleetInstanceSet/></CreateFleetResponse>",
            &BTreeMap::new(),
        );
        assert_eq!(none, Launch::default());
    }

    #[test]
    fn describe_answers_parse_to_hosts_with_their_market() {
        let xml = r#"<DescribeInstancesResponse><reservationSet><item><instancesSet>
  <item><instanceId>i-0123456789abcdef0</instanceId><instanceState><code>16</code><name>running</name></instanceState>
    <instanceLifecycle>spot</instanceLifecycle><tagSet><item><key>Purpose</key><value>fcvm-fleet-host</value></item></tagSet></item>
  <item><instanceId>i-1234567890abcdef0</instanceId><instanceState><code>0</code><name>pending</name></instanceState></item>
</instancesSet></item></reservationSet></DescribeInstancesResponse>"#;
        assert_eq!(
            parse_hosts(xml),
            vec![
                host("i-0123456789abcdef0", "running", Market::Spot),
                host("i-1234567890abcdef0", "pending", Market::OnDemand),
            ]
        );
    }

    /// An instance's sources are its public IPv4 address and every IPv6 address and prefix of its
    /// interfaces; its private addresses are not (a connection through Cloudflare never comes
    /// from one).
    #[test]
    fn describe_answers_carry_each_hosts_public_addresses_and_ipv6_prefixes() {
        let xml = r#"<DescribeInstancesResponse><reservationSet><item><instancesSet>
  <item><instanceId>i-0123456789abcdef0</instanceId><instanceState><code>16</code><name>running</name></instanceState>
    <privateIpAddress>10.0.0.5</privateIpAddress><ipAddress>198.51.100.7</ipAddress>
    <networkInterfaceSet><item><privateIpAddress>10.0.0.5</privateIpAddress>
      <association><publicIp>198.51.100.7</publicIp></association>
      <ipv6AddressesSet><item><ipv6Address>2001:db8:7:7::5</ipv6Address></item></ipv6AddressesSet>
      <ipv6PrefixSet><item><ipv6Prefix>2001:db8:7:7:1::/80</ipv6Prefix></item></ipv6PrefixSet>
    </item></networkInterfaceSet></item>
</instancesSet></item></reservationSet></DescribeInstancesResponse>"#;
        let h = &parse_hosts(xml)[0];
        assert_eq!(
            h.sources,
            vec!["198.51.100.7", "2001:db8:7:7:1::/80", "2001:db8:7:7::5"]
        );
    }

    /// EC2 does not promise the order of an instance's elements: a state or market before
    /// `<instanceId>` belongs to that instance, not to the one listed before it.
    #[test]
    fn describe_answers_parse_by_item_whatever_the_field_order() {
        let xml = r#"<DescribeInstancesResponse><reservationSet><item><instancesSet>
  <item><instanceState><code>16</code><name>running</name></instanceState><instanceLifecycle>spot</instanceLifecycle>
    <tagSet><item><key>Purpose</key><value>fcvm-fleet-host</value></item></tagSet><instanceId>i-0123456789abcdef0</instanceId></item>
  <item><instanceId>i-1234567890abcdef0</instanceId><instanceState><code>0</code><name>pending</name></instanceState></item>
</instancesSet></item></reservationSet></DescribeInstancesResponse>"#;
        assert_eq!(
            parse_hosts(xml),
            vec![
                host("i-0123456789abcdef0", "running", Market::Spot),
                host("i-1234567890abcdef0", "pending", Market::OnDemand),
            ]
        );
    }

    #[test]
    fn the_excess_goes_on_demand_first_then_pending() {
        let hosts = [
            host("i-1", "running", Market::Spot),
            host("i-2", "pending", Market::Spot),
            host("i-3", "running", Market::OnDemand),
            host("i-4", "terminated", Market::OnDemand),
        ];
        assert_eq!(
            excess(&hosts, 1),
            vec!["i-3".to_string(), "i-2".to_string()]
        );
        assert!(excess(&hosts, 3).is_empty());
    }

    #[test]
    fn a_launched_instance_counts_as_pending_until_a_list_names_it() {
        let now = Instant::now();
        let mut recent = HashMap::new();
        recent.insert(
            "i-new".to_string(),
            Recent {
                region: "us-east-1".into(),
                market: Market::Spot,
                zone: None,
                asked: now,
                running_reported: false,
                told: false,
            },
        );
        let got = with_recent("us-east-1", vec![], &mut recent, now);
        assert_eq!(got, vec![host("i-new", "pending", Market::Spot)]);
        // Another region does not see it.
        assert!(with_recent("us-east-2", vec![], &mut recent, now).is_empty());
        // Listed: the list's state stands, nothing is added.
        let got = with_recent(
            "us-east-1",
            vec![host("i-new", "running", Market::Spot)],
            &mut recent,
            now,
        );
        assert_eq!(got, vec![host("i-new", "running", Market::Spot)]);
        // Named once, then left out of a list within the grace: still pending.
        let got = with_recent("us-east-1", vec![], &mut recent, now);
        assert_eq!(got, vec![host("i-new", "pending", Market::Spot)]);
        // Never listed and past the grace: dropped.
        let mut stale = HashMap::new();
        stale.insert(
            "i-old".to_string(),
            Recent {
                region: "us-east-1".into(),
                market: Market::Spot,
                zone: None,
                asked: now,
                running_reported: false,
                told: false,
            },
        );
        assert!(with_recent("us-east-1", vec![], &mut stale, now + LIST_GRACE).is_empty());
        assert!(stale.is_empty());
    }

    #[test]
    fn the_path_names_the_markets_the_hosts_came_from() {
        assert_eq!(path_name(1, 0), "spot");
        assert_eq!(path_name(0, 1), "on-demand");
        assert_eq!(path_name(1, 1), "spot and on-demand");
    }

    /// Log lines written while a test's subscriber is the default.
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Logs {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Logs {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// One GPU host group with one awake host per region and a 300 s agent deadline, run
    /// by [`run`] on paused time: its fake, the power state, the draining and hello senders,
    /// whether it owns the state object, and its log.
    struct DeadlineRun {
        fake: Arc<FakeHosts>,
        _power: watch::Sender<String>,
        owned: watch::Sender<bool>,
        draining: tokio::sync::mpsc::UnboundedSender<HostNotice>,
        hellos: tokio::sync::mpsc::UnboundedSender<String>,
        /// Reports a failed listing of a hello check, as `agents::FleetHosts::check` does.
        hello_failures: HelloListingFailures,
        /// The codes of each `Event::StartsShortage` the group sent.
        shortages: Arc<Mutex<Vec<Vec<String>>>>,
        /// The step of each `Event::StartsBoot` the group sent.
        boots: Arc<Mutex<Vec<Option<StartsStep>>>>,
        logs: Logs,
        _guard: tracing::subscriber::DefaultGuard,
        start: Instant,
    }

    const DEADLINE: Duration = Duration::from_secs(300);

    impl DeadlineRun {
        /// Starts the group over `fake` in region `r`, owning the state, with the fleet in
        /// `power`.
        fn start(fake: Arc<FakeHosts>, power: &str) -> Self {
            Self::start_with(fake, power, &["r"], true)
        }

        /// Starts the group over `fake` in `regions` with the fleet in `power`, one awake host
        /// for each region.
        fn start_with(fake: Arc<FakeHosts>, power: &str, regions: &[&str], owned: bool) -> Self {
            let hosts = regions.len() as u32;
            Self::start_cfg(fake, power, regions, owned, |c| c.awake_hosts = hosts)
        }

        /// Starts the group over `fake` in `regions` with the fleet in `power`, its config
        /// changed by `edit`.
        fn start_cfg(
            fake: Arc<FakeHosts>,
            power: &str,
            regions: &[&str],
            owned: bool,
            edit: impl FnOnce(&mut HostConfig),
        ) -> Self {
            let logs = Logs::default();
            let w = logs.clone();
            let sub = tracing_subscriber::fmt()
                .with_writer(move || w.clone())
                .with_ansi(false)
                .finish();
            let guard = tracing::subscriber::set_default(sub);
            let (cmds, mut rx) = tokio::sync::mpsc::channel(64);
            let shortages: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
            let told = shortages.clone();
            let boots: Arc<Mutex<Vec<Option<StartsStep>>>> = Arc::default();
            let told_boots = boots.clone();
            tokio::spawn(async move {
                while let Some(cmd) = rx.recv().await {
                    if let super::super::Cmd::Apply { event, .. } = cmd {
                        match event {
                            Event::StartsShortage { codes, .. } => told.lock().unwrap().push(codes),
                            Event::StartsBoot { step, .. } => told_boots.lock().unwrap().push(step),
                            _ => {}
                        }
                    }
                }
            });
            let handle = Handle {
                cmds,
                snapshot: watch::channel(Arc::new(super::super::Snapshot::none())).1,
                lambda: watch::channel(Vec::new()).1,
                ec2_layout: watch::channel(None).1,
                broadcast_layout: watch::channel(None).1,
                minecraft_status: Default::default(),
                machines: Default::default(),
            };
            let cfg = HostConfig {
                class: HostClass::Gpu,
                driver: fake.clone(),
                regions: regions.iter().map(|r| r.to_string()).collect(),
                awake_hosts: 1,
                spread: HostSpread::None,
                on_demand_max: 8,
                poll: Duration::from_secs(2),
                liveness: Duration::from_secs(15),
                capacity_retry: Duration::from_secs(10),
                lost_launch_ttl: Duration::from_secs(120),
                agent_deadline: Some(DEADLINE),
                console_probe: None,
                hello_failures: Default::default(),
            };
            let mut cfg = cfg;
            edit(&mut cfg);
            let hello_failures = cfg.hello_failures.reporter();
            let (power_tx, power_rx) = watch::channel(power.to_string());
            let (draining, draining_rx) = tokio::sync::mpsc::unbounded_channel();
            let (hellos, hellos_rx) = tokio::sync::mpsc::unbounded_channel();
            let (owned, owned_rx) = watch::channel(owned);
            let start = Instant::now();
            tokio::spawn(run(cfg, power_rx, draining_rx, hellos_rx, owned_rx, handle));
            DeadlineRun {
                fake,
                _power: power_tx,
                owned,
                draining,
                hellos,
                hello_failures,
                shortages,
                boots,
                logs,
                _guard: guard,
                start,
            }
        }

        /// An awake group whose launches come up running at once.
        fn awake() -> Self {
            let fake = Arc::new(FakeHosts::default());
            *fake.launch_state.lock().unwrap() = Some("running".into());
            Self::start(fake, "awake")
        }

        /// Lets paused time run to `secs` after the start.
        async fn until(&self, secs: u64) {
            tokio::time::sleep_until(self.start + Duration::from_secs(secs)).await;
        }

        /// The first host the group launched.
        fn first_host(&self) -> String {
            self.fake.hosts.lock().unwrap()["r"][0].id.clone()
        }

        fn terminates(&self) -> Vec<String> {
            self.fake
                .calls()
                .into_iter()
                .filter(|c| c.starts_with("terminate"))
                .collect()
        }

        fn launches(&self) -> Vec<String> {
            self.fake
                .calls()
                .into_iter()
                .filter(|c| c.starts_with("launch"))
                .collect()
        }

        /// The live hosts of each region, by region.
        fn live(&self) -> BTreeMap<String, usize> {
            self.fake
                .hosts
                .lock()
                .unwrap()
                .iter()
                .map(|(r, hosts)| (r.clone(), hosts.iter().filter(|h| h.live()).count()))
                .filter(|(_, n)| *n > 0)
                .collect()
        }
    }

    /// An awake group over `regions` (in that order of preference) with `awake` hosts in
    /// all of them together and at most `cap` on demand, whose launches come up running.
    fn ordered(fake: Arc<FakeHosts>, regions: &[&str], awake: u32, cap: u32) -> DeadlineRun {
        *fake.launch_state.lock().unwrap() = Some("running".into());
        DeadlineRun::start_cfg(fake, "awake", regions, true, |c| {
            c.awake_hosts = awake;
            c.on_demand_max = cap;
            c.agent_deadline = None;
        })
    }

    /// The Starts group says how far EC2 has got with its host, once per step: asked for,
    /// running, and none once the fleet sleeps. The GPU group says nothing of it.
    #[tokio::test(start_paused = true)]
    async fn the_starts_group_says_how_far_ec2_has_got_with_its_host() {
        let fake = Arc::new(FakeHosts::default());
        let r = DeadlineRun::start_cfg(fake.clone(), "awake", &["r"], true, |c| {
            c.class = HostClass::Starts;
            c.agent_deadline = None;
        });
        r.until(30).await;
        assert_eq!(
            *r.boots.lock().unwrap(),
            [Some(StartsStep::InstancePending)]
        );
        for h in fake.hosts.lock().unwrap().get_mut("r").unwrap() {
            h.state = "running".into();
        }
        r.until(90).await;
        r._power.send("asleep".into()).unwrap();
        r.until(200).await;
        assert_eq!(
            *r.boots.lock().unwrap(),
            [
                Some(StartsStep::InstancePending),
                Some(StartsStep::Booted),
                None
            ]
        );

        let gpu = DeadlineRun::start(Arc::new(FakeHosts::default()), "awake");
        gpu.until(30).await;
        assert!(gpu.boots.lock().unwrap().is_empty());
    }

    /// The Starts host goes and EC2 gives no other: the boot is over, so a later one is not
    /// timed from it, though the pass has errors to report.
    #[tokio::test(start_paused = true)]
    async fn a_gone_starts_host_ends_the_boot_though_no_other_can_be_launched() {
        let fake = Arc::new(FakeHosts::default());
        let r = DeadlineRun::start_cfg(fake.clone(), "awake", &["r"], true, |c| {
            c.class = HostClass::Starts;
            c.agent_deadline = None;
        });
        r.until(30).await;
        for h in fake.hosts.lock().unwrap().get_mut("r").unwrap() {
            h.state = "running".into();
        }
        r.until(90).await;
        *fake.fail_launch.lock().unwrap() = Some("no rate for this type".into());
        fake.hosts.lock().unwrap().get_mut("r").unwrap().clear();
        r.until(200).await;
        assert_eq!(r.boots.lock().unwrap().last(), Some(&None));
    }

    /// Another instance in the host's place is told, though it is as far along as the last.
    #[tokio::test(start_paused = true)]
    async fn a_replaced_starts_host_is_told_as_a_new_one() {
        let fake = Arc::new(FakeHosts::default());
        let r = DeadlineRun::start_cfg(fake.clone(), "awake", &["r"], true, |c| {
            c.class = HostClass::Starts;
            c.agent_deadline = None;
        });
        r.until(30).await;
        for h in fake.hosts.lock().unwrap().get_mut("r").unwrap() {
            h.state = "running".into();
        }
        r.until(90).await;
        let before = r.boots.lock().unwrap().len();
        for h in fake.hosts.lock().unwrap().get_mut("r").unwrap() {
            h.id = "i-another".into();
        }
        r.until(150).await;
        assert_eq!(
            r.boots.lock().unwrap()[before..],
            [Some(StartsStep::Booted)]
        );
    }

    fn counts(v: &[(&str, usize)]) -> BTreeMap<String, usize> {
        v.iter().map(|(r, n)| (r.to_string(), *n)).collect()
    }

    /// The host regions are preferences in the order given, not one pool each (#2114): spot
    /// is asked in each region in turn, then on demand in each region in turn, up to the
    /// fleet's on-demand cap. The regions are given out of name order, which the order of
    /// the asks follows. After the capacity retry spot is asked again in the first region.
    #[tokio::test(start_paused = true)]
    async fn spot_is_asked_in_every_region_in_order_before_on_demand_in_any() {
        let fake = Arc::new(FakeHosts::default());
        for r in ["us-west-2", "us-east-1"] {
            fake.capacity
                .lock()
                .unwrap()
                .insert((r.into(), Market::Spot), 0);
        }
        let r = ordered(fake, &["us-west-2", "us-east-1"], 2, 1);
        r.until(1).await;
        assert_eq!(
            r.launches(),
            [
                "launch us-west-2 spot 2",
                "launch us-east-1 spot 2",
                "launch us-west-2 on-demand 1",
            ]
        );
        // Spot in us-east-1 comes back: the retry asks us-west-2 first, then us-east-1, and
        // asks no more on demand, which is at its cap.
        fake_capacity(&r.fake, "us-east-1", Market::Spot, None);
        r.until(13).await;
        assert_eq!(
            r.launches()[3..],
            ["launch us-west-2 spot 1", "launch us-east-1 spot 1"]
        );
        assert_eq!(r.live(), counts(&[("us-west-2", 1), ("us-east-1", 1)]));
        r.until(60).await;
        assert_eq!(r.launches().len(), 5, "{:?}", r.fake.calls());
    }

    fn fake_capacity(fake: &FakeHosts, region: &str, market: Market, n: Option<u32>) {
        let mut cap = fake.capacity.lock().unwrap();
        match n {
            Some(n) => cap.insert((region.into(), market), n),
            None => cap.remove(&(region.to_string(), market)),
        };
    }

    /// `awake_hosts` is the fleet's, in all regions together: a region with room for them
    /// all gets them all, and the regions after it none.
    #[tokio::test(start_paused = true)]
    async fn the_awake_hosts_are_a_total_across_the_regions() {
        let r = ordered(Arc::new(FakeHosts::default()), &["a", "b"], 2, 8);
        r.until(60).await;
        assert_eq!(r.launches(), ["launch a spot 2"]);
        assert_eq!(r.live(), counts(&[("a", 2)]));
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
    }

    /// Hosts over the total are terminated in the later region first: a fleet holding one
    /// host in a and two in b, for two awake hosts, terminates one of b's and launches
    /// nothing.
    #[tokio::test(start_paused = true)]
    async fn hosts_over_the_total_go_from_the_later_region_first() {
        let fake = Arc::new(FakeHosts::default());
        for (region, ids) in [("a", &["i-a1"][..]), ("b", &["i-b1", "i-b2"][..])] {
            fake.hosts.lock().unwrap().insert(
                region.into(),
                ids.iter()
                    .map(|id| host(id, "running", Market::Spot))
                    .collect(),
            );
        }
        let r = ordered(fake, &["a", "b"], 2, 8);
        r.until(60).await;
        assert_eq!(r.terminates(), ["terminate b i-b1"]);
        assert!(r.launches().is_empty(), "{:?}", r.fake.calls());
        assert_eq!(r.live(), counts(&[("a", 1), ("b", 1)]));
    }

    /// A region that cannot be listed does not end the pass: the next region is asked, and
    /// the one after it, which the total leaves nothing to, is not.
    #[tokio::test(start_paused = true)]
    async fn a_region_that_cannot_be_listed_is_passed_over() {
        let fake = Arc::new(FakeHosts::default());
        fake.fail_lists.lock().unwrap().insert("a".into(), u32::MAX);
        let r = ordered(fake, &["a", "b", "c"], 1, 8);
        r.until(60).await;
        assert_eq!(r.launches(), ["launch b spot 1"]);
        assert_eq!(r.live(), counts(&[("b", 1)]));
    }

    /// A region whose list fails after it launched a host counts that host: the host its
    /// last list did not name yet is not launched again in the next region.
    #[tokio::test(start_paused = true)]
    async fn a_host_launched_in_a_region_that_then_cannot_be_listed_still_counts() {
        let r = ordered(Arc::new(FakeHosts::default()), &["a", "b"], 1, 8);
        r.until(1).await;
        assert_eq!(r.launches(), ["launch a spot 1"]);
        r.fake
            .fail_lists
            .lock()
            .unwrap()
            .insert("a".into(), u32::MAX);
        r.until(60).await;
        assert_eq!(r.launches(), ["launch a spot 1"], "{:?}", r.fake.calls());
    }

    /// The hosts an unlisted region counts are its last list's, whatever the power state:
    /// a host an asleep pass saw terminated is not counted at the next wake, so a region
    /// that cannot be listed then does not keep the next region from launching.
    #[tokio::test(start_paused = true)]
    async fn a_wake_does_not_count_a_host_an_asleep_list_saw_go() {
        let r = ordered(Arc::new(FakeHosts::default()), &["a", "b"], 1, 8);
        // Past an awake pass that lists the host.
        r.until(10).await;
        assert_eq!(r.launches(), ["launch a spot 1"]);
        assert_eq!(r.live(), counts(&[("a", 1)]));
        r._power.send("asleep".into()).unwrap();
        r.until(90).await;
        assert!(r.live().is_empty(), "{:?}", r.fake.calls());
        r.fake
            .fail_lists
            .lock()
            .unwrap()
            .insert("a".into(), u32::MAX);
        r._power.send("awake".into()).unwrap();
        r.until(120).await;
        assert_eq!(
            r.launches(),
            ["launch a spot 1", "launch b spot 1"],
            "{:?}",
            r.fake.calls()
        );
    }

    /// A host the launcher terminated is not counted for its region, even before a list shows
    /// it go: a wake right after an asleep pass terminated it, whose list of that region
    /// fails, launches in the next region.
    #[tokio::test(start_paused = true)]
    async fn a_host_terminated_is_not_counted_while_its_region_cannot_be_listed() {
        let r = ordered(Arc::new(FakeHosts::default()), &["a", "b"], 1, 8);
        r.until(10).await;
        assert_eq!(r.live(), counts(&[("a", 1)]));
        r._power.send("asleep".into()).unwrap();
        // The asleep pass runs at the power change and terminates the host.
        r.until(11).await;
        assert_eq!(r.terminates().len(), 1, "{:?}", r.fake.calls());
        r.fake
            .fail_lists
            .lock()
            .unwrap()
            .insert("a".into(), u32::MAX);
        r._power.send("awake".into()).unwrap();
        r.until(20).await;
        assert_eq!(
            r.launches(),
            ["launch a spot 1", "launch b spot 1"],
            "{:?}",
            r.fake.calls()
        );
    }

    /// A host that reports a spot interruption is not counted for its region while the region
    /// cannot be listed, so its replacement is launched in the next region at the notice.
    #[tokio::test(start_paused = true)]
    async fn a_draining_host_is_not_counted_while_its_region_cannot_be_listed() {
        let r = ordered(Arc::new(FakeHosts::default()), &["a", "b"], 2, 8);
        r.until(10).await;
        assert_eq!(r.live(), counts(&[("a", 2)]));
        let id = r.fake.hosts.lock().unwrap()["a"][0].id.clone();
        r.fake
            .fail_lists
            .lock()
            .unwrap()
            .insert("a".into(), u32::MAX);
        r.draining.send(HostNotice::Draining(id)).unwrap();
        r.until(20).await;
        assert_eq!(
            r.launches(),
            ["launch a spot 2", "launch b spot 1"],
            "{:?}",
            r.fake.calls()
        );
    }

    /// A host a GPU of which left the PCIe link gets its replacement while it runs, and is
    /// terminated only once it drains, which the coordinator says when the replacement serves:
    /// EC2 showing the replacement running is not enough. With one awake host too, where a
    /// reclaimed host's replacement waits for EC2 to take the instance.
    #[tokio::test(start_paused = true)]
    async fn a_host_with_a_dead_gpu_runs_until_its_replacement_serves() {
        for awake in [1, 2] {
            let r = ordered(Arc::new(FakeHosts::default()), &["r"], awake, 8);
            r.until(10).await;
            let old = r.first_host();
            r.draining.send(HostNotice::Replace(old.clone())).unwrap();
            r.until(100).await;
            assert_eq!(
                r.launches(),
                [format!("launch r spot {awake}"), "launch r spot 1".into()]
            );
            assert_eq!(r.live(), counts(&[("r", awake as usize + 1)]));
            assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
            r.draining.send(HostNotice::Draining(old.clone())).unwrap();
            r.until(200).await;
            assert_eq!(r.terminates(), [format!("terminate r {old}")]);
            assert_eq!(r.launches().len(), 2, "{:?}", r.fake.calls());
        }
    }

    /// A wake that comes before EC2 has taken the hosts of the last one still replaces the host
    /// with the dead GPU: the coordinator does not say so again.
    #[tokio::test(start_paused = true)]
    async fn a_short_sleep_keeps_the_replacement_of_a_host_with_a_dead_gpu() {
        let r = ordered(Arc::new(FakeHosts::default()), &["r"], 2, 8);
        r.until(10).await;
        let old = r.first_host();
        r.draining.send(HostNotice::Replace(old.clone())).unwrap();
        r.until(100).await;
        assert_eq!(r.live(), counts(&[("r", 3)]));
        *r.fake.fail_terminate.lock().unwrap() = u32::MAX;
        r._power.send("asleep".into()).unwrap();
        r.until(110).await;
        r._power.send("awake".into()).unwrap();
        *r.fake.fail_terminate.lock().unwrap() = 0;
        r.until(200).await;
        assert_eq!(r.live(), counts(&[("r", 3)]), "{:?}", r.fake.calls());
        r.draining.send(HostNotice::Draining(old.clone())).unwrap();
        r.until(300).await;
        assert_eq!(r.terminates().last(), Some(&format!("terminate r {old}")));
        assert_eq!(r.live(), counts(&[("r", 2)]));
    }

    /// With no capacity for the replacement the old host is kept, and the shortfall is asked
    /// again as any is. Asleep, the old host goes with the others and nothing is launched.
    #[tokio::test(start_paused = true)]
    async fn a_host_with_a_dead_gpu_stays_while_nothing_can_replace_it() {
        let r = ordered(Arc::new(FakeHosts::default()), &["r"], 2, 8);
        r.until(10).await;
        fake_capacity(&r.fake, "r", Market::Spot, Some(0));
        fake_capacity(&r.fake, "r", Market::OnDemand, Some(0));
        r.draining
            .send(HostNotice::Replace(r.first_host()))
            .unwrap();
        r.until(100).await;
        assert!(r.launches().len() > 3, "{:?}", r.launches());
        assert_eq!(r.live(), counts(&[("r", 2)]));
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        fake_capacity(&r.fake, "r", Market::Spot, None);
        r._power.send("asleep".into()).unwrap();
        r.until(200).await;
        let launches = r.launches().len();
        r.until(300).await;
        assert!(r.live().is_empty(), "{:?}", r.live());
        assert_eq!(r.launches().len(), launches);
    }

    /// Replacements whose agents never say hello are not launched for ever: after one per
    /// awake host the host with the dead GPU counts again, and no other host is touched.
    #[tokio::test(start_paused = true)]
    async fn silent_replacements_of_a_host_with_a_dead_gpu_are_bounded() {
        let fake = Arc::new(FakeHosts::default());
        *fake.launch_state.lock().unwrap() = Some("running".into());
        let r = DeadlineRun::start_cfg(fake, "awake", &["r"], true, |c| c.awake_hosts = 2);
        r.until(10).await;
        let first: Vec<String> = r.fake.live_zones("r").into_keys().collect();
        for id in &first {
            r.hellos.send(id.clone()).unwrap();
        }
        r.draining
            .send(HostNotice::Replace(first[0].clone()))
            .unwrap();
        r.until(5_000).await;
        assert_eq!(r.launches().len(), 1 + 2, "{:?}", r.launches());
        assert_eq!(r.terminates().len(), 2, "{:?}", r.terminates());
        let left: Vec<String> = r.fake.live_zones("r").into_keys().collect();
        assert_eq!(left, first, "a host that serves was terminated");
        assert!(
            r.logs.text().contains("keeping the host with a dead GPU"),
            "{}",
            r.logs.text()
        );
    }

    /// When the replacement turns out no better, it is the host that goes: the one that was to
    /// be replaced counts again, no other is terminated for being one too many, and nothing is
    /// launched.
    #[tokio::test(start_paused = true)]
    async fn a_replacement_that_does_not_serve_goes_and_the_host_stays() {
        for awake in [1, 2] {
            let r = ordered(Arc::new(FakeHosts::default()), &["r"], awake, 8);
            r.until(10).await;
            let first: BTreeSet<String> = r.fake.live_zones("r").into_keys().collect();
            let host = r.first_host();
            r.draining.send(HostNotice::Replace(host.clone())).unwrap();
            r.until(100).await;
            let live: BTreeSet<String> = r.fake.live_zones("r").into_keys().collect();
            let surplus = live.difference(&first).next().expect("one more").clone();
            r.draining
                .send(HostNotice::Keep {
                    host,
                    surplus: surplus.clone(),
                })
                .unwrap();
            r.until(200).await;
            assert!(r.terminates().is_empty(), "something on it is lent");
            r.draining
                .send(HostNotice::Draining(surplus.clone()))
                .unwrap();
            r.until(300).await;
            assert_eq!(r.terminates(), [format!("terminate r {surplus}")]);
            let live: BTreeSet<String> = r.fake.live_zones("r").into_keys().collect();
            assert_eq!(live, first);
            assert_eq!(r.launches().len(), 2, "{:?}", r.fake.calls());
        }
    }

    /// A second host's replacement holds up nothing of the first's: the first goes when it
    /// drains though the second's replacement has no capacity.
    #[tokio::test(start_paused = true)]
    async fn a_replaced_host_goes_while_the_next_ones_replacement_is_pending() {
        let r = ordered(Arc::new(FakeHosts::default()), &["r"], 2, 8);
        r.until(10).await;
        let first: Vec<String> = r.fake.live_zones("r").into_keys().collect();
        r.draining
            .send(HostNotice::Replace(first[0].clone()))
            .unwrap();
        r.until(50).await;
        fake_capacity(&r.fake, "r", Market::Spot, Some(0));
        fake_capacity(&r.fake, "r", Market::OnDemand, Some(0));
        for n in [
            HostNotice::Draining(first[0].clone()),
            HostNotice::Replace(first[1].clone()),
        ] {
            r.draining.send(n).unwrap();
        }
        r.until(100).await;
        assert_eq!(r.terminates(), [format!("terminate r {}", first[0])]);
        assert_eq!(r.live(), counts(&[("r", 2)]));
    }

    /// A launch that gets no answer is not a refusal: it may have launched, so its count is
    /// asked of no other region, in that pass or later, while its token is asked again. Once
    /// the token is given up the shortfall is asked again from the first region.
    #[tokio::test(start_paused = true)]
    async fn a_launch_with_no_answer_is_not_asked_of_the_next_region() {
        let fake = Arc::new(FakeHosts::default());
        *fake.stuck.lock().unwrap() = 1;
        let r = ordered(fake, &["a", "b"], 1, 8);
        r.until(200).await;
        let launches = r.launches();
        assert!(
            launches.len() > 1 && launches.iter().all(|c| c == "launch a spot 1"),
            "only the lost launch is asked again: {launches:?}"
        );
        assert!(r.live().is_empty());
        r.until(300).await;
        assert!(
            r.launches().iter().all(|c| c.starts_with("launch a ")),
            "{:?}",
            r.fake.calls()
        );
        assert_eq!(r.live(), counts(&[("a", 1)]));
    }

    /// A region whose spot the account's quota refuses does not end the pass, and does not
    /// send it to on demand while a later region has spot: the next region's spot launches
    /// the host. Nothing is left short, so nothing is degraded for it.
    #[tokio::test(start_paused = true)]
    async fn a_region_refused_for_quota_is_passed_over_for_the_next_regions_spot() {
        let fake = Arc::new(FakeHosts::default());
        fake_capacity(&fake, "a", Market::Spot, Some(0));
        fake.refusal.lock().unwrap().insert(
            Market::Spot,
            "MaxSpotInstanceCountExceeded: max spot instance count exceeded".into(),
        );
        let r = ordered(fake, &["a", "b", "c"], 1, 8);
        r.until(60).await;
        assert_eq!(r.launches(), ["launch a spot 1", "launch b spot 1"]);
        assert_eq!(r.live(), counts(&[("b", 1)]));
    }

    /// One region behaves as it did when every region ran `awake_hosts` of its own: the same
    /// requests, in the same order, for a spread launch that meets a spot refusal in the free
    /// zones, falls back to on demand, reaches the on-demand cap and settles for a used zone,
    /// and the same terminate when a host too many appears. This sequence passes on the
    /// coordinator from before #2114 as well.
    #[tokio::test(start_paused = true)]
    async fn one_region_asks_and_terminates_as_it_did_with_a_count_per_region() {
        let fake = Arc::new(FakeHosts::default());
        fake.zones
            .lock()
            .unwrap()
            .insert("r".into(), ["r-a", "r-b", "r-c"].map(String::from).to_vec());
        for z in ["r-b", "r-c"] {
            fake.zone_capacity
                .lock()
                .unwrap()
                .insert(("r".into(), z.into(), Market::Spot), 0);
        }
        *fake.launch_state.lock().unwrap() = Some("running".into());
        let r = DeadlineRun::start_cfg(fake, "awake", &["r"], true, |c| {
            c.awake_hosts = 3;
            c.on_demand_max = 1;
            c.spread = HostSpread::Az;
            c.agent_deadline = None;
        });
        r.until(30).await;
        assert_eq!(
            r.launches(),
            [
                "launch r spot 1",
                "launch r spot 1 in r-b,r-c",
                "launch r on-demand 1 in r-b,r-c",
                "launch r spot 1 in r-c",
                "launch r spot 1",
            ]
        );
        let od = r.fake.hosts.lock().unwrap()["r"]
            .iter()
            .find(|h| h.market == Market::OnDemand)
            .map(|h| h.id.clone())
            .expect("an on-demand host");
        r.fake
            .hosts
            .lock()
            .unwrap()
            .get_mut("r")
            .unwrap()
            .push(host("i-extra", "running", Market::Spot));
        r.until(60).await;
        assert_eq!(r.terminates(), [format!("terminate r {od}")]);
        assert_eq!(r.launches().len(), 5, "{:?}", r.fake.calls());
        assert_eq!(r.live(), counts(&[("r", 3)]));
    }

    /// A host EC2 lists running whose agent never says hello is terminated once the deadline
    /// passes, and the shortfall launches its replacement. On 2026-12-09 such a host kept
    /// every GPU tile of a wake from running for 90 minutes, until the fleet slept.
    #[tokio::test(start_paused = true)]
    async fn a_host_whose_agent_never_said_hello_is_terminated_and_replaced() {
        let r = DeadlineRun::awake();
        r.until(10).await;
        let a = r.first_host();
        // First listed running at 2 s: its deadline is 302 s.
        r.until(300).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.until(320).await;
        let calls = r.fake.calls();
        let at = calls
            .iter()
            .position(|c| *c == format!("terminate r {a}"))
            .unwrap_or_else(|| panic!("{calls:?}"));
        assert!(
            calls[at..].iter().any(|c| c.starts_with("launch r spot 1")),
            "a replacement follows: {calls:?}"
        );
        let live: Vec<String> = r.fake.live_zones("r").into_keys().collect();
        assert_eq!(live.len(), 1, "{live:?}");
        assert_ne!(live[0], a);
        let logs = r.logs.text();
        let line = logs
            .lines()
            .find(|l| l.contains("terminating a GPU host whose agent never said hello"))
            .unwrap_or_else(|| panic!("{logs}"));
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains(&a), "{line}");
        assert!(line.contains("waited_s=300"), "{line}");
    }

    /// A host whose agent says hello before the deadline is kept.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_spares_a_host_that_said_hello_in_time() {
        let r = DeadlineRun::awake();
        r.until(250).await;
        r.hellos.send(r.first_host()).unwrap();
        r.until(700).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
    }

    /// One hello is enough: a host heard from once is kept long after the deadline and the
    /// time a hello is remembered for a host no list names.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_spares_a_host_that_said_hello_once() {
        let r = DeadlineRun::awake();
        r.until(60).await;
        r.hellos.send(r.first_host()).unwrap();
        r.until(3000).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
    }

    /// A host whose agent reported a spot interruption is left to the draining rules.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_leaves_a_draining_host_alone() {
        let r = DeadlineRun::awake();
        r.until(10).await;
        r.draining
            .send(HostNotice::Draining(r.first_host()))
            .unwrap();
        r.until(700).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        assert!(!r.logs.text().contains("never said hello"));
    }

    /// An asleep fleet terminates every host by its own rule: a host still running past the
    /// deadline (its terminates fail) is not terminated for its agent. Asleep, every present
    /// host is in the pass's own terminate list, which `late_agents` leaves out.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_leaves_an_asleep_fleet_alone() {
        let fake = Arc::new(FakeHosts::default());
        fake.hosts
            .lock()
            .unwrap()
            .insert("r".into(), vec![host("i-a", "running", Market::Spot)]);
        *fake.fail_terminate.lock().unwrap() = u32::MAX;
        let r = DeadlineRun::start(fake, "asleep");
        r.until(700).await;
        assert!(!r.terminates().is_empty(), "the asleep rule ran");
        let logs = r.logs.text();
        assert!(!logs.contains("never said hello"), "{logs}");
    }

    /// A coordinator that does not own the state object may not hold the agents'
    /// connections, so no deadline runs until it does, and then each starts in full.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_waits_until_the_state_is_owned() {
        let fake = Arc::new(FakeHosts::default());
        fake.hosts
            .lock()
            .unwrap()
            .insert("r".into(), vec![host("i-a", "running", Market::Spot)]);
        let r = DeadlineRun::start_with(fake, "awake", &["r"], false);
        r.until(700).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.owned.send(true).unwrap();
        // The clock starts at the first owned pass, at most a 15 s poll after 700 s.
        r.until(990).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.until(1040).await;
        assert_eq!(r.terminates(), vec!["terminate r i-a".to_string()]);
    }

    /// A region that cannot be listed does not stop the deadline in another: its host's
    /// hello is not refused for that listing (`agents::FleetHosts::check`), so a host there
    /// that never says hello is still replaced.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_runs_in_a_region_beside_one_that_cannot_be_listed() {
        let fake = Arc::new(FakeHosts::default());
        fake.hosts
            .lock()
            .unwrap()
            .insert("a".into(), vec![host("i-a", "running", Market::Spot)]);
        fake.hosts
            .lock()
            .unwrap()
            .insert("b".into(), vec![host("i-b", "running", Market::Spot)]);
        fake.fail_lists.lock().unwrap().insert("a".into(), u32::MAX);
        let r = DeadlineRun::start_with(fake, "awake", &["a", "b"], true);
        r.until(700).await;
        assert_eq!(r.terminates(), vec!["terminate b i-b".to_string()]);
    }

    /// A region that cannot be listed keeps its hosts' clocks, and the extension its failures
    /// give is capped at `HELLO_RETRY` past the deadline: a host due at 300 s whose region
    /// cannot be listed from 100 s to 700 s is terminated by the first pass that lists it.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_terminates_once_a_long_failing_region_lists_again() {
        let fake = Arc::new(FakeHosts::default());
        fake.hosts
            .lock()
            .unwrap()
            .insert("a".into(), vec![host("i-a", "running", Market::Spot)]);
        let r = DeadlineRun::start_with(fake, "awake", &["a"], true);
        r.until(100).await;
        r.fake
            .fail_lists
            .lock()
            .unwrap()
            .insert("a".into(), u32::MAX);
        r.until(700).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.fake.fail_lists.lock().unwrap().insert("a".into(), 0);
        // Passes every 2 s from 105 s: 699 s fails, 701 s lists, past the 350 s cap.
        r.until(705).await;
        assert_eq!(r.terminates(), vec!["terminate a i-a".to_string()]);
    }

    /// One failed listing costs a host's deadline a redial and a check, not a restart: one
    /// throttled DescribeInstances near the deadline moves it from 302 s to 337 s, not to
    /// 589 s (#2419).
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_counts_through_one_failed_listing() {
        let r = DeadlineRun::awake();
        r.until(10).await;
        let a = r.first_host();
        // Listed running at 2 s, then every 15 s: the pass at 287 s fails, the next lists.
        r.until(280).await;
        r.fake.fail_lists.lock().unwrap().insert("r".into(), 1);
        r.until(330).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.until(345).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
    }

    /// A host's clock starts when its region's list returns, not when the pass began: a list
    /// that took 20 s does not take 20 s off its agent's time.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_starts_when_the_list_returns() {
        let fake = Arc::new(FakeHosts::default());
        fake.hosts
            .lock()
            .unwrap()
            .insert("r".into(), vec![host("i-a", "running", Market::Spot)]);
        let held = fake.hold_lists.clone().lock_owned().await;
        let r = DeadlineRun::start(fake, "awake");
        r.until(20).await;
        drop(held);
        r.until(310).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.until(330).await;
        assert_eq!(r.terminates(), vec!["terminate r i-a".to_string()]);
    }

    /// Before a host is terminated for its agent, its console is read and its last 40 lines
    /// are logged at warn, each naming the instance.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_logs_the_console_before_terminating() {
        let r = DeadlineRun::awake();
        let text: String = (1..=50).map(|i| format!("line {i}\r\n")).collect();
        *r.fake.console_text.lock().unwrap() = text;
        r.until(10).await;
        let a = r.first_host();
        r.until(320).await;
        let calls = r.fake.calls();
        let read = calls.iter().position(|c| *c == format!("console r {a}"));
        let term = calls.iter().position(|c| *c == format!("terminate r {a}"));
        assert!(
            matches!((read, term), (Some(x), Some(y)) if x < y),
            "{calls:?}"
        );
        let logs = r.logs.text();
        let lines: Vec<&str> = logs
            .lines()
            .filter(|l| {
                l.contains("console of a GPU host whose agent never said hello")
                    && l.contains("console=")
            })
            .collect();
        assert_eq!(lines.len(), 40, "{logs}");
        assert!(
            lines.iter().all(|l| l.contains("WARN") && l.contains(&a)),
            "{logs}"
        );
        assert!(lines[0].contains("console=\"line 11\""), "{}", lines[0]);
        assert!(lines[39].contains("console=\"line 50\""), "{}", lines[39]);
        assert!(!logs.contains("console=\"line 10\""), "{logs}");
    }

    /// A console read that fails is logged and the host is terminated regardless.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_terminates_when_the_console_read_fails() {
        let r = DeadlineRun::awake();
        *r.fake.fail_console.lock().unwrap() = Some("injected console refusal".into());
        r.until(10).await;
        let a = r.first_host();
        r.until(320).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
        let logs = r.logs.text();
        let line = logs
            .lines()
            .find(|l| l.contains("injected console refusal"))
            .unwrap_or_else(|| panic!("{logs}"));
        assert!(line.contains("WARN") && line.contains(&a), "{line}");
    }

    /// A console read that never answers holds the terminate for one request timeout only.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_terminates_when_the_console_read_hangs() {
        let r = DeadlineRun::awake();
        *r.fake.console_delay.lock().unwrap() = Some(Duration::from_secs(3600));
        r.until(10).await;
        let a = r.first_host();
        // Due at 302 s; the read gives up at 322 s.
        r.until(315).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.until(330).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
        let logs = r.logs.text();
        assert!(logs.contains("got no answer"), "{logs}");
    }

    /// A console answer is base64; no `output` element is an empty console.
    #[test]
    fn a_console_answer_is_decoded() {
        let xml = "<GetConsoleOutputResponse><instanceId>i-0</instanceId><timestamp>t</timestamp>\
                   <output>Ym9vdA0KYWdlbnQ6IGNhbm5vdCByZWFjaCB0aGUgY29v\ncmRpbmF0b3IK/yBlbmQK</output>\
                   </GetConsoleOutputResponse>";
        let text = parse_console_output(xml).unwrap();
        assert_eq!(
            last_lines(&text, 2),
            ["agent: cannot reach the coordinator", "\u{fffd} end"]
        );
        assert_eq!(last_lines(&text, 40).len(), 3);
        assert_eq!(
            parse_console_output("<GetConsoleOutputResponse/>").unwrap(),
            ""
        );
        assert!(parse_console_output("<output>not*base64</output>").is_err());
    }

    /// A hello accepted while the console of its late host is read spares the host: hellos
    /// are drained again just before the terminate request is sent.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_spares_a_host_heard_from_during_the_console_read() {
        let r = DeadlineRun::awake();
        *r.fake.console_delay.lock().unwrap() = Some(Duration::from_secs(10));
        r.until(10).await;
        let a = r.first_host();
        // Due at 302 s; the console read runs until 312 s.
        r.until(306).await;
        assert!(r.fake.calls().contains(&format!("console r {a}")));
        r.hellos.send(a.clone()).unwrap();
        r.until(700).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        assert!(r.logs.text().contains("keeping it"), "{}", r.logs.text());
    }

    /// A region that keeps failing extends a late host's deadline by `HELLO_RETRY` at most:
    /// one listing in three fails (a failure every 32 s or so), so an extension from every
    /// failure would never let the deadline act. Each failure spares the host past the next
    /// pass, so it goes at the cap: the deadline and one `HELLO_RETRY`, within one poll.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_extends_once_for_a_region_that_keeps_failing() {
        let r = DeadlineRun::awake();
        r.until(10).await;
        let a = r.first_host();
        r.fake.fail_every.lock().unwrap().insert("r".into(), (3, 0));
        // Listed running at 2 s: due at 302 s, capped at 352 s, plus a 15 s poll.
        r.until(350).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.until(367).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
    }

    /// The latest failure counts, not the first: listed at 2 s, failures at 257 s and 301 s
    /// (the deadline less 45 s and less 1 s) spare the host until 351 s, not 307 s.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_counts_from_the_latest_failed_listing() {
        let r = DeadlineRun::awake();
        r.until(10).await;
        let a = r.first_host();
        r.until(257).await;
        r.hello_failures.report("r".into(), Instant::now());
        r.until(301).await;
        r.hello_failures.report("r".into(), Instant::now());
        r.until(350).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.until(366).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
    }

    /// Hellos are drained before each region's terminate request: a hello for region b's
    /// host that arrives while region a's terminate is under way keeps b's host.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_spares_a_host_heard_from_during_another_regions_terminate() {
        let fake = Arc::new(FakeHosts::default());
        for (region, id) in [("a", "i-a"), ("b", "i-b")] {
            fake.hosts
                .lock()
                .unwrap()
                .insert(region.into(), vec![host(id, "running", Market::Spot)]);
        }
        let held = fake.hold_terminates.clone().lock_owned().await;
        let r = DeadlineRun::start_with(fake, "awake", &["a", "b"], true);
        // Both due at 300 s.
        r.until(305).await;
        assert_eq!(r.terminates(), vec!["terminate a i-a".to_string()]);
        r.hellos.send("i-b".into()).unwrap();
        drop(held);
        r.until(700).await;
        assert_eq!(r.terminates(), vec!["terminate a i-a".to_string()]);
        assert!(r.logs.text().contains("keeping it"), "{}", r.logs.text());
    }

    /// A failed listing a hello check reports while a late host's console is read spares the
    /// host in that pass: reported at 306 s, during a read from 302 s to 312 s, it moves the
    /// host's due time to the 352 s cap.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_spares_a_host_for_a_failed_listing_during_the_console_read() {
        let r = DeadlineRun::awake();
        *r.fake.console_delay.lock().unwrap() = Some(Duration::from_secs(10));
        r.until(10).await;
        let a = r.first_host();
        r.until(306).await;
        assert!(r.fake.calls().contains(&format!("console r {a}")));
        r.hello_failures.report("r".into(), Instant::now());
        r.until(345).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.until(367).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
        // Read again for the terminate it was kept from, not only before the deferral.
        let reads = r
            .fake
            .calls()
            .iter()
            .filter(|c| **c == format!("console r {a}"))
            .count();
        assert_eq!(reads, 2, "{:?}", r.fake.calls());
    }

    /// A failed listing in an agent's hello check spares its region's late host as a failed
    /// listing of the launcher's own: reported at 290 s, it moves the 302 s deadline to 340 s.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_spares_a_host_for_a_failed_listing_of_a_hello_check() {
        let r = DeadlineRun::awake();
        r.until(10).await;
        let a = r.first_host();
        r.until(290).await;
        r.hello_failures.report("r".into(), Instant::now());
        r.until(335).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.until(345).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
    }

    /// A burst of failed hello-check listings for one region does not hide another region's:
    /// 64 reports for region a, then one for b, all before `run` drains them, spare b's host.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_keeps_every_regions_hello_check_failure_through_a_burst() {
        let fake = Arc::new(FakeHosts::default());
        for (region, id) in [("a", "i-a"), ("b", "i-b")] {
            fake.hosts
                .lock()
                .unwrap()
                .insert(region.into(), vec![host(id, "running", Market::Spot)]);
        }
        let r = DeadlineRun::start_with(fake, "awake", &["a", "b"], true);
        r.until(290).await;
        for _ in 0..64 {
            r.hello_failures.report("a".into(), Instant::now());
        }
        r.hello_failures.report("b".into(), Instant::now());
        r.until(335).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        // Past b's capped due time (340 s) both are terminated: the hosts are not spared for
        // another reason.
        r.until(345).await;
        assert_eq!(
            r.terminates(),
            vec!["terminate a i-a".to_string(), "terminate b i-b".to_string()]
        );
    }

    /// The consoles of every region's late hosts are read at the same time: with two regions
    /// whose reads never answer, both terminates land one request timeout after the deadline.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_reads_every_regions_consoles_at_once() {
        let fake = Arc::new(FakeHosts::default());
        for (region, id) in [("a", "i-a"), ("b", "i-b")] {
            fake.hosts
                .lock()
                .unwrap()
                .insert(region.into(), vec![host(id, "running", Market::Spot)]);
        }
        *fake.console_delay.lock().unwrap() = Some(Duration::from_secs(3600));
        let r = DeadlineRun::start_with(fake, "awake", &["a", "b"], true);
        // Due at 300 s; the reads give up at 320 s.
        r.until(315).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.until(330).await;
        assert_eq!(
            r.terminates(),
            vec!["terminate a i-a".to_string(), "terminate b i-b".to_string()]
        );
    }

    /// A console line is logged up to 1,000 characters, cut on a character boundary, with
    /// its full length: a 64 KiB console with no newline logs one bounded line.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_cuts_a_long_console_line() {
        let r = DeadlineRun::awake();
        *r.fake.console_text.lock().unwrap() = "é".repeat(32 * 1024);
        r.until(320).await;
        let logs = r.logs.text();
        let lines: Vec<&str> = logs.lines().filter(|l| l.contains("console=")).collect();
        assert_eq!(lines.len(), 1, "{}", logs.len());
        let line = lines[0];
        assert_eq!(line.matches('é').count(), 1000, "{}", line.len());
        assert!(
            line.contains("truncated_from_chars=32768"),
            "{}",
            &line[..200]
        );
    }

    /// A hello accepted while a pass is under way spares its host in that pass.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_spares_a_host_heard_from_during_the_pass() {
        let r = DeadlineRun::awake();
        r.until(10).await;
        let a = r.first_host();
        // The pass at the 302 s deadline waits inside its list until the hello is sent.
        r.until(295).await;
        let held = r.fake.hold_lists.clone().lock_owned().await;
        r.until(305).await;
        r.hellos.send(a).unwrap();
        r.until(306).await;
        drop(held);
        r.until(700).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
    }

    /// A hello only spares a host: hellos arriving do not start passes of their own.
    #[tokio::test(start_paused = true)]
    async fn agent_hellos_do_not_start_passes() {
        let r = DeadlineRun::awake();
        r.until(60).await;
        r.hellos.send(r.first_host()).unwrap();
        r.until(100).await;
        let lists = |r: &DeadlineRun| {
            r.fake
                .calls()
                .iter()
                .filter(|c| c.starts_with("list"))
                .count()
        };
        let before = lists(&r);
        for i in 0..30 {
            r.hellos.send(format!("i-other-{i}")).unwrap();
            r.until(101 + 2 * i).await;
        }
        let passes = lists(&r) - before;
        assert!(passes <= 5, "{passes} passes in 60 s of hellos");
    }

    /// A terminate that fails is asked again on a later pass, and then the host is replaced.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_retries_a_failed_terminate() {
        let r = DeadlineRun::awake();
        r.until(10).await;
        let a = r.first_host();
        *r.fake.fail_terminate.lock().unwrap() = 1;
        r.until(320).await;
        let calls = r.fake.calls();
        let terminates: Vec<usize> = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| **c == format!("terminate r {a}"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(terminates.len(), 2, "{calls:?}");
        assert!(
            calls[terminates[1]..]
                .iter()
                .any(|c| c.starts_with("launch r spot 1")),
            "{calls:?}"
        );
        assert!(r
            .logs
            .text()
            .contains("whose agent never said hello failed"));
        let reads = calls
            .iter()
            .filter(|c| **c == format!("console r {a}"))
            .count();
        assert_eq!(reads, 1, "the console is read once: {calls:?}");
    }

    /// A group whose launches come up running at once, reading the console of an unheard
    /// host every 30 s as the GPU hosts do, started asleep and woken 1 ms later: a wake this
    /// process saw begin.
    async fn probing() -> DeadlineRun {
        probing_with(|_| {}).await
    }

    /// [`probing`] with its config changed by `edit`.
    async fn probing_with(edit: impl FnOnce(&mut HostConfig)) -> DeadlineRun {
        let fake = Arc::new(FakeHosts::default());
        *fake.launch_state.lock().unwrap() = Some("running".into());
        let r = DeadlineRun::start_cfg(fake, "asleep", &["r"], true, |c| {
            c.console_probe = Some(Duration::from_secs(30));
            edit(c)
        });
        tokio::time::sleep(Duration::from_millis(1)).await;
        r._power.send("awake".into()).unwrap();
        r
    }

    /// A wake that arrives before this coordinator owns the state object is still a wake this
    /// process saw begin, so its hosts can be replaced before their hello deadline.
    #[tokio::test(start_paused = true)]
    async fn a_wake_before_the_state_is_owned_is_a_wake_this_process_saw() {
        let fake = Arc::new(FakeHosts::default());
        let r = DeadlineRun::start_cfg(fake, "asleep", &["r"], false, |c| {
            c.console_probe = Some(Duration::from_secs(30))
        });
        tokio::time::sleep(Duration::from_millis(1)).await;
        r._power.send("awake".into()).unwrap();
        r.owned.send(true).unwrap();
        r.until(10).await;
        r.first_host();
        let logs = r.logs.text();
        assert!(!logs.contains("when this process started"), "{logs}");
    }

    /// A console as the hosts of #2766 printed it: the boot, cloud-init finding no network
    /// interface, then `retries` failed metadata requests.
    fn no_nic_console(retries: usize) -> String {
        let mut text = String::from(
            "[    3.300000] pciehp 0000:00:1f.0:pcie004: Slot #31 AttnBtn- PwrCtrl+ MRL- AttnInd-\r\n\
             [    3.310000] pci 0000:00:05.0: [1d0f:ec20] type 00 class 0x020000 PCIe Endpoint\r\n\
             [    3.320000] systemd[1]: Starting cloud-init-local.service\r\n",
        );
        text.push_str(&format!(
            "[    6.150000] cloud-init[700]: DataSourceEc2.py[ERROR]: {NO_NIC}\r\n"
        ));
        for i in 0..retries {
            text.push_str(&format!(
                "[   {}.000000] cloud-init[700]: url_helper.py[WARNING]: Calling 'http://169.254.169.254/latest/api/token' failed [{i}/240s]: [Errno 101] Network is unreachable\r\n",
                7 + i
            ));
        }
        text
    }

    /// A host whose console shows cloud-init finding no network interface (#2766) is
    /// terminated as soon as a console read shows it, not at its hello deadline, and the
    /// shortfall launches its replacement in the same wake.
    #[tokio::test(start_paused = true)]
    async fn a_host_whose_console_shows_no_nic_is_replaced_before_its_deadline() {
        let r = probing().await;
        r.until(10).await;
        let a = r.first_host();
        r.fake
            .console_of
            .lock()
            .unwrap()
            .insert(a.clone(), no_nic_console(20));
        // First listed running at 2 s; its console is first read at 32 s.
        r.until(60).await;
        let calls = r.fake.calls();
        let at = calls
            .iter()
            .position(|c| *c == format!("terminate r {a}"))
            .unwrap_or_else(|| panic!("terminated at the first console read: {calls:?}"));
        assert!(
            calls[at..].iter().any(|c| c.starts_with("launch r spot 1")),
            "a replacement follows: {calls:?}"
        );
        let live: Vec<String> = r.fake.live_zones("r").into_keys().collect();
        assert_eq!(live.len(), 1, "{live:?}");
        assert_ne!(live[0], a);
        let logs = r.logs.text();
        let line = logs
            .lines()
            .find(|l| l.contains("booted with no network interface") && l.contains("terminating"))
            .unwrap_or_else(|| panic!("{logs}"));
        assert!(line.contains("WARN") && line.contains(&a), "{line}");
        // The replacement's console is clean: it is kept.
        r.until(250).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
    }

    /// A host whose console never shows the signature keeps the whole hello deadline,
    /// though its console is read on the way.
    #[tokio::test(start_paused = true)]
    async fn a_host_whose_console_shows_a_nic_keeps_its_hello_deadline() {
        let r = probing().await;
        *r.fake.console_text.lock().unwrap() =
            "[    3.970000] ena 0000:00:05.0: Elastic Network Adapter (ENA) found\r\n".into();
        r.until(10).await;
        let a = r.first_host();
        r.until(300).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        let reads = r
            .fake
            .calls()
            .iter()
            .filter(|c| **c == format!("console r {a}"))
            .count();
        assert!(
            reads >= 5,
            "the console is read before the deadline: {reads}"
        );
        r.until(320).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
    }

    /// Early replacements are bounded at one per awake host in a wake: when every host
    /// boots with no network interface, the first is replaced early and the next is kept
    /// until its hello deadline, then terminated and replaced as before.
    #[tokio::test(start_paused = true)]
    async fn no_nic_replacements_are_one_per_awake_host_per_wake() {
        let r = probing().await;
        *r.fake.console_text.lock().unwrap() = no_nic_console(20);
        r.until(10).await;
        let a = r.first_host();
        r.until(60).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
        let b = r
            .fake
            .live_zones("r")
            .into_keys()
            .next()
            .expect("a replacement");
        // b runs from about 34 s, so its deadline is near 334 s.
        r.until(330).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
        let logs = r.logs.text();
        assert!(
            logs.lines()
                .any(|l| l.contains(&b) && l.contains("early replacements of this wake are spent")),
            "{logs}"
        );
        r.until(360).await;
        assert_eq!(
            r.terminates(),
            vec![format!("terminate r {a}"), format!("terminate r {b}")]
        );
        assert_eq!(r.fake.live_zones("r").len(), 1);
    }

    /// The console lines that name the network device are logged when a host is given up
    /// on, wherever they are in the console, as well as its last lines (all cloud-init
    /// retries when it booted with no network interface).
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_logs_the_console_lines_that_name_the_nic() {
        let r = DeadlineRun::awake();
        *r.fake.console_text.lock().unwrap() = no_nic_console(100);
        r.until(10).await;
        r.until(320).await;
        let logs = r.logs.text();
        for want in [NO_NIC, "pciehp 0000:00:1f.0", "[1d0f:ec20]"] {
            assert!(
                logs.lines()
                    .any(|l| l.contains(want) && l.contains("names the network device")),
                "{want}: {logs}"
            );
        }
    }

    /// The device lines of a host's first console read are logged when it is given up on,
    /// since by its deadline cloud-init's retries may have pushed them out of the 64 KB EC2
    /// keeps.
    #[tokio::test(start_paused = true)]
    async fn agent_deadline_logs_the_device_lines_of_the_first_console_read() {
        let r = probing().await;
        let early = "[    3.310000] pci 0000:00:05.0: [1d0f:ec20] type 00 class 0x020000\r\n\
                     [    5.000000] systemd[1]: Started cloud-init-local.service\r\n";
        *r.fake.console_text.lock().unwrap() = early.into();
        r.until(40).await;
        *r.fake.console_text.lock().unwrap() =
            "[  290.000000] cloud-init[700]: Network is unreachable\r\n".into();
        r.until(320).await;
        assert_eq!(r.terminates().len(), 1, "{:?}", r.fake.calls());
        let logs = r.logs.text();
        let line = logs
            .lines()
            .find(|l| l.contains("[1d0f:ec20]"))
            .unwrap_or_else(|| panic!("{logs}"));
        assert!(
            line.contains("WARN") && line.contains("read_after_s=30"),
            "{line}"
        );
    }

    /// A console read before the deadline that never answers holds up no pass: a host
    /// that stops meanwhile is terminated at the next pass as without it.
    #[tokio::test(start_paused = true)]
    async fn a_console_read_that_hangs_holds_up_no_pass() {
        let r = probing().await;
        *r.fake.console_delay.lock().unwrap() = Some(Duration::from_secs(3600));
        r.until(10).await;
        let a = r.first_host();
        // Its console is read at 32 s; the next pass is at 47 s.
        r.until(40).await;
        assert!(r.fake.calls().contains(&format!("console r {a}")));
        r.fake.set_state("r", "running", "stopped");
        r.until(50).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
    }

    /// The first console read before the deadline that shows the device lines can finish
    /// while the deadline's own read is in flight: its lines are logged for the host it
    /// terminated, not left queued after it.
    #[tokio::test(start_paused = true)]
    async fn a_first_console_read_that_lands_during_the_deadline_read_is_logged() {
        // Running from 2 s: reads at 50 s, 98 s, ... 290 s, each answering 15 s later, and the
        // deadline at 302 s, whose read answers at 317 s.
        let r = probing_with(|c| c.console_probe = Some(Duration::from_secs(48))).await;
        *r.fake.console_delay.lock().unwrap() = Some(Duration::from_secs(15));
        r.until(296).await;
        // The read asked at 290 s answers at 305 s with the early boot.
        *r.fake.console_text.lock().unwrap() =
            "[    3.310000] pci 0000:00:05.0: [1d0f:ec20] type 00 class 0x020000\r\n".into();
        r.until(310).await;
        // The deadline's read answers at 317 s with retries only.
        *r.fake.console_text.lock().unwrap() =
            "[  290.000000] cloud-init[700]: Network is unreachable\r\n".into();
        r.until(340).await;
        assert_eq!(r.terminates().len(), 1, "{:?}", r.fake.calls());
        let logs = r.logs.text();
        let line = logs
            .lines()
            .find(|l| l.contains("[1d0f:ec20]"))
            .unwrap_or_else(|| panic!("{logs}"));
        assert!(
            line.contains("WARN") && line.contains("read_after_s=288"),
            "{line}"
        );
    }

    /// A host chosen early whose terminate is sent after its deadline passed anyway (its
    /// console read took that long) is a deadline terminate: it does not spend the wake's
    /// early replacement, so the next host that boots with no NIC is still replaced early.
    #[tokio::test(start_paused = true)]
    async fn a_no_nic_terminate_sent_after_the_deadline_is_not_charged_to_the_wake() {
        // Running from 2 s: reads at 51 s, 100 s, ... 296 s, each answering 5 s later; the
        // deadline is at 302 s.
        let r = probing_with(|c| c.console_probe = Some(Duration::from_secs(49))).await;
        *r.fake.console_delay.lock().unwrap() = Some(Duration::from_secs(5));
        r.until(10).await;
        let a = r.first_host();
        r.until(290).await;
        *r.fake.console_text.lock().unwrap() = no_nic_console(5);
        // The read asked at 296 s shows it at 301 s; the deadline's read ends at 306 s.
        r.until(310).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
        let b = r
            .fake
            .live_zones("r")
            .into_keys()
            .next()
            .expect("a replacement");
        r.until(400).await;
        assert_eq!(
            r.terminates(),
            vec![format!("terminate r {a}"), format!("terminate r {b}")],
            "{}",
            r.logs.text()
        );
    }

    /// An early terminate whose answer is lost may have taken effect, so it spends the
    /// wake's early replacement: the next host that boots with no NIC waits for its deadline.
    #[tokio::test(start_paused = true)]
    async fn a_no_nic_terminate_whose_answer_is_lost_is_charged_to_the_wake() {
        let r = probing().await;
        *r.fake.console_text.lock().unwrap() = no_nic_console(5);
        r.until(10).await;
        let a = r.first_host();
        *r.fake.lost_terminate.lock().unwrap() = 1;
        r.until(150).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
        let b = r
            .fake
            .live_zones("r")
            .into_keys()
            .next()
            .expect("a replacement");
        let logs = r.logs.text();
        assert!(
            logs.lines()
                .any(|l| l.contains(&b) && l.contains("early replacements of this wake are spent")),
            "{logs}"
        );
    }

    /// EC2 refusing the replacement of a Starts host whose agent never said hello is not
    /// reported as a shortage, whether or not the terminate's answer arrived: the class had a
    /// host and it did not serve. With no such host the same refusal is a shortage.
    #[tokio::test(start_paused = true)]
    async fn a_refused_replacement_of_a_silent_starts_host_is_no_shortage() {
        for (silent, lost) in [(true, 0), (true, 1), (false, 0)] {
            let fake = Arc::new(FakeHosts::default());
            *fake.launch_state.lock().unwrap() = Some("running".into());
            *fake.lost_terminate.lock().unwrap() = lost;
            fake.capacity
                .lock()
                .unwrap()
                .insert(("r".into(), Market::Spot), u32::from(silent));
            let r = DeadlineRun::start_cfg(fake, "awake", &["r"], true, |c| {
                c.class = HostClass::Starts;
                c.on_demand_max = 0;
            });
            r.until(400).await;
            let calls = r.fake.calls();
            assert_eq!(r.terminates().len(), usize::from(silent), "{calls:?}");
            assert!(r.launches().len() > usize::from(silent), "{calls:?}");
            assert!(r.live().is_empty(), "{:?}", r.live());
            let told = r.shortages.lock().unwrap().clone();
            assert_eq!(
                told.iter().any(|codes| !codes.is_empty()),
                !silent,
                "silent host {silent}, lost answers {lost}: {told:?}"
            );
        }
    }

    /// A coordinator that starts while the fleet is awake cannot know what the wake has
    /// spent, so it replaces no host early until the next wake; the deadline still holds.
    #[tokio::test(start_paused = true)]
    async fn a_coordinator_started_into_a_wake_replaces_no_host_early() {
        let fake = Arc::new(FakeHosts::default());
        *fake.launch_state.lock().unwrap() = Some("running".into());
        *fake.console_text.lock().unwrap() = no_nic_console(5);
        let r = DeadlineRun::start_cfg(fake, "awake", &["r"], true, |c| {
            c.console_probe = Some(Duration::from_secs(30))
        });
        r.until(10).await;
        let a = r.first_host();
        r.until(250).await;
        assert!(r.terminates().is_empty(), "{:?}", r.fake.calls());
        r.until(320).await;
        assert_eq!(r.terminates(), vec![format!("terminate r {a}")]);
    }
}
