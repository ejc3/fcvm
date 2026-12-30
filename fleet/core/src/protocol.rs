//! Wire types: browser <-> coordinator (WebSocket `/live`), agent <-> coordinator
//! (newline-delimited JSON), and the body the agent posts to each renderer's `/scene`.
//! `fleet/PROTOCOL.md` documents them.

use crate::scene::{Keyframe, Light, Scene, TimeOfDayKey, WeatherKey, Word};
use crate::state::{Gpu, TextCheck};
use crate::tiling::Rect;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// Browser <-> coordinator
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    Intent {
        id: String,
        name: String,
        #[serde(default)]
        args: serde_json::Value,
    },
    Ping {
        client_unix_ms: f64,
    },
    /// A Cloudflare Turnstile token, before the connection's first intent.
    Verify {
        token: String,
    },
    /// Whether the page is visible; a hidden page is not an active viewer. `minecraft`: the
    /// page shows Minecraft mode and takes the servers' status rows (`minecraft_status`), which
    /// no other page is sent. `starts`: the page shows Starts mode.
    Visibility {
        visible: bool,
        #[serde(default)]
        minecraft: bool,
        #[serde(default)]
        starts: bool,
    },
    /// The seat ticket a page kept from an earlier connection, as its first message (a URL
    /// would carry it into proxy and access logs). Later ones are ignored. `returning`: the
    /// page connected before (a reconnect, also of a page with no ticket), so the connection
    /// is not an arrival; a ticket says the same.
    Seat {
        #[serde(default)]
        ticket: Option<String>,
        #[serde(default)]
        returning: bool,
        /// A random id kept in the browser's own storage, the same in all its tabs: a seat moves
        /// between two tabs only when it is the same (`take_seat`).
        #[serde(default)]
        browser: Option<String>,
        /// The page has no broadcast to show instead of the direct streams, so it is seated as
        /// soon as there is room.
        #[serde(default)]
        waits: bool,
        /// The page takes a [`ServerMsg::Patch`] in place of every snapshot after the first.
        #[serde(default)]
        patches: bool,
    },
    /// The viewer asked for the live video in this tab: a free seat, or the one another tab of
    /// the same browser holds, which loses it.
    TakeSeat {},
    /// The page's broadcast player needs a playback token it has not used: a playback token is
    /// single use, so a player that loads again (after an error, or a switch back to the
    /// broadcast) asks for a fresh `admission`.
    Playback {},
}

/// One step of a path into the state: an array's index or an object's key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PathPart {
    Index(usize),
    Key(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Snapshot {
        version: u64,
        state: serde_json::Value,
    },
    /// To a page whose `seat` said `patches`, in place of a snapshot: the values that changed
    /// after version `since`, which is the one the page holds, each with its path in the state.
    /// Every path is there already, and a value replaces the one at its path.
    Patch {
        version: u64,
        since: u64,
        set: Vec<(Vec<PathPart>, serde_json::Value)>,
    },
    Receipt {
        id: String,
        outcome: crate::state::Outcome,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        version: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        check: Option<TextCheck>,
    },
    Clock {
        server_unix_ms: u64,
        client_unix_ms: f64,
    },
    /// First message on every connection: this viewer's id, as `actions[].viewer` names it,
    /// and the Turnstile site key when intents need a `verify` first (null otherwise).
    Hello {
        viewer: String,
        turnstile: Option<String>,
    },
    /// The answer to `verify`.
    Verified { ok: bool, reason: Option<String> },
    /// Minecraft mode, to a page whose `visibility` said `minecraft`: one host's servers as
    /// its agent last read them. `host` is the key the snapshot's `minecraft.field` lists the
    /// host under; a row belongs to the server at the same place in that host's `servers`.
    /// `received_at` is the coordinator's clock (unix ms) when the report reached it: the
    /// rows' age is the coordinator's time now less this, and past
    /// [`crate::minecraft::STATUS_EXPIRE_MS`] they say nothing of the servers.
    MinecraftStatus {
        host: String,
        received_at: u64,
        #[serde(flatten)]
        status: crate::minecraft::MinecraftStatus,
    },
    /// The hosts the fleet runs on and how busy they are, to a visible page, at most every
    /// [`crate::machine::REPORT_EVERY_MS`] ([`crate::machine`]). It is no part of a
    /// snapshot. `at` is the coordinator's clock (unix ms) when it was made.
    Machines {
        at: u64,
        hosts: Vec<crate::machine::MachineHost>,
    },
    /// The viewer's own GPU, to the claiming connection only, whenever it changes and once
    /// more when it ends.
    Claim { claim: ClaimMsg },
    /// A message the coordinator could not read; nothing was applied.
    Error { reason: String },
    /// How this connection receives the image (docs/fleet/ARCHITECTURE.md, "Broadcast
    /// mode"): after the hello, again with fresh tokens before they expire, and to a late
    /// viewer whenever a seat frees or fills.
    Admission(Admission),
    /// To a hidden page whose seat another tab of its browser now holds: close the direct
    /// streams now rather than once it has been hidden for long.
    Pause {},
}

