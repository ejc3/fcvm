//! What the coordinator sends out, derived from the state: the browser snapshot, each
//! host's slot assignment, the EC2 and Lambda drivers' assignments and the shared scene.

use crate::protocol::{
    AssignMinecraft, AssignPhone, AssignSlot, AssignWindows, ForkFrom, SharedScene,
};
use crate::scene::Scene;
use crate::state::*;
use crate::tiling::{Half, Rect};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize)]
pub struct TileView {
    /// The tile's place: `fcvm:<k>`, `ec2:<k>` or `lambda:<k>`, 1-based, row-major.
    pub id: String,
    pub half: Half,
    /// Its rectangle from `layout.from_frame` on.
    pub rect: Rect,
    /// Its rectangle before, when the current layout generation moved it (null for a tile
    /// that is new or did not move).
    pub previous_rect: Option<Rect>,
    /// `waiting_capacity` (dark), `borrowed` (lent to a visitor, drawn black),
    /// `relaunching` (desired generation not yet reported), or the slot's reported phase.
    pub phase: String,
    /// The slot behind the tile (`slot-3`, `ec2-2`, `lam-1`); null for an fcvm place with no
    /// GPU.
    pub slot: Option<String>,
    /// The frame WebSocket over IPv6 and over IPv4. With published names (the fleet's
    /// coordinator) both are null until the launch's DNS names are published in its
    /// subzone; a viewer uses one family for every tile.
    pub frame_url: Option<String>,
    pub frame_url_v4: Option<String>,
    pub gpu: Option<Gpu>,
    pub host: Option<String>,
    /// Where the tile runs, safe to show a viewer (`EC2 in <region>`): the same wording for
    /// both halves, unlike `host`, which is the agent's own name. Null until the slot reports it.
    pub place: Option<String>,
    pub vm: Option<String>,
    pub generation: Option<u64>,
    pub fps: Option<f64>,
    pub gpu_stats: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vm_stats: Option<crate::protocol::VmStats>,
    pub error: Option<String>,
    /// Why the tile is not running when that is a fault.
    pub failure: Option<TileFailure>,
    pub last_relaunch: Option<RelaunchView>,
    /// While the tile's GPU is lent to a visitor's private session.
    pub borrowed: Option<BorrowedView>,
    /// A phone's take-over actions: what its host carries out (`apply::phone_offers`).
    /// Absent for a wall tile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<&'static str>>,
    /// A phone's app in front, `app` (Robot Park) or `browser`, as the actions the coordinator
    /// accepted for its current launch leave it (`PhoneSlot::front`): taps reach a phone only
    /// while it is `app`. Absent for a wall tile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub front: Option<&'static str>,
}

/// The current layout generation: from frame `from_frame` (scene time `from_t`) every
/// tile draws its `rect`; before it, a tile with a `previous_rect` drew that.
#[derive(Debug, Clone, Serialize)]
pub struct LayoutView {
    pub generation: u64,
    pub from_frame: i64,
    pub from_t: f64,
    /// Each half's rectangle; null for a half with no places. `ec2` is the AWS half: its EC2
    /// tiles and its Lambda tiles.
    pub fcvm: Option<Rect>,
    pub ec2: Option<Rect>,
}