/// A connection's admission: a seat (direct streams, and the broadcast if the viewer
/// switches to it) or the broadcast alone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Admission {
    /// The seat ticket, to present again in the first message after a reconnect; null for a
    /// late viewer.
    pub seat: Option<String>,
    /// The broadcast is forced on: this connection holds no seat.
    pub locked: bool,
    /// Why it is locked, for the page to show beside the disabled toggle.
    pub reason: Option<String>,
    /// The direct token every frame URL carries as `admit=`; null for a late viewer.
    pub direct: Option<Token>,
    /// The broadcast's playback URL (with its token); null when the fleet runs no broadcast.
    pub broadcast: Option<Token>,
    /// For a late viewer: a new connection would get a seat now (the page offers a reload).
    pub seat_free: bool,
    /// For a late viewer: another tab of the same browser holds a seat, which `take_seat` moves
    /// here (the page offers a button).
    #[serde(default)]
    pub movable: bool,
    /// Seats in all; null when every viewer is seated.
    pub capacity: Option<usize>,
    /// The connection must pass Turnstile (`verify`) before it is seated: until then it has no
    /// seat and no direct token, and watches the broadcast when there is one.
    #[serde(default)]
    pub verify: bool,
}

/// A credential and when it stops working (unix ms).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Token {
    /// The token itself, or for the broadcast the playback URL that carries it.
    pub value: String,
    pub expires_at: u64,
}

/// A viewer's own GPU as its viewer sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaimMsg {
    /// The session (`claim-3`), what `release_gpu` names as `claim`.
    pub id: String,
    /// The wall tile whose GPU it borrowed (`fcvm:3`); null for a standby GPU.
    pub tile: Option<String>,
    /// `restoring` until the private VM's first frame, `running`, then `ended`.
    pub phase: String,
    /// The private renderer's frame WebSocket over IPv6 and over IPv4, once it runs (with
    /// published names, once the launch's names answer, as for a tile).
    pub frame_url: Option<String>,
    #[serde(default)]
    pub frame_url_v4: Option<String>,
    /// The session token for this viewer alone.
    pub token: String,
    pub clicked_at: u64,
    pub first_frame_at: Option<u64>,
    pub expires_at: u64,
    /// The GPU's name.
    pub gpu: Option<String>,
    /// The agent's timings of the private VM's restore.
    pub phases: BTreeMap<String, u64>,
    pub camera: Vec<crate::scene::Keyframe>,
    /// The camera flies the autopilot's loop (`claim_autopilot`); false once the viewer
    /// paused it or took the camera.
    pub autopilot: bool,
    /// Why it ended: `expired` (its time ran out) or `released` (`release_gpu`, or the GPU
    /// left the fleet); null while it lasts.
    pub ended: Option<String>,
}

impl ServerMsg {
    pub fn receipt(r: &crate::state::Receipt) -> Self {
        ServerMsg::Receipt {
            id: r.id.clone(),
            outcome: r.outcome,
            reason: r.reason.clone(),
            version: r.version,
            check: r.check.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Agent <-> coordinator
// ---------------------------------------------------------------------------

/// What an agent reports about one slot.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SlotReport {
    pub id: String,
    pub phase: String,
    pub generation: u64,
    #[serde(default)]
    pub vm: Option<String>,
    #[serde(default)]
    pub frame_url: Option<String>,
    #[serde(default)]
    pub timings: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// With `failed`: when the agent tries again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_in_ms: Option<u64>,
    /// The slot's public addresses, for its DNS names (`slot-<n>`, `ec2-<n>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv6: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv4: Option<String>,
    /// The TCP port the renderer's TLS port is reached on at `ipv4` (a GPU host's public
    /// IPv4 address is shared by its slots, each forwarded on its own port); 443 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v4_port: Option<u16>,
    /// Where the slot runs, as a viewer may be told (`place_label`); never the instance id
    /// or an address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// Windows mode, with `running`: when the sandbox's desktop first showed (the bridge's
    /// `times_unix_ms.desktop`), Unix ms on the host's clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_at: Option<u64>,
    /// Minecraft mode, with `running`: when the server's bots received their first chunk
    /// after this launch, Unix ms on the host's clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_chunk_at: Option<u64>,
}

/// The public label of where a slot runs: `EC2 in <region>`. The one place the wording is
/// made, for fcvm hosts and EC2 tiles alike. None for text that is not an AWS region name
/// (lowercase letters, digits and dashes), so nothing else reaches a viewer through it.
pub fn place_label(region: &str) -> Option<String> {
    let ok = !region.is_empty()
        && region.len() <= 32
        && region.starts_with(|c: char| c.is_ascii_lowercase())
        && region
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    ok.then(|| format!("EC2 in {region}"))
}

/// A VM's CPU use, read on the host. The agent leaves `at` out; the coordinator
/// stamps its receipt time (Unix ms) when it stores the reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VmStats {
    /// CPU use as a percent of the VM's vCPUs, 0..100.
    pub cpu_pct: f64,
    pub vcpus: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthReport {
    pub id: String,
    pub fps: f64,
    #[serde(default)]
    pub gpu: serde_json::Value,
    /// The renderer's `budget_fit`, the scene time of its newest frame (`t`), and its
    /// slowest render over the last 2 s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_fit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t: Option<f64>,
    /// The slowest render over its last 2 s (`frames_2s.render_ms_max`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_ms_max: Option<f64>,
    /// The budget at which it draws every pixel at its drawn size (`budget_every_pixel`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_every_pixel: Option<f64>,
    /// The renderer process's `boot_id`, so a grant names the renderer it was given to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    /// Minecraft mode: the state of every server on the host, about once a second, in a report
    /// whose `id` is [`crate::minecraft::STATUS_ID`]. The coordinator passes it to the pages
    /// that asked and keeps none of it: it is not part of the fleet's state, so it moves no
    /// version and is never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minecraft: Option<crate::minecraft::MinecraftStatus>,
    /// The VM's CPU and memory, from the host. An agent that cannot read them sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_stats: Option<VmStats>,
    /// What the host is and how busy it is, in a report whose `id` is
    /// [`crate::machine::REPORT_ID`] ([`crate::machine`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<crate::machine::MachineReport>,
}

impl HealthReport {
    /// The report for a renderer's `/health` reply. A renderer that is not `ready` reports
    /// no fit, as budgetctl.py counts only ready tiles.
    pub fn from_renderer(id: &str, h: &serde_json::Value) -> HealthReport {
        let num = |v: Option<&serde_json::Value>| v.and_then(|f| f.as_f64());
        let ready = h.get("ready").and_then(|r| r.as_bool()) != Some(false);
        HealthReport {
            id: id.to_string(),
            fps: num(h.get("fps")).unwrap_or(0.0),
            gpu: h.get("gpu").cloned().unwrap_or(serde_json::Value::Null),
            budget_fit: num(h.get("budget_fit")).filter(|_| ready),
            t: num(h.get("t")),
            render_ms_max: num(h.get("frames_2s").and_then(|f| f.get("render_ms_max"))),
            budget_every_pixel: num(h.get("budget_every_pixel")).filter(|v| *v > 0.0),
            boot_id: boot_id(h),
            minecraft: None,
            machine: None,
            vm_stats: None,
        }
    }
}

/// The renderer's process id in a `/health` reply (`boot_id`, random per process), when it
/// reports one. A different one than the last read means the renderer restarted and has
/// lost its scene.
pub fn boot_id(health: &serde_json::Value) -> Option<String> {
    health
        .get("boot_id")
        .and_then(|b| b.as_str())
        .map(str::to_string)
}

/// Agent -> coordinator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMsg {
    Hello {
        host: String,
        arch: String,
        gpus: Vec<Gpu>,
        capacity: usize,
        /// When the host's store was ready (Unix ms), if the host marks it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store_ready_at: Option<u64>,
        /// When the host's boot reached each of its steps (Unix ms, the host's clock):
        /// `kernel_started_at`, `store_started_at`, `store_mounted_at`, `agent_started_at`.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        boot: BTreeMap<String, u64>,
        /// The GPUs the host runs phones on (phones mode), apart from `gpus`, the wall's.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        phones: Vec<Gpu>,
        /// The take-over actions the host's phones carry out (phones mode); a phone offers
        /// nothing else but `reboot_phone`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        phone_actions: Vec<String>,
        /// The most potato players the host runs (potato mode); 0 runs none.
        #[serde(default, skip_serializing_if = "is_zero")]
        potato_players: u32,
        /// The CPU allotment of the potato ring: the agent never has more machines not asleep
        /// than this. 0: none (an agent built before the allotment caps nothing).
        #[serde(default, skip_serializing_if = "is_zero")]
        potato_cpus: u32,
        /// Whether the ring's machines, and the fcvm commands that save and restore them, run
        /// in a cpuset of exactly `potato_cpus` host CPUs. False: the allotment only counts
        /// machines.
        #[serde(default, skip_serializing_if = "is_false")]
        potato_confined: bool,
        /// The Windows sandboxes the host runs (Windows mode); 0 runs none.
        #[serde(default, skip_serializing_if = "is_zero")]
        windows: u32,
        /// The take-over actions the host's sandboxes carry out (Windows mode); a sandbox
        /// offers nothing else but `reset`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        windows_actions: Vec<String>,
        /// The Minecraft servers the host runs (Minecraft mode); 0 runs none.
        #[serde(default, skip_serializing_if = "is_zero")]
        minecraft: u32,
        /// The servers' name and version, as the page's header shows it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minecraft_server: Option<String>,
        /// The pages the host renders and its CPUs a side (pages mode); none runs none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        renders: Option<crate::renders::RendersHost>,
        /// The host runs only the Starts demo (`AgentMsg::Starts` says where): it is no host
        /// of the wall and offers nothing of the wall's.
        #[serde(default, skip_serializing_if = "is_false")]
        starts_only: bool,
    },
    /// Windows mode: the host's Windows image, its age and the gold snapshot's state, sent
    /// after the hello and whenever any of it changes.
    WindowsImage(crate::windows::WindowsImage),
    /// Potato mode: something that happened to one of the host's players.
    Potato(crate::potato::PotatoEvent),
    /// Potato mode: how far the host is with the snapshot every player starts from. Sent only
    /// while the round's order asks for it (`snapshot_steps`): with the order, when a step
    /// starts, and when the snapshot is there. No player runs before that.
    PotatoSnapshot(crate::potato::SnapshotReport),
    /// Pages mode: the host's summary of both sides. A host sends it only after its first
    /// `renders` order: a coordinator built before the mode never sends one, and would close
    /// the connection on this message.
    Renders(crate::renders::RendersReport),
    Slot(SlotReport),
    Health(HealthReport),
    /// The host got a spot interruption notice (or is otherwise going away).
    Draining {
        reason: String,
    },
    /// The host's aggregator is serving the host's region at this frame WebSocket, and,
    /// when it serves browsers with TLS, at these public addresses: its own IPv6 address
    /// (port 443) and the host's IPv4 address on `v4_port`. The coordinator names them.
    Aggregate {
        frame_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ipv6: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ipv4: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        v4_port: Option<u16>,
    },
    /// The host's Starts split-flap demo is serving `/starts/v1` (and `/starts/audit`) at
    /// `stream_url`, and, when it serves browsers with TLS, at these public addresses: its
    /// own IPv6 address (port 443) and the host's IPv4 address on `v4_port` (relayed through
    /// the IPv4 SNI front on 443). The coordinator names them under `starts-<host>-<token>`.
    Starts {
        stream_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ipv6: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ipv4: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        v4_port: Option<u16>,
        /// The verified starts a second the demo is set to on this host (`--starts-rate`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rate: Option<u32>,
    },
    /// The host's Starts split-flap demo exited or failed to start; retract its published
    /// endpoint so viewers fail over to any other host serving Starts.
    StartsStopped,
    /// A GPU scrub finished (`ok`), or failed with `error`.
    Scrub {
        slot: String,
        sbdf: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The agent took a GPU out of rotation: its reset, scrub or attach failed. `report`
    /// names this report (random per quarantine), so a replay of it is told apart from a
    /// new failure of the same GPU. `gone`: the GPU left the PCIe link (its config space
    /// read all ones), so the fleet replaces the host; an agent built before the field
    /// never says it.
    Quarantine {
        slot: String,
        sbdf: String,
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gone: bool,
    },
}

/// One slot an agent must run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssignSlot {
    pub id: String,
    pub sbdf: String,
    pub generation: u64,
    /// `None` on standby or while the host drains: keep the VM, post no scene.
    pub rect: Option<Rect>,
    /// A private session's camera: the renderer draws the whole image with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_camera: Option<Vec<Keyframe>>,
    /// The layout generation of `rect`, the frame it takes effect at, and the slot's
    /// rectangle before (when this generation moved it).
    #[serde(default)]
    pub layout_generation: u64,
    #[serde(default)]
    pub rect_from_frame: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_rect: Option<Rect>,
    /// In the standby pool: run no VM, keep the GPU reset, scrubbed and bound, and report
    /// `standby` when it is ready.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub standby: bool,
    /// Warming before it joins the wall: run the VM and draw the whole image with the shared
    /// camera (not part of the host's band), then take `rect` when it is placed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warm: bool,
    /// A phone (phones mode): the slot runs a phone VM, and `rect` is its rectangle of the
    /// phones' image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone: Option<AssignPhone>,
    /// A Windows sandbox (Windows mode): the slot runs a clone of the host's gold snapshot
    /// and its bridge; `sbdf` is empty and `rect` null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows: Option<AssignWindows>,
    /// A Minecraft server (Minecraft mode): the slot runs a clone of the host's gold snapshot,
    /// or of a fork; `sbdf` is empty and `rect` null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minecraft: Option<AssignMinecraft>,
}

/// What a Minecraft server's assignment adds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssignMinecraft {
    /// Its place among the host's servers (0-based): its address.
    pub index: u32,
    /// When the click that asked for this generation was made (the coordinator's clock), for
    /// the agent's click-to-first-chunk time; absent for a launch nobody clicked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clicked_at: Option<u64>,
    /// This generation is a copy of another server's running world (`minecraft_fork`): the
    /// agent snapshots that server, which keeps running, and restores the copy here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<ForkFrom>,
    /// The viewer holding the server, the only one whose drive messages the tile accepts, and
    /// until when (the coordinator's clock).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_until: Option<u64>,
}