/// A tile's fault: `relaunch_failed` (its VM did not come back; the agent tries again at
/// `retry_at`).
#[derive(Debug, Clone, Serialize)]
pub struct TileFailure {
    pub kind: String,
    pub message: String,
    pub retry_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BorrowedView {
    pub session: String,
    pub viewer: String,
    pub since: u64,
    pub until: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RelaunchView {
    pub clicked_at: u64,
    pub by: String,
    pub first_frame_at: Option<u64>,
    pub phases: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostView {
    pub name: String,
    pub arch: String,
    pub gpus: Vec<Gpu>,
    pub draining: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FleetView {
    pub hosts: Vec<HostView>,
    /// GPUs across all hosts, draining ones included.
    pub gpus: usize,
    /// fcvm slots rendering or on standby (not draining).
    pub fcvm_gpus: usize,
    /// EC2 tiles holding an instance.
    pub ec2_instances: usize,
    /// Tiles on the fcvm side and on the EC2 side: their configured places, dark ones
    /// included.
    pub n: usize,
    pub ec2_n: usize,
    /// EC2 tiles without an instance (launching or waiting for capacity): dark tiles.
    pub ec2_waiting: usize,
    /// The AWS half's Lambda tiles, as its EC2 tiles' three counts: tiles holding an
    /// execution environment, places, and tiles without one. All absent when the fleet has
    /// no Lambda tile.
    #[serde(skip_serializing_if = "is_zero")]
    pub lambda_environments: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub lambda_n: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub lambda_waiting: usize,
    pub max_tiles: usize,
    /// The standby pool: GPUs beyond `max_tiles`, kept reset, scrubbed and bound with no
    /// VM, and how many of them have reported ready.
    pub standby: Vec<String>,
    pub standby_ready: usize,
    /// GPUs starting their VM before they join the wall (slot ids).
    pub warming: Vec<String>,
    pub power: PowerView,
    /// With a daily spend ceiling: today's spend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spend: Option<SpendView>,
    /// Every host whose agent registered since `since` (crate::state::Registrations).
    pub agents: AgentsView,
    /// Whether this coordinator has a Starts host class (`--starts-template`): `false` means no
    /// Starts host can launch. Always present.
    pub starts_class: bool,
    /// While EC2 has no Starts host to give (`crate::state::StartsShortage`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_shortage: Option<crate::state::StartsShortage>,
    /// While the Starts host is on its way (`crate::state::StartsBoot`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_boot: Option<crate::state::StartsBoot>,
    /// The starts a second the last Starts host was set to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_machine_rate: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentsView {
    pub since: u64,
    pub hosts: Vec<AgentSeenView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentSeenView {
    pub name: String,
    pub first_at: u64,
    pub last_at: u64,
}

/// Totals since the fleet was first started.
#[derive(Debug, Clone, Serialize)]
pub struct CountersView {
    pub restores: u64,
    pub restores_last_hour: u64,
    pub scrubs: u64,
    pub scrub_failures: u64,
}

/// Wall tiles lent to visitors: at most `cap` at once; the next comes back at
/// `next_return_at`.
#[derive(Debug, Clone, Serialize)]
pub struct BorrowView {
    pub cap: usize,
    pub lent: usize,
    pub next_return_at: Option<u64>,
}

/// The latest race, as the page draws it: when it started, who started it (`schedule`
/// for the owner's cadence), each half's progress and, once done, its time.
#[derive(Debug, Clone, Serialize)]
pub struct RelaunchAllView {
    pub race: u64,
    pub started_at: u64,
    pub by: String,
    pub fcvm_done_at: Option<u64>,
    pub ec2_done_at: Option<u64>,
    /// Tiles still to reach their first frame.
    pub fcvm_pending: usize,
    pub ec2_pending: usize,
    /// Tiles timed in each half.
    pub fcvm_gpus: usize,
    pub ec2_gpus: usize,
    /// Each half's time once done: click to the last first frame, less EC2 capacity waits.
    pub fcvm_ms: Option<u64>,
    pub ec2_ms: Option<u64>,
    /// EC2 capacity waits finished so far (kept out of `ec2_ms`), and since when the
    /// half's current wait has run (null when none runs).
    pub ec2_capacity_wait_ms: u64,
    pub ec2_waiting_since: Option<u64>,
    /// The Lambda tiles' progress, timed apart from the EC2 tiles' and in the same shape
    /// (`lambda_done_at`, `lambda_pending`, ...), when the race had Lambda tiles; absent
    /// otherwise.
    #[serde(flatten)]
    pub lambda: Option<LambdaRaceView>,
}

/// The Lambda tiles of the latest race. `lambda_ms` is click to the coordinator seeing each
/// tile's new execution environment's first frame, less capacity waits Lambda named: the
/// same event that ends the fcvm and EC2 times.
#[derive(Debug, Clone, Serialize)]
pub struct LambdaRaceView {
    pub lambda_done_at: Option<u64>,
    pub lambda_pending: usize,
    pub lambda_gpus: usize,
    pub lambda_ms: Option<u64>,
    pub lambda_capacity_wait_ms: u64,
    pub lambda_waiting_since: Option<u64>,
}

/// One half of the scoreboard; null until a race of that half has finished. Only
/// measured numbers, capacity waits left out of the times.
#[derive(Debug, Clone, Serialize)]
pub struct HalfScore {
    /// Median over the last finished races (up to 20).
    pub median_ms: u64,
    pub last_ms: u64,
    /// Races the median is over.
    pub races: usize,
    /// Tiles timed in the last race.
    pub measured_on: usize,
    pub last_capacity_wait_ms: u64,
    pub last_race: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Scoreboard {
    pub fcvm: Option<HalfScore>,
    pub ec2: Option<HalfScore>,
    /// The Lambda tiles' own row, apart from the EC2 tiles' though both are on the AWS half;
    /// absent until a race with Lambda tiles has finished their part.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lambda: Option<HalfScore>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NudgeTarget {
    /// The viewpoint's name, what `nudge` sends as `target`.
    pub id: String,
    pub label: String,
    pub votes: usize,
    /// When the camera gets there if it wins the open vote (Unix ms).
    pub arrive_at: u64,
}

/// The directed camera: the open vote, for the first hold not yet decided, with its votes.
#[derive(Debug, Clone, Serialize)]
pub struct NudgesView {
    pub targets: Vec<NudgeTarget>,
    /// The viewpoint the camera holds on now, or null while it flies, and its label.
    pub holding: Option<String>,
    pub holding_label: Option<String>,
    /// While holding, when the camera leaves for the next hold (Unix ms).
    pub next_hold_at: Option<u64>,
    /// The next hold once the vote has closed, and when the camera arrives there.
    pub next: Option<String>,
    pub next_label: Option<String>,
    pub arrive_next_at: Option<u64>,
    /// The target that wins if the open vote closed now (the default when nobody voted).
    pub leading: String,
    /// When the open vote opened and when it closes (Unix ms).
    pub opened_at: u64,
    pub closes_at: u64,
}

/// What can be wrong, each with its own kind so the page can label it.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FailureView {
    /// The host got a spot notice or went away; its tiles moved to the others.
    HostReclaimed {
        host: String,
        since: u64,
        retiling: bool,
    },
    /// A coordinator component is not working (the text check).
    CoordinatorDegraded {
        component: String,
        reason: String,
        since: u64,
    },
    /// A GPU out of rotation after a failed reset, scrub or attach, until an operator
    /// releases it.
    GpuQuarantined {
        host: String,
        sbdf: String,
        error: String,
        since: u64,
    },
    /// The host is being replaced because its GPU `sbdf` left the PCIe link; its other tiles
    /// play until its replacement serves. Or it is that replacement (`surplus`).
    HostReplacing {
        host: String,
        sbdf: String,
        since: u64,
        /// `waiting`, `draining`, `late` or `kept` (`crate::state::ReplaceStep`), or `surplus`
        /// for the replacement of a host that was kept.
        step: &'static str,
    },
}

/// The slot's rectangle before the current layout generation moved it.
/// An error as the public view shows it: the text as written, with every AWS account id (a
/// run of exactly 12 digits, also inside an ARN) replaced.
pub fn hide_account_ids(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut digits = String::new();
    let flush = |digits: &mut String, out: &mut String| {
        if digits.len() == 12 {
            out.push_str("(account hidden)");
        } else {
            out.push_str(digits);
        }
        digits.clear();
    };
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            flush(&mut digits, &mut out);
            out.push(c);
        }
    }
    flush(&mut digits, &mut out);
    out
}

fn moved_from(state: &State, s: &Slot) -> Option<Rect> {
    (s.rect_generation == state.fleet.layout.generation)
        .then_some(s.previous_rect)
        .flatten()
}

/// Starting its VM before it joins the wall.
fn is_warming(state: &State, s: &Slot) -> bool {
    crate::state::slot_number(&s.id).is_some_and(|n| state.fleet.warming.contains(&n))
}

/// In the standby pool: an unplaced, unclaimed GPU on a host that is not draining, and not
/// quarantined.
fn in_standby(state: &State, s: &Slot) -> bool {
    let f = &state.fleet;
    !is_warming(state, s)
        && s.position.is_none()
        && s.claim.is_none()
        && !crate::apply::is_quarantined(f, s)
        && s.host
            .as_ref()
            .and_then(|h| f.hosts.get(h))
            .is_some_and(|h| !h.draining)
}

/// A viewer's own GPU, as everyone sees it (no frame URL, no token).
#[derive(Debug, Clone, Serialize)]
pub struct ClaimView {
    pub session: String,
    pub viewer: String,
    pub slot: String,
    pub gpu: Option<Gpu>,
    pub host: Option<String>,
    pub claimed_at: u64,
    pub expires_at: u64,
    pub first_frame_at: Option<u64>,
    /// Click to first frame.
    pub click_to_first_frame_ms: Option<u64>,
    /// The wall tile it borrowed (`fcvm:3`); null for a standby GPU.
    pub borrowed: Option<String>,
}

/// A region an aggregator encodes as one stream: a GPU host's band, or the EC2 half.
#[derive(Debug, Clone, Serialize)]
pub struct AggregateView {
    /// `agg:<host>` or `agg:ec2`.
    pub id: String,
    pub half: Half,
    pub host: Option<String>,
    pub rect: Rect,
    /// The aggregator's frame WebSocket over IPv6 and over IPv4; null until it is serving.
    /// With published names (the fleet's DNS), those of the addresses it serves now, once
    /// published: `wss://agg-<host>-<token>.<zone>/frames` and
    /// `wss://agg-<host>-<token>-v4.<zone>:<port>/frames`. Otherwise the URL it was reported
    /// at, with no IPv4 one. The EC2 half's are `agg-ec2-<token>`, both on 443.
    pub frame_url: Option<String>,
    pub frame_url_v4: Option<String>,
    /// The tiles inside the region, by tile id.
    pub tiles: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ViewersView {
    pub count: usize,
    /// Connected viewers whose page is visible (or has not said).
    pub active: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct WakePhase {
    /// `instance_pending`, `booted`, `store_ready`, `agent_connected`, `tiles_rendering`.
    pub phase: String,
    pub at: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostWakeView {
    /// The EC2 instance id (the host's name once its agent connects).
    pub host: String,
    /// The phases reached so far, in order.
    pub phases: Vec<WakePhase>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PowerView {
    /// `awake`, `asleep` or `waking`.
    pub state: String,
    pub idle_since: Option<u64>,
    pub asleep_since: Option<u64>,
    /// When the current (or last) wake began: the first active viewer.
    pub woke_at: Option<u64>,
    /// While waking: each GPU host's progress.
    pub hosts: Vec<HostWakeView>,
    /// The last completed wake, and the last 20.
    pub last_wake: Option<Wake>,
    pub wakes: Vec<Wake>,
    /// The last arrival: a new viewer connection or a connected page's `wake`.
    pub last_arrival_at: Option<u64>,
    /// When the fleet sleeps if no viewer arrives before then (past while asleep); null
    /// when the fleet does not sleep or `--sleep-without-new-viewer` is 0.
    pub sleep_without_arrival_at: Option<u64>,
    /// `budget` while the day's spend ceiling holds the fleet asleep, `warm` while a warm
    /// window holds it awake; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Today's spend against the daily ceiling (`crate::spend`), with a ceiling set.
#[derive(Debug, Clone, Serialize)]
pub struct SpendView {
    /// Spent today (UTC) through `at`, in USD, to the cent.
    pub usd_today: f64,
    pub ceiling_usd: f64,
    /// The current burn rate, USD per hour, to the cent, and the instances it prices.
    pub usd_per_hour: f64,
    pub instances: u32,
    /// When the ledger was last brought forward (Unix ms); null before the first report.
    pub at: Option<u64>,
    /// The start of the day the ledger is for, and when the next one starts (00:00 UTC).
    pub day_start: u64,
    pub resets_at: u64,
    /// `budget` once the day's spend reached the ceiling; null otherwise.
    pub reason: Option<String>,
    /// Today's spend and the current rate per backing (`hosts`, `ec2`, `lambda`), to the
    /// cent, when the meter splits them; absent otherwise.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub by_backing: BTreeMap<String, BackingSpendView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackingSpendView {
    pub usd_today: f64,
    pub usd_per_hour: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct View {
    pub layout: LayoutView,
    /// The grid's render budget (pixel-samples per frame per tile) and the scene time it
    /// took effect at; null until every tile has reported a fit.
    pub budget: Option<u64>,
    pub budget_from_t: Option<f64>,
    pub tiles: Vec<TileView>,
    pub aggregates: Vec<AggregateView>,
    pub fleet: FleetView,
    pub scene: Scene,
    pub image_aspect: f64,
    /// When the owner's cadence races next, and until when `restart_now` is refused.
    pub next_race_at: Option<u64>,
    pub cooldown_until: Option<u64>,
    pub relaunch_all: Option<RelaunchAllView>,
    pub scoreboard: Scoreboard,
    /// The latest races, newest last (up to 10), with every tile's phases.
    pub races: Vec<Race>,
    pub nudges: NudgesView,
    pub borrow: BorrowView,
    /// Problems that are not one tile's: hosts reclaimed, coordinator components down.
    pub failures: Vec<FailureView>,
    pub claims: Vec<ClaimView>,
    pub counters: CountersView,
    pub viewers: ViewersView,
    pub actions: Vec<Action>,
    /// Phones mode (`?mode=phones`): the phones and their own image. The wall above never
    /// includes a phone. Absent with no phones.
    #[serde(skip_serializing_if = "PhonesView::is_empty")]
    pub phones: PhonesView,
    /// Windows mode (`?mode=windows`): the sandboxes and their own image. Absent with no
    /// sandboxes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows: Option<WindowsView>,
    /// Minecraft mode (`?mode=minecraft`): the servers and their own image. Absent with no
    /// servers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minecraft: Option<MinecraftView>,
    /// Potato mode (`?mode=potato`): the ladder, the round and the players. Absent until a
    /// host has run players.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub potato: Option<crate::potato::PotatoView>,
    /// Pages mode (`?mode=pages`): the renders host's last report and the overlay. Absent
    /// while no host runs the mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renders: Option<crate::renders::RendersView>,
    /// Starts mode (`?mode=starts`): the split-flap microVM demo's stream URLs on the hosts
    /// that serve it. Absent until a host publishes Starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts: Option<StartsView>,
}

/// Starts mode's published stream endpoints (`wss://.../starts/v1`). `host`, `url` and `v4_url`
/// name the first of `hosts`.
#[derive(Debug, Clone, Serialize)]
pub struct StartsView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub v4_url: Option<String>,
    /// Every host that serves the board, in the order a page tries them.
    pub hosts: Vec<StartsHostView>,
}

/// One host that serves the Starts board: at least one of its URLs is there.
#[derive(Debug, Clone, Serialize)]
pub struct StartsHostView {
    pub host: String,
    /// `minecraft::host_key` of `host`: the host's `key` in a `machines` message.
    pub key: String,
    pub kind: StartsHostKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub v4_url: Option<String>,
    /// The verified starts a second its demo is set to; absent from an older agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<u32>,
}

/// What a host that serves the Starts board is: one that runs only that demo, or one of the
/// wall's GPU hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartsHostKind {
    Starts,
    Gpu,
}

impl PhonesView {
    pub fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }
}

/// The Windows sandboxes, laid out in their own image, row-major (`win:<k>`, 1-based).
#[derive(Debug, Clone, Serialize)]
pub struct WindowsView {
    /// What every tile and the take-over panel say about the edition and its use.
    pub label: &'static str,
    pub image_aspect: f64,
    pub tiles: Vec<TileView>,
    /// Sandboxes lent to viewers: at most `cap` at once.
    pub borrow: BorrowView,
    /// How long a borrowed sandbox stays with its viewer.
    pub claim_secs: u64,
    /// The Windows image of the first host (by name) that reported one.
    pub image: Option<crate::windows::WindowsImage>,
    pub last_reset_all: Option<crate::windows::ResetAll>,
}

/// The Minecraft servers, laid out in their own image, row-major (`mc:<k>`, 1-based).
#[derive(Debug, Clone, Serialize)]
pub struct MinecraftView {
    /// The servers' name and version: the first host's (by name) that gave one.
    pub server: Option<String>,
    pub image_aspect: f64,
    /// How long a borrowed server stays with its viewer.
    pub claim_secs: u64,
    /// Servers lent to viewers: at most `cap` at once.
    pub borrow: BorrowView,
    pub last_reset_all: Option<crate::minecraft::ResetAll>,
    /// The last fork that reached `running`.
    pub last_fork: Option<crate::minecraft::LastFork>,
    /// Every server, up to [`crate::minecraft::TILES_LISTED`] of them; with more, the first
    /// that many and every lent one, laid out in an image of their own, and `field` names all.
    pub tiles: Vec<MinecraftTileView>,
    /// With more servers than are listed as tiles: every server, by host, with its view URL.
    /// Their state is not here: it comes in `minecraft_status` messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<MinecraftField>,
}

/// Every Minecraft server of a fleet too large to list as tiles.
#[derive(Debug, Clone, Serialize)]
pub struct MinecraftField {
    pub servers: usize,
    pub hosts: Vec<MinecraftFieldHost>,
}

/// One host's servers, in the order of its status rows.
#[derive(Debug, Clone, Serialize)]
pub struct MinecraftFieldHost {
    /// `minecraft_status.host` (`minecraft::host_key`).
    pub key: String,
    /// The servers' numbers (`mc-<n>`), by their place on the host.
    pub servers: Vec<u32>,
    /// Each one's view URL (`frame_url`), and its IPv4 one when any has one.
    pub frames: crate::minecraft::Squeezed,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frames_v4: Option<crate::minecraft::Squeezed>,
}

/// A server's tile: a wall tile's fields, the name players join it at, and the server its
/// current launch is a copy of.
#[derive(Debug, Clone, Serialize)]
pub struct MinecraftTileView {
    #[serde(flatten)]
    pub tile: TileView,
    /// The frame URL's DNS name (`minecraft::join_host`); null without one.
    pub join: Option<String>,
    /// The slot whose running world the current launch copies; null for a launch from the
    /// gold snapshot.
    pub forked_from: Option<String>,
}

/// The phones, laid out in their own image, row-major (`phone:<k>`, 1-based).
#[derive(Debug, Clone, Serialize)]
pub struct PhonesView {
    pub image_aspect: f64,
    pub tiles: Vec<TileView>,
    /// Phones lent to viewers: at most `cap` at once.
    pub borrow: BorrowView,
    /// How long a borrowed phone stays with its viewer.
    pub claim_secs: u64,
    /// Shared by every viewer (`phones_zoom`): the phones show their app's bars and the page
    /// draws each in a phone body; since when.
    pub zoomed_out: bool,
    pub zoom_at: Option<u64>,
}

fn tile_phase(s: &Slot) -> String {
    if s.observed.generation < s.generation && s.observed.phase != "pending" {
        "relaunching".into()
    } else {
        s.observed.phase.clone()
    }
}

fn tile(state: &State, id: String, half: Half, rect: Rect, slot: Option<&Slot>) -> TileView {
    let lent = slot.and_then(|s| {
        let c = s.claim.as_ref().filter(|c| c.borrowed.is_some())?;
        Some(BorrowedView {
            session: c.session.clone(),
            viewer: c.viewer.clone(),
            since: c.claimed_at,
            until: c.expires_at,
        })
    });
    match slot {
        None => TileView {
            id,
            half,
            rect,
            previous_rect: None,
            phase: "waiting_capacity".into(),
            slot: None,
            frame_url: None,
            frame_url_v4: None,
            gpu: None,
            host: None,
            place: None,
            vm: None,
            generation: None,
            fps: None,
            gpu_stats: None,
            vm_stats: None,
            error: None,
            failure: None,
            last_relaunch: None,
            borrowed: None,
            actions: None,
            front: None,
        },
        Some(s) => TileView {
            id,
            half,
            rect,
            previous_rect: None,
            phase: if lent.is_some() {
                "borrowed".into()
            } else {
                tile_phase(s)
            },
            slot: Some(s.id.clone()),
            // The private VM's frames are for its viewer alone.
            frame_url: if lent.is_some() {
                None
            } else {
                frame_urls(state, s).0
            },
            frame_url_v4: if lent.is_some() {
                None
            } else {
                frame_urls(state, s).1
            },
            gpu: s.gpu.clone(),
            host: s.host.clone(),
            place: s.observed.place.clone(),
            vm: s.observed.vm.clone(),
            generation: Some(s.generation),
            fps: s.observed.fps,
            gpu_stats: s.observed.gpu_stats.clone(),
            vm_stats: s.observed.vm_stats.clone(),
            error: s.observed.error.as_deref().map(hide_account_ids),
            last_relaunch: s.last_relaunch.as_ref().map(|r| RelaunchView {
                clicked_at: r.clicked_at,
                by: r.by.clone(),
                first_frame_at: r.first_frame_at,
                phases: r.phases.clone(),
            }),
            borrowed: lent,
            actions: None,
            front: None,
            failure: (s.observed.phase == "failed" && s.observed.generation >= s.generation).then(
                || TileFailure {
                    kind: "relaunch_failed".into(),
                    message: s
                        .observed
                        .error
                        .as_deref()
                        .map(hide_account_ids)
                        .unwrap_or_default(),
                    retry_at: s.observed.retry_at,
                },
            ),
        },
    }
}

/// The browser snapshot's `state`.
pub fn view(state: &State) -> View {
    let f = &state.fleet;
    let c = &state.config;
    let mut tiles = Vec::with_capacity(f.n + f.fcvm_dark.len() + f.ec2_n + f.lambda_n);
    for (half, units) in [
        (Half::Fcvm, &f.slots),
        (Half::Ec2, &f.ec2),
        (Half::Lambda, &f.lambda),
    ] {
        let mut placed: Vec<&Slot> = units.values().filter(|s| s.position.is_some()).collect();
        placed.sort_by_key(|s| s.position);
        for s in placed {
            let mut t = tile(
                state,
                format!("{}:{}", half.as_str(), s.position.unwrap() + 1),
                half,
                s.rect.expect("a placed slot has a rectangle"),
                Some(s),
            );
            t.previous_rect = (s.rect_generation == f.layout.generation)
                .then_some(s.previous_rect)
                .flatten();
            tiles.push(t);
        }
        // The fcvm places with no GPU follow the live ones, dark.
        if half == Half::Fcvm {
            for (i, rect) in f.fcvm_dark.iter().enumerate() {
                let id = format!("fcvm:{}", f.n + i + 1);
                tiles.push(tile(state, id, half, *rect, None));
            }
        }
    }
    let pool: Vec<&Slot> = f.slots.values().filter(|s| in_standby(state, s)).collect();
    let standby = pool.iter().map(|s| s.id.clone()).collect();
    let standby_ready = pool
        .iter()
        .filter(|s| s.observed.phase == "standby")
        .count();
    let fcvm_gpus = f
        .slots
        .values()
        .filter(|s| {
            s.host
                .as_ref()
                .and_then(|h| f.hosts.get(h))
                .is_some_and(|h| !h.draining)
        })
        .count();
    let tile_id = |half: Half, s: &Slot| s.position.map(|k| format!("{}:{}", half.as_str(), k + 1));
    let mut aggregates: Vec<AggregateView> = f
        .hosts
        .values()
        .filter_map(|h| {
            let rect = h.region?;
            let mut placed: Vec<(usize, String)> = f
                .slots
                .values()
                .filter(|s| s.host.as_deref() == Some(h.name.as_str()))
                .filter_map(|s| Some((s.position?, tile_id(Half::Fcvm, s)?)))
                .collect();
            placed.sort();
            let (frame_url, frame_url_v4) = host_aggregate_urls(state, h);
            Some(AggregateView {
                id: format!("agg:{}", h.name),
                half: Half::Fcvm,
                host: Some(h.name.clone()),
                rect,
                frame_url,
                frame_url_v4,
                tiles: placed.into_iter().map(|(_, id)| id).collect(),
            })
        })
        .collect();
    aggregates.sort_by(|a, b| a.rect.y.total_cmp(&b.rect.y));
    let ec2_aggregator = c.ec2_aggregate_url.is_some()
        || c.ec2_aggregate_ipv6.is_some()
        || c.ec2_aggregate_ipv4.is_some();
    if let (true, Some(rect)) = (ec2_aggregator, f.layout.ec2) {
        let (frame_url, frame_url_v4) = ec2_aggregate_urls(state);
        aggregates.push(AggregateView {
            id: "agg:ec2".into(),
            half: Half::Ec2,
            host: None,
            rect,
            frame_url,
            frame_url_v4,
            // The whole AWS half: its EC2 tiles, then its Lambda tiles.
            tiles: (1..=f.ec2_n)
                .map(|k| format!("ec2:{k}"))
                .chain((1..=f.lambda_n).map(|k| format!("lambda:{k}")))
                .collect(),
        });
    }
    View {
        budget: f.budget.current,
        budget_from_t: f.budget.from_t,
        layout: LayoutView {
            generation: f.layout.generation,
            from_frame: f.layout.from_frame,
            from_t: f.layout.from_frame as f64 / 30.0,
            fcvm: f.layout.fcvm,
            ec2: f.layout.ec2,
        },
        tiles,
        aggregates,
        fleet: FleetView {
            hosts: f
                .hosts
                .values()
                .map(|h| HostView {
                    name: h.name.clone(),
                    arch: h.arch.clone(),
                    gpus: h.gpus.clone(),
                    draining: h.draining,
                })
                .collect(),
            gpus: f.hosts.values().map(|h| h.gpus.len()).sum(),
            fcvm_gpus,
            ec2_instances: f.ec2.values().filter(|s| s.observed.vm.is_some()).count(),
            n: f.n + f.fcvm_dark.len(),
            ec2_n: f.ec2_n,
            ec2_waiting: f.ec2.values().filter(|s| s.observed.vm.is_none()).count(),
            lambda_environments: f
                .lambda
                .values()
                .filter(|s| s.observed.vm.is_some())
                .count(),
            lambda_n: f.lambda_n,
            lambda_waiting: f
                .lambda
                .values()
                .filter(|s| s.observed.vm.is_none())
                .count(),
            max_tiles: c.max_tiles,
            standby,
            standby_ready,
            warming: f
                .warming
                .iter()
                .map(|n| crate::state::slot_name(*n))
                .collect(),
            power: power_view(&f.power, &state.config),
            starts_class: state.config.starts_class,
            starts_shortage: f.starts_shortage.clone(),
            starts_boot: state.fleet.starts_boot.clone(),
            starts_machine_rate: state.fleet.starts_machine_rate,
            spend: spend_view(&f.spend, &state.config),
            agents: AgentsView {
                since: f.registrations.since,
                hosts: f
                    .registrations
                    .hosts
                    .iter()
                    .map(|(name, r)| AgentSeenView {
                        name: name.clone(),
                        first_at: r.first_at,
                        last_at: r.last_at,
                    })
                    .collect(),
            },
        },
        scene: f.scene.clone(),
        image_aspect: c.image_aspect,
        next_race_at: f.next_race_at,
        cooldown_until: f.cooldown_until,
        relaunch_all: f.races.back().map(relaunch_all),
        scoreboard: Scoreboard {
            fcvm: score(f.races.iter().map(|r| (r.id, &r.fcvm))),
            ec2: score(f.races.iter().map(|r| (r.id, &r.ec2))),
            lambda: score(f.races.iter().map(|r| (r.id, &r.lambda))),
        },
        races: f.races.iter().rev().take(10).rev().cloned().collect(),
        nudges: nudges(&f.director, f.scene.epoch_unix_ms),
        borrow: borrow(state),
        failures: failures(state),
        counters: CountersView {
            restores: f.counters.restores,
            restores_last_hour: f.counters.restores_by_minute.iter().map(|(_, n)| n).sum(),
            scrubs: f.counters.scrubs,
            scrub_failures: f.counters.scrub_failures,
        },
        claims: f
            .slots
            .values()
            .filter_map(|s| {
                let k = s.claim.as_ref()?;
                Some(ClaimView {
                    session: k.session.clone(),
                    viewer: k.viewer.clone(),
                    slot: s.id.clone(),
                    gpu: s.gpu.clone(),
                    host: s.host.clone(),
                    claimed_at: k.claimed_at,
                    expires_at: k.expires_at,
                    first_frame_at: k.first_frame_at,
                    click_to_first_frame_ms: k.first_frame_at.map(|t| t - k.claimed_at),
                    borrowed: k.borrowed.clone(),
                })
            })
            .collect(),
        viewers: ViewersView {
            count: f.viewers.len(),
            active: f.viewers.keys().filter(|v| !f.hidden.contains(*v)).count(),
        },

        actions: f.actions.iter().cloned().collect(),
        phones: phones_view(state),
        windows: windows_view(state),
        minecraft: minecraft_view(state),
        potato: state.fleet.potato.view(&state.config.potato),
        renders: state
            .fleet
            .renders
            .view(&state.config.renders)
            .map(|mut v| {
                (v.frame_url, v.frame_url_v4) = renders_urls(state, &v.host);
                v
            }),
        starts: starts_view(state),
    }
}

/// The hosts that serve the Starts board, in the order a page tries them: the hosts that run
/// only the demo, then the wall's GPU hosts. A Starts-only host with one of its two names
/// missing goes last, so a fault in one family leaves every viewer on a GPU host.
pub(crate) fn starts_view(state: &State) -> Option<StartsView> {
    let f = &state.fleet;
    let listed = |h: &Host, kind| {
        let (url, v4_url) = host_starts_urls(state, h);
        let serves = !h.draining && (url.is_some() || v4_url.is_some());
        serves.then(|| StartsHostView {
            host: h.name.clone(),
            key: crate::minecraft::host_key(&h.name),
            kind,
            url,
            v4_url,
            rate: h.starts_rate,
        })
    };
    // Without published names a host has only the URL it reported.
    let whole = |h: &StartsHostView| {
        !state.config.names_published || (h.url.is_some() && h.v4_url.is_some())
    };
    let (mut hosts, one_family): (Vec<_>, Vec<_>) = f
        .starts_hosts
        .values()
        .filter_map(|h| listed(h, StartsHostKind::Starts))
        .partition(whole);
    hosts.extend(
        f.hosts
            .values()
            .filter_map(|h| listed(h, StartsHostKind::Gpu)),
    );
    hosts.extend(one_family);
    let first = hosts.first()?;
    Some(StartsView {
        host: Some(first.host.clone()),
        url: first.url.clone(),
        v4_url: first.v4_url.clone(),
        hosts,
    })
}

/// Each phone's place in the phones' image, by phone number, and the image's aspect.
pub fn phone_places(state: &State) -> (BTreeMap<u32, (usize, Rect)>, f64) {
    let (rects, aspect) = crate::phone::layout(state.fleet.phones.len(), state.config.phone_aspect);
    let places = state
        .fleet
        .phones
        .keys()
        .zip(rects)
        .enumerate()
        .map(|(i, (n, r))| (*n, (i, r)))
        .collect();
    (places, aspect)
}

fn phones_view(state: &State) -> PhonesView {
    let f = &state.fleet;
    let (places, image_aspect) = phone_places(state);
    let tiles = places
        .iter()
        .map(|(n, (i, rect))| {
            let s = &f.phones[n];
            let mut t = tile(
                state,
                format!("phone:{}", i + 1),
                Half::Fcvm,
                *rect,
                Some(s),
            );
            t.borrowed = s
                .phone
                .as_ref()
                .and_then(|p| p.claim.as_ref())
                .map(|c| BorrowedView {
                    session: c.session.clone(),
                    viewer: c.viewer.clone(),
                    since: c.claimed_at,
                    until: c.expires_at,
                });
            t.actions = Some(
                crate::apply::phone_offers(f, *n)
                    .iter()
                    .map(|a| a.as_str())
                    .collect(),
            );
            t.front = Some(
                s.phone
                    .as_ref()
                    .map_or(crate::phone::Front::App, |p| p.front(s.generation))
                    .as_str(),
            );
            t
        })
        .collect();
    let lent: Vec<u64> = f
        .phones
        .values()
        .filter_map(|s| s.phone.as_ref()?.claim.as_ref())
        .map(|c| c.expires_at)
        .collect();
    PhonesView {
        image_aspect,
        tiles,
        borrow: BorrowView {
            cap: state.config.phone_lend_cap(f.phones.len()),
            lent: lent.len(),
            next_return_at: lent.iter().copied().min(),
        },
        claim_secs: state.config.phone_claim_secs,
        zoomed_out: f.phones_zoom.out,
        zoom_at: f.phones_zoom.at,
    }
}

/// Each sandbox's place in the sandboxes' image, by sandbox number, and the image's aspect.
pub fn windows_places(state: &State) -> (BTreeMap<u32, (usize, Rect)>, f64) {
    let (rects, aspect) = crate::windows::layout(state.fleet.windows.len());
    let places = state
        .fleet
        .windows
        .keys()
        .zip(rects)
        .enumerate()
        .map(|(i, (n, r))| (*n, (i, r)))
        .collect();
    (places, aspect)
}

fn windows_view(state: &State) -> Option<WindowsView> {
    let f = &state.fleet;
    if f.windows.is_empty() {
        return None;
    }
    let (places, image_aspect) = windows_places(state);
    let tiles = places
        .iter()
        .map(|(n, (i, rect))| {
            let s = &f.windows[n];
            let mut t = tile(state, format!("win:{}", i + 1), Half::Fcvm, *rect, Some(s));
            t.borrowed = s
                .windows
                .as_ref()
                .and_then(|w| w.claim.as_ref())
                .map(|c| BorrowedView {
                    session: c.session.clone(),
                    viewer: c.viewer.clone(),
                    since: c.claimed_at,
                    until: c.expires_at,
                });
            t.actions = Some(
                crate::apply::windows_offers(f, *n)
                    .iter()
                    .map(|a| a.as_str())
                    .collect(),
            );
            t
        })
        .collect();
    let lent: Vec<u64> = f
        .windows
        .values()
        .filter_map(|s| s.windows.as_ref()?.claim.as_ref())
        .map(|c| c.expires_at)
        .collect();
    let image = f
        .hosts
        .values()
        .filter(|h| {
            f.windows
                .values()
                .any(|s| s.host.as_deref() == Some(h.name.as_str()))
        })
        .find_map(|h| h.windows_image.clone());
    Some(WindowsView {
        label: crate::windows::LABEL,
        image_aspect,
        tiles,
        borrow: BorrowView {
            cap: state.config.windows_lend_cap(f.windows.len()),
            lent: lent.len(),
            next_return_at: lent.iter().copied().min(),
        },
        claim_secs: state.config.windows_claim_secs,
        image,
        last_reset_all: f.last_reset_all.clone(),
    })
}

/// Each server's place in the servers' image, by server number, and the image's aspect.
pub fn minecraft_places(state: &State) -> (BTreeMap<u32, (usize, Rect)>, f64) {
    let (rects, aspect) = crate::minecraft::layout(state.fleet.minecraft.len());
    let places = state
        .fleet
        .minecraft
        .keys()
        .zip(rects)
        .enumerate()
        .map(|(i, (n, r))| (*n, (i, r)))
        .collect();
    (places, aspect)
}

fn minecraft_view(state: &State) -> Option<MinecraftView> {
    let f = &state.fleet;
    if f.minecraft.is_empty() {
        return None;
    }
    let (places, mut image_aspect) = minecraft_places(state);
    let listed = crate::minecraft::TILES_LISTED;
    // A fleet of more servers than a page lists: the first `listed` and every lent one are
    // tiles, in an image of their own; every server is named in `field`.
    let many = f.minecraft.len() > listed;
    let shown: Vec<(&u32, &(usize, Rect))> = places
        .iter()
        .filter(|(n, (i, _))| {
            !many
                || *i < listed
                || f.minecraft[*n]
                    .minecraft
                    .as_ref()
                    .is_some_and(|m| m.claim.is_some())
        })
        .collect();
    let own = many.then(|| crate::minecraft::layout(shown.len()));
    if let Some((_, aspect)) = &own {
        image_aspect = *aspect;
    }
    let tiles = shown
        .iter()
        .enumerate()
        .map(|(k, (n, (i, rect)))| {
            let s = &f.minecraft[*n];
            let rect = own.as_ref().map_or(*rect, |(rects, _)| rects[k]);
            let mut t = tile(state, format!("mc:{}", i + 1), Half::Fcvm, rect, Some(s));
            let m = s.minecraft.as_ref();
            t.borrowed = m.and_then(|m| m.claim.as_ref()).map(|c| BorrowedView {
                session: c.session.clone(),
                viewer: c.viewer.clone(),
                since: c.claimed_at,
                until: c.expires_at,
            });
            MinecraftTileView {
                join: t.frame_url.as_deref().and_then(crate::minecraft::join_host),
                forked_from: m
                    .and_then(|m| m.forked_from.as_ref())
                    .filter(|k| k.generation == s.generation)
                    .map(|k| k.slot.clone()),
                tile: t,
            }
        })
        .collect();
    let field = many.then(|| {
        let mut by_host: BTreeMap<&str, Vec<(u32, u32)>> = BTreeMap::new();
        for (n, s) in &f.minecraft {
            if let (Some(host), Some(m)) = (s.host.as_deref(), s.minecraft.as_ref()) {
                by_host.entry(host).or_default().push((m.index, *n));
            }
        }
        let hosts = by_host
            .into_iter()
            .map(|(host, mut servers)| {
                servers.sort_unstable();
                let urls: Vec<(Option<String>, Option<String>)> = servers
                    .iter()
                    .map(|(_, n)| frame_urls(state, &f.minecraft[n]))
                    .collect();
                let v4: Vec<Option<String>> = urls.iter().map(|u| u.1.clone()).collect();
                MinecraftFieldHost {
                    key: crate::minecraft::host_key(host),
                    servers: servers.iter().map(|(_, n)| *n).collect(),
                    frames: crate::minecraft::squeeze(
                        &urls.iter().map(|u| u.0.clone()).collect::<Vec<_>>(),
                    ),
                    frames_v4: v4
                        .iter()
                        .any(Option::is_some)
                        .then(|| crate::minecraft::squeeze(&v4)),
                }
            })
            .collect();
        MinecraftField {
            servers: f.minecraft.len(),
            hosts,
        }
    });
    let lent: Vec<u64> = f
        .minecraft
        .values()
        .filter_map(|s| s.minecraft.as_ref()?.claim.as_ref())
        .map(|c| c.expires_at)
        .collect();
    let server = f
        .hosts
        .values()
        .filter(|h| {
            f.minecraft
                .values()
                .any(|s| s.host.as_deref() == Some(h.name.as_str()))
        })
        .find_map(|h| h.minecraft_server.clone());
    Some(MinecraftView {
        server,
        image_aspect,
        claim_secs: state.config.minecraft_claim_secs,
        borrow: BorrowView {
            cap: state.config.minecraft_lend_cap(f.minecraft.len()),
            lent: lent.len(),
            next_return_at: lent.iter().copied().min(),
        },
        last_reset_all: f.last_minecraft_reset_all.clone(),
        last_fork: f.last_minecraft_fork.clone(),
        tiles,
        field,
    })
}

fn score<'a>(halves: impl DoubleEndedIterator<Item = (u64, &'a HalfRace)>) -> Option<HalfScore> {
    let done: Vec<(u64, &HalfRace)> = halves.filter(|(_, h)| h.time_ms.is_some()).collect();
    let (last_id, last) = *done.last()?;
    let mut times: Vec<u64> = done
        .iter()
        .rev()
        .take(crate::apply::SCOREBOARD_RACES)
        .map(|(_, h)| h.time_ms.unwrap())
        .collect();
    times.sort_unstable();
    let median = if times.len() % 2 == 1 {
        times[times.len() / 2]
    } else {
        (times[times.len() / 2 - 1] + times[times.len() / 2]) / 2
    };
    Some(HalfScore {
        median_ms: median,
        last_ms: last.time_ms.unwrap(),
        races: times.len(),
        measured_on: last.tiles.len(),
        last_capacity_wait_ms: last.capacity_wait_ms,
        last_race: last_id,
    })
}

fn power_view(p: &Power, c: &crate::state::Config) -> PowerView {
    PowerView {
        last_arrival_at: p.last_arrival_at,
        sleep_without_arrival_at: no_arrival_deadline(p, c),
        state: p.state.clone(),
        idle_since: p.idle_since,
        asleep_since: p.asleep_since,
        woke_at: p.woke_at,
        hosts: p
            .hosts
            .iter()
            .map(|(id, w)| HostWakeView {
                host: id.clone(),
                phases: [
                    ("instance_pending", w.pending_at),
                    ("booted", w.booted_at),
                    ("store_ready", w.store_ready_at),
                    ("agent_connected", w.agent_at),
                    ("tiles_rendering", w.rendering_at),
                ]
                .into_iter()
                .filter_map(|(phase, at)| {
                    Some(WakePhase {
                        phase: phase.into(),
                        at: at?,
                    })
                })
                .collect(),
            })
            .collect(),
        last_wake: p.wakes.back().cloned(),
        wakes: p.wakes.iter().cloned().collect(),
        reason: p.reason.clone(),
    }
}

fn spend_view(s: &crate::spend::Spend, c: &crate::state::Config) -> Option<SpendView> {
    let ceiling = s.ceiling(c.daily_spend_usd, s.day)?;
    let cents = |x: f64| (x * 100.0).round() / 100.0;
    let day_start = s.day * crate::spend::DAY_MS;
    Some(SpendView {
        usd_today: cents(s.usd),
        ceiling_usd: ceiling,
        usd_per_hour: cents(s.usd_per_hour),
        instances: s.instances,
        at: (s.at != 0).then_some(s.at),
        day_start,
        resets_at: day_start + crate::spend::DAY_MS,
        reason: s.tripped.then(|| crate::spend::BUDGET.to_string()),
        by_backing: s
            .by_backing
            .iter()
            .map(|(k, b)| {
                (
                    k.clone(),
                    BackingSpendView {
                        usd_today: cents(b.usd),
                        usd_per_hour: cents(b.usd_per_hour),
                    },
                )
            })
            .collect(),
    })
}

/// When the fleet sleeps without a new viewer: the last arrival plus
/// `sleep_without_new_viewer_secs`, with power management and the limit on.
pub fn no_arrival_deadline(p: &Power, c: &crate::state::Config) -> Option<u64> {
    if !c.power_managed || c.sleep_without_new_viewer_secs == 0 {
        return None;
    }
    p.last_arrival_at
        .map(|t| t + c.sleep_without_new_viewer_secs * 1000)
}

/// Whether an active page wakes a sleeping fleet at `at`: the limit without a new viewer
/// has at least `min_wake_remaining_secs` left (the whole limit, when the limit is shorter
/// than that), or there is no limit. A wake with less left would launch hosts that the limit
/// terminates minutes later, under the viewer they were launched for. An arrival sets the
/// limit's start to `at` first, so it always wakes.
pub fn page_wakes(p: &Power, c: &crate::state::Config, at: u64) -> bool {
    let Some(deadline) = no_arrival_deadline(p, c) else {
        return true;
    };
    let min = c
        .min_wake_remaining_secs
        .min(c.sleep_without_new_viewer_secs)
        * 1000;
    at < deadline && deadline - at >= min
}

fn relaunch_all(r: &Race) -> RelaunchAllView {
    let pending = |h: &HalfRace| {
        h.tiles
            .values()
            .filter(|t| t.first_frame_at.is_none())
            .count()
    };
    let waiting_since = |h: &HalfRace| {
        h.tiles
            .values()
            .filter(|t| t.first_frame_at.is_none())
            .filter_map(|t| t.waiting_since)
            .min()
    };
    let capacity_wait = |h: &HalfRace| {
        h.tiles
            .values()
            .map(|t| t.capacity_wait_ms)
            .max()
            .unwrap_or(0)
    };
    RelaunchAllView {
        race: r.id,
        started_at: r.started_at,
        by: r.by.clone(),
        // A half with no GPUs has nothing to restart: it is done when the race starts.
        fcvm_done_at: r
            .fcvm
            .done_at
            .or(r.fcvm.tiles.is_empty().then_some(r.started_at)),
        ec2_done_at: r
            .ec2
            .done_at
            .or(r.ec2.tiles.is_empty().then_some(r.started_at)),
        fcvm_pending: pending(&r.fcvm),
        ec2_pending: pending(&r.ec2),
        fcvm_gpus: r.fcvm.tiles.len(),
        ec2_gpus: r.ec2.tiles.len(),
        fcvm_ms: r.fcvm.time_ms,
        ec2_ms: r.ec2.time_ms,
        ec2_capacity_wait_ms: capacity_wait(&r.ec2),
        ec2_waiting_since: waiting_since(&r.ec2),
        lambda: (!r.lambda.tiles.is_empty()).then(|| LambdaRaceView {
            lambda_done_at: r.lambda.done_at,
            lambda_pending: pending(&r.lambda),
            lambda_gpus: r.lambda.tiles.len(),
            lambda_ms: r.lambda.time_ms,
            lambda_capacity_wait_ms: capacity_wait(&r.lambda),
            lambda_waiting_since: waiting_since(&r.lambda),
        }),
    }
}

/// Scene seconds as Unix milliseconds.
fn unix_ms(epoch_unix_ms: u64, t: f64) -> u64 {
    (epoch_unix_ms as f64 + t * 1000.0).round().max(0.0) as u64
}

fn nudges(d: &crate::director::Director, epoch_unix_ms: u64) -> NudgesView {
    let vps = crate::director::viewpoints();
    let tally = d.tally();
    NudgesView {
        targets: d
            .offer
            .iter()
            .map(|i| NudgeTarget {
                id: vps[*i].name.to_string(),
                label: vps[*i].label.to_string(),
                votes: tally.get(vps[*i].name).copied().unwrap_or(0),
                arrive_at: unix_ms(epoch_unix_ms, d.arrive_offered_at(*i)),
            })
            .collect(),
        holding: (!d.flying).then(|| vps[d.current].name.to_string()),
        holding_label: (!d.flying).then(|| vps[d.current].label.to_string()),
        next_hold_at: (!d.flying).then(|| unix_ms(epoch_unix_ms, d.hold_until())),
        next: d.next.map(|n| vps[n].name.to_string()),
        next_label: d.next.map(|n| vps[n].label.to_string()),
        arrive_next_at: d.arrive_next_at().map(|t| unix_ms(epoch_unix_ms, t)),
        leading: vps[d.leading().0].name.to_string(),
        opened_at: unix_ms(epoch_unix_ms, d.vote_opened_t),
        closes_at: unix_ms(epoch_unix_ms, d.vote_closes_at()),
    }
}

fn borrow(state: &State) -> BorrowView {
    let lent: Vec<&Claim> = state
        .fleet
        .slots
        .values()
        .filter_map(|s| s.claim.as_ref())
        .filter(|c| c.borrowed.is_some())
        .collect();
    BorrowView {
        cap: state.config.borrow_cap(state.fleet.n),
        lent: lent.len(),
        next_return_at: lent.iter().map(|c| c.expires_at).min(),
    }
}

fn failures(state: &State) -> Vec<FailureView> {
    let f = &state.fleet;
    let mut out: Vec<FailureView> = f
        .reclaimed
        .iter()
        .map(|(h, (since, _))| FailureView::HostReclaimed {
            host: h.clone(),
            since: *since,
            retiling: true,
        })
        .collect();
    out.extend(
        f.degraded
            .iter()
            .map(|(c, (r, since))| FailureView::CoordinatorDegraded {
                component: c.clone(),
                reason: hide_account_ids(r),
                since: *since,
            }),
    );
    // A quarantined GPU is listed while its host is connected. The entry outlives a host
    // that is gone (an agent can reconnect from a running instance, and nothing here can
    // tell a terminated instance from a disconnected one), but a viewer is not shown a GPU
    // of an instance that is no longer in the fleet.
    out.extend(
        f.quarantined
            .values()
            .filter(|q| f.hosts.contains_key(&q.host))
            .map(|q| FailureView::GpuQuarantined {
                host: q.host.clone(),
                sbdf: q.sbdf.clone(),
                error: hide_account_ids(&q.error),
                since: q.since,
            }),
    );
    let replacing = f.replacing.iter().flat_map(|(host, r)| {
        let (step, surplus) = match &r.step {
            ReplaceStep::Waiting => ("waiting", None),
            ReplaceStep::Draining => ("draining", None),
            ReplaceStep::Late => ("late", None),
            ReplaceStep::Kept { surplus } => ("kept", Some((r, surplus, "surplus"))),
        };
        std::iter::once((r, host, step)).chain(surplus)
    });
    out.extend(
        replacing
            .filter(|(_, host, _)| f.hosts.contains_key(*host))
            .map(|(r, host, step)| FailureView::HostReplacing {
                host: host.clone(),
                sbdf: r.sbdf.clone(),
                since: r.since,
                step,
            }),
    );
    out
}

/// Each host's complete assignment.
pub fn host_assignments(state: &State) -> BTreeMap<String, Vec<AssignSlot>> {
    let mut out: BTreeMap<String, Vec<AssignSlot>> = state
        .fleet
        .hosts
        .keys()
        .map(|h| (h.clone(), Vec::new()))
        .collect();
    for s in state.fleet.slots.values() {
        let (Some(host), Some(gpu)) = (&s.host, &s.gpu) else {
            continue;
        };
        // A quarantined GPU runs nothing: its slot leaves the assignment.
        if crate::apply::is_quarantined(&state.fleet, s) {
            continue;
        }
        if let Some(list) = out.get_mut(host) {
            list.push(AssignSlot {
                id: s.id.clone(),
                sbdf: gpu.sbdf.clone(),
                generation: s.generation,
                // A claimed GPU draws the whole image for its viewer, so it is not part of
                // its host's band (the aggregator draws the tile black).
                rect: if s.claim.is_some() { None } else { s.rect },
                private_camera: s.claim.as_ref().map(|c| c.camera.clone()),
                layout_generation: state.fleet.layout.generation,
                rect_from_frame: state.fleet.layout.from_frame,
                previous_rect: moved_from(state, s),
                standby: in_standby(state, s),
                warm: is_warming(state, s),
                phone: None,
                windows: None,
                minecraft: None,
            });
        }
    }
    // The phones: each draws its rectangle of the phones' image, and carries out the
    // actions of its current launch.
    let (places, image_aspect) = phone_places(state);
    for (n, s) in &state.fleet.phones {
        let (Some(host), Some(gpu)) = (&s.host, &s.gpu) else {
            continue;
        };
        if crate::apply::is_quarantined(&state.fleet, s) {
            continue;
        }
        if let Some(list) = out.get_mut(host) {
            list.push(AssignSlot {
                id: s.id.clone(),
                sbdf: gpu.sbdf.clone(),
                generation: s.generation,
                rect: places.get(n).map(|(_, r)| *r),
                private_camera: None,
                layout_generation: 0,
                rect_from_frame: 0,
                previous_rect: None,
                standby: false,
                warm: false,
                phone: Some(AssignPhone {
                    image_aspect,
                    chrome: state.fleet.phones_zoom.keys.clone(),
                    mirror_viewer: s
                        .phone
                        .as_ref()
                        .and_then(|p| p.claim.as_ref())
                        .map(|c| c.viewer.clone()),
                    actions: s
                        .phone
                        .as_ref()
                        .map(|p| {
                            // only what the host lists now: an agent skips the whole line
                            // that names an action it does not know
                            let offers = crate::apply::phone_offers(&state.fleet, *n);
                            p.actions
                                .iter()
                                .filter(|a| {
                                    a.generation == s.generation && offers.contains(&a.action)
                                })
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default(),
                }),
                windows: None,
                minecraft: None,
            });
        }
    }
    // The sandboxes: each carries out the actions of its current launch.
    for (n, s) in &state.fleet.windows {
        let (Some(host), Some(w)) = (&s.host, &s.windows) else {
            continue;
        };
        if let Some(list) = out.get_mut(host) {
            let offers = crate::apply::windows_offers(&state.fleet, *n);
            list.push(AssignSlot {
                id: s.id.clone(),
                sbdf: String::new(),
                generation: s.generation,
                rect: None,
                private_camera: None,
                layout_generation: 0,
                rect_from_frame: 0,
                previous_rect: None,
                standby: false,
                warm: false,
                phone: None,
                windows: Some(AssignWindows {
                    index: w.index,
                    clicked_at: s
                        .last_relaunch
                        .as_ref()
                        .filter(|r| r.generation == s.generation)
                        .map(|r| r.clicked_at),
                    actions: w
                        .actions
                        .iter()
                        .filter(|a| a.generation == s.generation && offers.contains(&a.action))
                        .cloned()
                        .collect(),
                }),
                minecraft: None,
            });
        }
    }
    // The servers: a fork's source while the fork is pending, and the borrower as driver.
    for s in state.fleet.minecraft.values() {
        let (Some(host), Some(m)) = (&s.host, &s.minecraft) else {
            continue;
        };
        if let Some(list) = out.get_mut(host) {
            list.push(AssignSlot {
                id: s.id.clone(),
                sbdf: String::new(),
                generation: s.generation,
                rect: None,
                private_camera: None,
                layout_generation: 0,
                rect_from_frame: 0,
                previous_rect: None,
                standby: false,
                warm: false,
                phone: None,
                windows: None,
                minecraft: Some(AssignMinecraft {
                    index: m.index,
                    clicked_at: s
                        .last_relaunch
                        .as_ref()
                        .filter(|r| r.generation == s.generation)
                        .map(|r| r.clicked_at),
                    fork: m
                        .fork
                        .as_ref()
                        .filter(|k| k.generation == s.generation)
                        .map(|k| ForkFrom {
                            slot: k.slot.clone(),
                            index: k.index,
                        }),
                    driver: m.claim.as_ref().map(|c| c.viewer.clone()),
                    driver_until: m.claim.as_ref().map(|c| c.expires_at),
                }),
            });
        }
    }
    out
}

/// Each host's region (its aggregator's rectangle), when any of its slots is placed.
pub fn host_regions(state: &State) -> BTreeMap<String, Option<Rect>> {
    state
        .fleet
        .hosts
        .iter()
        .map(|(n, h)| (n.clone(), h.region))
        .collect()
}

/// The EC2 tiles the driver must run.
pub fn ec2_assignment(state: &State) -> Vec<AssignSlot> {
    remote_assignment(state, &state.fleet.ec2)
}

/// The Lambda tiles the driver must run: one function per tile, its generation the version
/// to publish. Empty while the fleet sleeps (or the day's budget is spent), so the driver
/// deletes every function then.
pub fn lambda_assignment(state: &State) -> Vec<AssignSlot> {
    remote_assignment(state, &state.fleet.lambda)
}

fn remote_assignment(state: &State, tiles: &BTreeMap<u32, Slot>) -> Vec<AssignSlot> {
    tiles
        .values()
        .map(|s| AssignSlot {
            id: s.id.clone(),
            sbdf: String::new(),
            generation: s.generation,
            rect: s.rect,
            private_camera: None,
            layout_generation: state.fleet.layout.generation,
            rect_from_frame: state.fleet.layout.from_frame,
            previous_rect: moved_from(state, s),
            standby: false,
            warm: false,
            phone: None,
            windows: None,
            minecraft: None,
        })
        .collect()
}

pub fn shared_scene(state: &State) -> SharedScene {
    SharedScene::new(&state.fleet.scene, state.config.image_aspect)
}

/// A host aggregator's frame URLs (IPv6, IPv4). With published names, those of the
/// addresses it reports now, once published; otherwise the URL it reported, with no IPv4 one.
pub fn host_aggregate_urls(state: &State, h: &Host) -> (Option<String>, Option<String>) {
    if !state.config.names_published {
        return (h.aggregate_url.clone(), None);
    }
    match &h.aggregate_published {
        Some(p)
            if p.names(
                h.aggregate_ipv6.as_deref(),
                h.aggregate_ipv4.as_deref(),
                h.aggregate_v4_port,
            ) =>
        {
            (p.frame_url.clone(), p.frame_url_v4.clone())
        }
        _ => (None, None),
    }
}

/// A host's Starts split-flap stream URLs (IPv6, IPv4). With published names, those of the
/// addresses it reports now, once published; otherwise the URL it reported, with no IPv4 one.
pub fn host_starts_urls(state: &State, h: &Host) -> (Option<String>, Option<String>) {
    if !state.config.names_published {
        return (h.starts_url.clone(), None);
    }
    match &h.starts_published {
        Some(p)
            if p.names(
                h.starts_ipv6.as_deref(),
                h.starts_ipv4.as_deref(),
                h.starts_v4_port,
            ) =>
        {
            (p.frame_url.clone(), p.frame_url_v4.clone())
        }
        _ => (None, None),
    }
}

/// Pages mode's host's frame URLs (IPv6, IPv4), as for a host aggregator: with published
/// names, those of the addresses its hello gave, once published; otherwise the URLs of its
/// last report. None while its last report says the frame socket is not serving.
pub fn renders_urls(state: &State, host: &str) -> (Option<String>, Option<String>) {
    let Some(h) = state.fleet.renders.hosts.get(host) else {
        return (None, None);
    };
    // A frame socket that is not serving is named nowhere.
    if !h.serving() {
        return (None, None);
    }
    if !state.config.names_published {
        let r = h.report.as_ref();
        return (
            r.and_then(|r| r.frame_url.clone()),
            r.and_then(|r| r.frame_url_v4.clone()),
        );
    }
    match &h.published {
        Some(p)
            if p.names(
                h.hello.ipv6.as_deref(),
                h.hello.ipv4.as_deref(),
                h.hello.v4_port,
            ) =>
        {
            (p.frame_url.clone(), p.frame_url_v4.clone())
        }
        _ => (None, None),
    }
}

/// The EC2 half's aggregator's frame URLs (IPv6, IPv4), as for a host aggregator: with
/// published names, those of the coordinator's addresses once published; otherwise
/// `--ec2-aggregate-url`, with no IPv4 one.
pub fn ec2_aggregate_urls(state: &State) -> (Option<String>, Option<String>) {
    let c = &state.config;
    if !c.names_published {
        return (c.ec2_aggregate_url.clone(), None);
    }
    match &state.fleet.ec2_aggregate_published {
        Some(p)
            if p.names(
                c.ec2_aggregate_ipv6.as_deref(),
                c.ec2_aggregate_ipv4.as_deref(),
                None,
            ) =>
        {
            (p.frame_url.clone(), p.frame_url_v4.clone())
        }
        _ => (None, None),
    }
}

/// A tile's frame URLs (IPv6, IPv4). With published names, those of the launch the slot is
/// on, once published; otherwise the URL its agent reported, with no IPv4 one.
pub fn frame_urls(state: &State, s: &Slot) -> (Option<String>, Option<String>) {
    if !state.config.names_published {
        return (s.observed.frame_url.clone(), None);
    }
    let o = &s.observed;
    match &s.published {
        // The names of exactly what the slot runs now: a new address or port at the same
        // generation waits for its own names.
        Some(p)
            if p.generation == o.generation
                && p.names(o.ipv6.as_deref(), o.ipv4.as_deref(), o.v4_port) =>
        {
            (p.frame_url.clone(), p.frame_url_v4.clone())
        }
        _ => (None, None),
    }
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}