/// The server a fork copies: its slot and its index on the same host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkFrom {
    pub slot: String,
    pub index: u32,
}

/// What a Windows sandbox's assignment adds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssignWindows {
    /// Its place among the host's sandboxes (0-based): its ports and address.
    pub index: u32,
    /// When the click that asked for this generation was made (the coordinator's clock), for
    /// the agent's click-to-desktop time; absent for a launch nobody clicked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clicked_at: Option<u64>,
    /// The take-over actions to carry out, each once by `seq`, oldest first.
    #[serde(default)]
    pub actions: Vec<crate::windows::WindowsActionReq>,
}

/// What a phone slot's assignment adds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssignPhone {
    /// The phones' image's width / height.
    pub image_aspect: f64,
    /// The take-over actions to carry out, each once by `seq`, oldest first.
    #[serde(default)]
    pub actions: Vec<crate::phone::PhoneActionReq>,
    /// The phones' zoom keys (`chrome` in the phone's scene).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chrome: Vec<crate::phone::ChromeKey>,
    /// The viewer holding the phone (`mirror_viewer` in the phone's scene): the phone streamer
    /// opens its GPU mirror only for a direct token naming this viewer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_viewer: Option<String>,
}

/// The scene shared by every renderer; the agent adds each slot's rect to make the
/// renderer's `POST /scene` body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SharedScene {
    pub epoch_unix_ms: u64,
    pub image_aspect: f64,
    pub camera: Vec<Keyframe>,
    pub time_of_day: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub time_of_day_keys: Vec<TimeOfDayKey>,
    pub words: Vec<Word>,
    pub lights: Vec<Light>,
    /// The coordinator's admission keys (hex), newest first: `GET /frames` needs a direct token
    /// made with one of them (PROTOCOL.md, "admission"). Empty: a fleet renderer streams to
    /// nobody. Never in a browser's snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admit_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weather: Vec<WeatherKey>,
    /// The keys a phone streamer checks GPU mirror tokens with (hex, newest first), which the
    /// agent passes to phones only. Never in a browser's snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirror_keys: Vec<String>,
}

impl SharedScene {
    pub fn new(scene: &Scene, image_aspect: f64) -> Self {
        SharedScene {
            epoch_unix_ms: scene.epoch_unix_ms,
            image_aspect,
            camera: scene.camera.clone(),
            time_of_day: scene.time_of_day,
            time_of_day_keys: scene.time_of_day_keys.clone(),
            words: scene.words.clone(),
            lights: scene.lights.clone(),
            admit_keys: Vec::new(),
            weather: scene.weather.clone(),
            mirror_keys: Vec::new(),
        }
    }

    pub fn for_renderer(&self, rect: Rect) -> RendererScene {
        RendererScene {
            epoch_unix_ms: self.epoch_unix_ms,
            rect,
            layout_generation: 0,
            rect_from_frame: 0,
            previous_rect: None,
            image_aspect: self.image_aspect,
            camera: self.camera.clone(),
            time_of_day: self.time_of_day,
            time_of_day_keys: self.time_of_day_keys.clone(),
            words: self.words.clone(),
            lights: self.lights.clone(),
            admit_keys: self.admit_keys.clone(),
            weather: self.weather.clone(),
            chrome: Vec::new(),
            mirror_viewer: None,
            mirror_keys: Vec::new(),
        }
    }
}

/// Coordinator -> agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoordMsg {
    /// The complete set of slots the host must run (a slot missing from it is torn down),
    /// and the rectangle its placed slots cover together (its aggregator's region).
    Assign {
        slots: Vec<AssignSlot>,
        #[serde(default)]
        region: Option<Rect>,
    },
    Scene(SharedScene),
    /// The grid's budget: every renderer draws `budget` pixel-samples per frame from the
    /// first frame at or after scene time `t` (`POST /budget`, again after every scene),
    /// and the tiles that draw every pixel (`BudgetPlan::for_tile`).
    Budget(BudgetPlan),
    /// A state that holds the agent's `quarantine` report `report` for this GPU (or an
    /// operator's release that came after it) is stored: the agent stops replaying that
    /// report.
    QuarantineStored {
        sbdf: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report: Option<String>,
    },
    /// Potato mode: the round the host's players play, or none.
    Potato {
        round: Option<crate::potato::PotatoRound>,
        /// Report the steps of the players' snapshot with no round too. An agent built before
        /// it ignores it and reports them during a round only (`PotatoRound::snapshot_steps`).
        #[serde(default)]
        snapshot_steps: bool,
    },
    /// Pages mode: whether to render, and the overlay to put into every page. Sent only to
    /// a host whose hello carried `renders`: an agent built before the mode ends its
    /// connection on a message it cannot parse.
    Renders {
        order: crate::renders::RendersOrder,
    },
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// The body of a renderer's `POST /budget`. With `every_pixel` the renderer draws at
/// least one sample on every pixel it draws, whatever stride `budget` would give its size
/// (fleet/PROTOCOL.md, "Grid budget").
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BudgetBody {
    pub budget: u64,
    pub t: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub every_pixel: bool,
}

/// One tile's every-pixel grant: on or off from scene time `t`, for the renderer process
/// whose `/health` names `boot` (its `boot_id`). It is posted to that renderer only, so a
/// replacement on the same tile never draws under it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EveryPixel {
    pub on: bool,
    pub t: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub boot: String,
}

/// The budget of every wall tile: the grid's, and, by tile id, the grants of the tiles
/// whose own fit lets them draw every pixel (and of those whose grant ended, so its end
/// is posted at its own time).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetPlan {
    pub budget: u64,
    pub t: f64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub every_pixel: BTreeMap<String, EveryPixel>,
}

impl BudgetPlan {
    /// The `POST /budget` body for tile `id`, whose renderer's `/health` last named `boot`:
    /// the grid's budget with the tile's grant when the grant is that renderer's, from the
    /// later of the two changes, so a body posted again after a scene post or posted late
    /// says exactly what is in force from its `t` on.
    pub fn for_tile(&self, id: &str, boot: Option<&str>) -> BudgetBody {
        match self.every_pixel.get(id) {
            Some(e) => BudgetBody {
                budget: self.budget,
                t: self.t.max(e.t),
                every_pixel: e.on && !e.boot.is_empty() && boot == Some(e.boot.as_str()),
            },
            None => BudgetBody {
                budget: self.budget,
                t: self.t,
                every_pixel: false,
            },
        }
    }
}

/// The body of a renderer's `POST /scene`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RendererScene {
    pub epoch_unix_ms: u64,
    pub rect: Rect,
    /// The layout generation `rect` belongs to, and the frame it takes effect at; before
    /// that frame the renderer keeps drawing `previous_rect` (when the tile moved).
    #[serde(default)]
    pub layout_generation: u64,
    #[serde(default)]
    pub rect_from_frame: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_rect: Option<Rect>,
    pub image_aspect: f64,
    pub camera: Vec<Keyframe>,
    pub time_of_day: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub time_of_day_keys: Vec<TimeOfDayKey>,
    pub words: Vec<Word>,
    pub lights: Vec<Light>,
    /// The admission keys (see [`SharedScene::admit_keys`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admit_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weather: Vec<WeatherKey>,
    /// A phone's app bars shown or hidden from a scene time (phones mode; Robot Park's
    /// `chrome`). Never sent to a renderer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chrome: Vec<crate::phone::ChromeKey>,
    /// The viewer holding a phone, whose direct token alone opens the phone streamer's GPU
    /// mirror (phones mode). Never sent to a renderer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_viewer: Option<String>,
    /// The mirror's keys (see [`SharedScene::mirror_keys`]): a phone's only. Never sent to a
    /// renderer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirror_keys: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::HealthReport;

    #[test]
    fn a_health_reply_gives_the_fit_only_when_ready() {
        let h = serde_json::json!({"fps": 30.0, "t": 12.5, "ready": true, "budget_fit": 4.0e5,
            "frames_2s": {"n": 60, "render_ms_max": 31.5}});
        let r = HealthReport::from_renderer("slot-1", &h);
        assert_eq!(
            (r.budget_fit, r.t, r.render_ms_max),
            (Some(4.0e5), Some(12.5), Some(31.5))
        );
        let mut h = h;
        h["ready"] = false.into();
        assert_eq!(HealthReport::from_renderer("slot-1", &h).budget_fit, None);
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn pages_mode_messages_have_the_documented_shapes() {
        // A hello without the field is a host that does not run the mode.
        let m: AgentMsg = serde_json::from_value(
            json!({"type":"hello","host":"h","arch":"aarch64","gpus":[],"capacity":0}),
        )
        .unwrap();
        assert!(matches!(m, AgentMsg::Hello { renders: None, .. }));
        assert!(!serde_json::to_string(&m).unwrap().contains("renders"));
        let m: AgentMsg = serde_json::from_value(json!({
            "type":"hello","host":"h","arch":"aarch64","gpus":[],"capacity":0,
            "renders":{"cpus":40,"pages":[{"id":"example","url":"https://example.com/"}]}
        }))
        .unwrap();
        assert!(matches!(m, AgentMsg::Hello { renders: Some(ref r), .. } if r.cpus == 40));
        // A report holding only its time parses: every other part is optional.
        let m: AgentMsg = serde_json::from_value(json!({"type":"renders","at":5})).unwrap();
        assert!(matches!(m, AgentMsg::Renders(ref r) if r.at == 5 && r.sides.is_empty()));
        let m: AgentMsg = serde_json::from_value(json!({
            "type":"renders","at":5,"sides":{"fcvm":{"search":{"in_flight":16,"phase":"holding",
            "limit":16,"backed_off":{"from":18,"cause":"cpu_pressure","pressure":0.16,"at":4}},
            "renders_per_s":23.0,"cpus_busy":32.5,"done":9,"failed":0,"since":1}}
        }))
        .unwrap();
        let AgentMsg::Renders(r) = m else { panic!() };
        let back = r.sides["fcvm"].search.backed_off.as_ref().unwrap();
        assert_eq!(back.cause, crate::renders::SpikeCause::CpuPressure);
        let order = CoordMsg::Renders {
            order: crate::renders::RendersOrder {
                run: true,
                overlay: Some(crate::renders::OrderOverlay {
                    text: Some("hello".into()),
                    transform: None,
                    chromium_only: false,
                    seq: 3,
                }),
            },
        };
        assert_eq!(
            serde_json::to_value(&order).unwrap(),
            json!({"type":"renders","order":{"run":true,"overlay":{"text":"hello","seq":3}}})
        );
    }

    #[test]
    fn messages_have_the_documented_shapes() {
        let m: ClientMsg = serde_json::from_value(
            json!({"type":"intent","id":"a","name":"relaunch","args":{"tile":"slot-1"}}),
        )
        .unwrap();
        assert!(matches!(m, ClientMsg::Intent { .. }));
        let m: AgentMsg = serde_json::from_value(json!({
            "type":"slot","id":"slot-1","phase":"running","generation":2,
            "vm":"fleet-slot-1","frame_url":"ws://h:1/frames","timings":{"gpu_ms":3000}
        }))
        .unwrap();
        assert!(matches!(
            m,
            AgentMsg::Slot(SlotReport { generation: 2, .. })
        ));
        let a = CoordMsg::Assign {
            slots: vec![AssignSlot {
                id: "slot-1".into(),
                sbdf: "0000:01:00.0".into(),
                generation: 1,
                rect: None,
                private_camera: None,
                layout_generation: 0,
                rect_from_frame: 0,
                previous_rect: None,
                standby: false,
                warm: false,
                phone: None,
                windows: None,
                minecraft: None,
            }],
            region: None,
        };
        assert_eq!(
            serde_json::to_value(&a).unwrap(),
            json!({"type":"assign","slots":[{"id":"slot-1","sbdf":"0000:01:00.0","generation":1,"rect":null,
                "layout_generation":0,"rect_from_frame":0}],"region":null})
        );
        let s = CoordMsg::Scene(SharedScene::new(&Scene::new(5), 2.0));
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["type"], "scene");
        assert_eq!(v["epoch_unix_ms"], 5);
        let r = serde_json::to_value(SharedScene::new(&Scene::new(5), 2.0).for_renderer(Rect {
            x: 0.0,
            y: 0.0,
            w: 0.5,
            h: 1.0,
        }))
        .unwrap();
        for key in [
            "epoch_unix_ms",
            "rect",
            "image_aspect",
            "camera",
            "time_of_day",
            "words",
            "lights",
        ] {
            assert!(r.get(key).is_some(), "renderer body lacks {key}");
        }
    }
}
