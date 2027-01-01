//! Live coordinator + host worker engine for the `?mode=starts` Solari split-flap demo.
//!
//! Serves:
//! - `GET /starts/v1` (WebSocket): 20 Hz `FSTR` v1 binary frames (`TICK`, `KEYFRAME`,
//!   `SECOND_SUMMARY`, `GAP`) plus JSON viewer intents (`sync`, `mode`, `scene`, `ram_disk`,
//!   `audio_sync`, `inject_color`).
//! - `GET /starts/audit`: the raw verified VM receipts of one second as NDJSON, for a grant the
//!   viewer's `/starts/v1` socket was given (`super::socket_content`).
//! - `GET /healthz`: plain `"ok"`.
//!
//! Every verified start requires:
//! 1. Launcher acquires an admission credit before spawning a worker task; the worker launches a
//!    clone VM (`fcvm snapshot run --vsock-dir <dir>`) armed with `PR_SET_PDEATHSIG` and a hard
//!    `lease_ms` deadline covering startup, guest RPC, and (in Remember mode) snapshot creation.
//! 2. Coordinator/worker opens Firecracker's host vsock UDS (`CONNECT 5000\n` -> `OK ...`),
//!    sends a 64-byte `PING` carrying a fresh coordinator `nonce`, and verifies the guest's
//!    `HMAC-SHA256` `PONG` before the lease expires.
//! 3. Worker tears down the VM (`SIGTERM`, escalating to `SIGKILL` after a separate reaping grace
//!    period) and emits a verified `VmRecord` only when verification completed within `lease_ms`.

use super::socket_content::{preflight, Gate, Grants};
use crate::cli::FleetStartsDemoArgs;
use anyhow::{bail, Context, Result};
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use fleet_starts::scenes::{
    diff_board_frames, new_year_rank, remember_tile_index, render_scene_frame, wave_order,
    FULL_BOARD_SCENE, NEW_YEAR_SCENE, NEW_YEAR_STEPS, REMEMBER_COUNT, SCENE_COUNT,
};
use fleet_starts::stream::{
    Digest64, LineageSummary, SecondSummary, StartsMode, StreamFrame, StreamPayload, VmRecord,
    BOARD_COLS, BOARD_ROWS, BOARD_TILES, LINEAGE_FLAG_VIEWER_COLOR, REC_FLAG_BEAT_ARMED,
    REC_FLAG_DISK_VERIFIED, REC_FLAG_FAILED, REC_FLAG_REMEMBER_GET_OK, REC_FLAG_STALE_BOARD,
    REC_FLAG_VERIFIED_MAC, STREAM_FLAG_AUDIO_SYNC, STREAM_FLAG_RAM_DISK, STREAM_FLAG_RESET,
    STREAM_FLAG_SIMULATED,
};
use fleet_starts::{
    chain_step, GuestReply, GuestReq, GuestState, CHAIN_ZERO, DEFAULT_GUEST_KEY, GUEST_FRAME_LEN,
    GUEST_VSOCK_PORT, REPLY_FLAG_DISK_PERSISTED, REPLY_FLAG_DISK_VERIFIED, REPLY_PONG, REPLY_STATE,
};
use futures_util::{SinkExt, StreamExt};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};

/// Environment variable carrying the bearer token protecting `POST /admit-keys` on the private
/// listener when supervised by `fcvm fleet agent`.
pub const ADMIT_TOKEN_ENV: &str = "FCVM_STARTS_ADMIT_TOKEN";

/// Solari color palette matching `fleet/web/core/starts-scenes.ts`.
const PALETTE: [(u8, u8, u8); 8] = [
    (235, 75, 65),
    (245, 166, 35),
    (250, 215, 68),
    (46, 196, 134),
    (42, 168, 224),
    (108, 118, 242),
    (218, 92, 196),
    (242, 242, 238),
];

/// Restrained mechanical Solari sweep palette for Ping mode aligned with fcvm.dev (`--fcvm` blue + graphite).
const PING_PALETTE: [(u8, u8, u8); 6] = [
    (24, 28, 36),
    (34, 42, 54),
    (42, 68, 102),
    (60, 118, 176),
    (124, 196, 255),
    (232, 234, 237),
];

/// Bounded reaping grace applied AFTER a VM completes or hits its `lease_ms` deadline.
/// Distinct from `lease_ms`: any reply arriving after `lease_ms` is rejected as failed.
const EPHEMERAL_REAP_GRACE: Duration = Duration::from_millis(500);
const HELPER_REAP_GRACE: Duration = Duration::from_secs(2);
const SHOW_PENDING_CAP: usize = BOARD_TILES * 2;
const MAX_PAINT_RETRIES: u8 = 3;
/// Musical beat grid period for Beat Arm mode (120 BPM = 500 ms per beat, matching starts-audio).
const BEAT_PERIOD_US: u64 = 500_000;

/// The mode and scene the board starts with, and returns to for a viewer who arrives while nobody
/// else is connected: Show, on the New Year scene. The page shows the same before its first
/// keyframe (`DEFAULT_BOARD` in fleet/web/core/starts-scenes.ts).
const DEFAULT_BOARD: (StartsMode, u16) = (StartsMode::Show, 6);

/// The Show scenes with a song (Christmas, Firecracker, Fireworks, New Year): their VMs are held
/// for the beat while a viewer has beat sync on. A `sync_reply` names them, and the page's scene
/// table gives each its song (fleet/web/core/starts-scenes.ts).
const MUSIC_SCENES: [u16; 4] = [1, 2, 3, 6];

/// Compute how many VMs to dispatch on one 50 ms (20 Hz) launcher tick. Allows zero-launch ticks
/// when `rate < 20` so low rates such as `--rate 1` honor the configured load.
fn tick_dispatch_count(rate: u32, frac_accum: &mut u32) -> u32 {
    *frac_accum += rate;
    let count = *frac_accum / 20;
    *frac_accum %= 20;
    count
}

/// Next beat-grid timestamp strictly after `now_us` for `period_us` beat spacing.
fn next_beat_target_us(now_us: u64, period_us: u64) -> u64 {
    ((now_us / period_us) + 1) * period_us
}

/// The clock a scene with a song is drawn by, in ms: with music on (`armed`) a beat ahead, as its
/// VMs hold their flaps for the beat after they are ready.
fn scene_clock_ms(now_us: u64, armed: bool) -> u64 {
    (now_us + if armed { BEAT_PERIOD_US } else { 0 }) / 1000
}

fn unix_us_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

fn unix_ms_now() -> f64 {
    unix_us_now() as f64 / 1000.0
}

/// Arm kernel parent-death protection (`PR_SET_PDEATHSIG`) on a child `Command` so no spawned
/// `fcvm snapshot run` or `fcvm snapshot create` child can outlive `starts-demo`.
#[cfg(target_os = "linux")]
fn arm_pdeathsig(cmd: &mut Command, sig: libc::c_int) {
    // SAFETY: `getpid` runs before fork; inside `pre_exec` only async-signal-safe `prctl`,
    // `getppid`, and `_exit` are invoked.
    let parent_pid = unsafe { libc::getpid() };
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, sig, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn arm_pdeathsig(_cmd: &mut Command, _sig: libc::c_int) {}

/// Terminate a child with `SIGTERM` and escalate to `SIGKILL` after `grace`, always awaiting
/// process exit so no child leaks or remains unreaped.
async fn terminate_and_reap(child: &mut Child, grace: Duration) {
    if let Some(pid) = child.id() {
        // SAFETY: sending SIGTERM to the child process we own.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    if tokio::time::timeout(grace, child.wait()).await.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

/// Wait for `child` to finish within `budget`; on timeout, terminate and reap it before returning
/// `Ok(None)` so no helper process outlives the caller or holds resources past the deadline.
async fn wait_child_with_timeout(
    child: &mut Child,
    budget: Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    match tokio::time::timeout(budget, child.wait()).await {
        Ok(res) => res.map(Some),
        Err(_) => {
            terminate_and_reap(child, HELPER_REAP_GRACE).await;
            Ok(None)
        }
    }
}

/// Bounded run-owned Remember tag prefix so generated checkpoint tags stay well within the
/// 128-byte snapshot name limit even for a 128-byte base tag, while isolating distinct bases
/// and concurrent coordinator runs.
fn remember_tag_prefix(base_tag: &str, run_id: &str) -> String {
    use sha2::{Digest, Sha256};
    if base_tag.len() <= 48 {
        format!("{base_tag}-r{run_id}-")
    } else {
        let digest = Sha256::digest(base_tag.as_bytes());
        let h = format!(
            "{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        );
        let head: String = base_tag.chars().take(32).collect();
        format!("{head}-{h}-r{run_id}-")
    }
}

/// Two alternating Remember checkpoint slots (`s0`/`s1`) per `(run_id, lin_idx)` so every new
/// generation writes to the inactive slot (leaving the active checkpoint intact on failure)
/// while bounding sibling `.lock` files per run to `2 * REMEMBER_COUNT`.
fn remember_gen_tag(base_tag: &str, run_id: &str, lin_idx: usize, gen: u32) -> String {
    let prefix = remember_tag_prefix(base_tag, run_id);
    let slot = gen % 2;
    format!("{prefix}lin-{lin_idx:02}-s{slot}")
}

/// True only for generated Remember checkpoint tags owned by this coordinator run (never the
/// shared base tag or another coordinator's checkpoint).
fn is_owned_remember_tag(base_tag: &str, run_id: &str, tag: &str) -> bool {
    tag != base_tag && tag.starts_with(&remember_tag_prefix(base_tag, run_id))
}

/// Open Firecracker's host vsock UDS, send `CONNECT <port>\n`, and verify `OK `.
async fn vsock_connect(
    vsock_path: &Path,
    port: u32,
) -> Result<(
    BufReader<tokio::net::unix::OwnedReadHalf>,
    tokio::net::unix::OwnedWriteHalf,
)> {
    let stream = UnixStream::connect(vsock_path)
        .await
        .with_context(|| format!("connect vsock {}", vsock_path.display()))?;
    let (read_half, mut write_half) = stream.into_split();
    let cmd = format!("CONNECT {port}\n");
    write_half.write_all(cmd.as_bytes()).await?;
    write_half.flush().await?;

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    if !line.starts_with("OK ") {
        bail!("unexpected vsock CONNECT reply: {:?}", line.trim());
    }
    Ok((reader, write_half))
}

async fn vsock_exchange(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    write_half: &mut tokio::net::unix::OwnedWriteHalf,
    req: GuestReq,
) -> Result<GuestReply> {
    write_half.write_all(&req.encode()).await?;
    write_half.flush().await?;
    let mut reply_buf = [0u8; GUEST_FRAME_LEN];
    reader.read_exact(&mut reply_buf).await?;
    GuestReply::decode(&reply_buf).map_err(|e| anyhow::anyhow!(e))
}

/// Connect to Firecracker's host vsock UDS, send `CONNECT <port>\n`, verify `OK `, optionally
/// hold the warm connection until a scheduled beat target (when `beat_period_us` is `Some`),
/// and exchange one 64-byte [`GuestReq`] / [`GuestReply`].
/// Returns `(reply, t_ready, t_ping, t_pong, beat_target_us)`.
async fn vsock_guest_rpc_beat_timed(
    vsock_path: &Path,
    port: u32,
    req: GuestReq,
    connect_timeout: Duration,
    lease_deadline: Instant,
    beat_period_us: Option<u64>,
) -> Result<(GuestReply, Instant, Instant, Instant, Option<u64>)> {
    let (mut reader, mut write_half) =
        tokio::time::timeout(connect_timeout, vsock_connect(vsock_path, port))
            .await
            .context("vsock CONNECT timed out")??;
    let t_ready = Instant::now();

    let mut beat_target = None;
    if let Some(period_us) = beat_period_us {
        let now_us = unix_us_now();
        let target_us = next_beat_target_us(now_us, period_us);
        let wait = Duration::from_micros(target_us.saturating_sub(now_us));
        let remaining = lease_deadline.saturating_duration_since(Instant::now());
        if wait < remaining {
            tokio::time::sleep(wait).await;
            beat_target = Some(target_us);
        }
    }

    let remaining = lease_deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        bail!("lease expired before PING");
    }
    let t_ping = Instant::now();
    let reply = tokio::time::timeout(
        remaining.min(Duration::from_millis(250)),
        vsock_exchange(&mut reader, &mut write_half, req),
    )
    .await
    .context("vsock PING exchange timed out")??;
    let t_pong = Instant::now();
    Ok((reply, t_ready, t_ping, t_pong, beat_target))
}

/// Connect to Firecracker's host vsock UDS, send `CONNECT <port>\n`, verify `OK `, and
/// exchange one 64-byte [`GuestReq`] / [`GuestReply`].
pub async fn vsock_guest_rpc(
    vsock_path: &Path,
    port: u32,
    req: GuestReq,
    timeout: Duration,
) -> Result<GuestReply> {
    let deadline = Instant::now() + timeout;
    let (reply, _, _, _, _) =
        vsock_guest_rpc_beat_timed(vsock_path, port, req, timeout, deadline, None).await?;
    Ok(reply)
}

/// Direct Unix-socket 64-byte [`GuestReq`] / [`GuestReply`] exchange (for host non-KVM tests
/// talking directly to `starts-guest` started with `STARTS_LISTEN=unix:...`).
pub async fn unix_guest_rpc(
    sock_path: &Path,
    req: GuestReq,
    timeout: Duration,
) -> Result<GuestReply> {
    tokio::time::timeout(timeout, async {
        let mut stream = UnixStream::connect(sock_path)
            .await
            .with_context(|| format!("connect guest sock {}", sock_path.display()))?;
        stream.write_all(&req.encode()).await?;
        stream.flush().await?;
        let mut reply_buf = [0u8; GUEST_FRAME_LEN];
        stream.read_exact(&mut reply_buf).await?;
        GuestReply::decode(&reply_buf).map_err(|e| anyhow::anyhow!(e))
    })
    .await
    .context("unix guest RPC timed out")?
}

#[derive(Debug, Clone, Copy)]
struct TileTarget {
    tile: u16,
    r: u8,
    g: u8,
    b: u8,
    glyph: u8,
}

struct TeardownGuard {
    engine: Arc<SharedEngine>,
    sec: u64,
}

impl Drop for TeardownGuard {
    fn drop(&mut self) {
        let mut map = self.engine.active_teardowns.lock().unwrap();
        if let Some(cnt) = map.get_mut(&self.sec) {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                map.remove(&self.sec);
            }
        }
    }
}

/// Completed VM handed from worker to aggregator. Carries `_teardown_guard` inside the message so
/// the guard stays armed until `run_aggregator` has accounted for the record into its second
/// bucket (eliminating any race between channel send and summary closure).
struct CompletedVm {
    t_start_us: u64,
    board_rev: u64,
    beat_err_us: Option<i32>,
    rec: VmRecord,
    _teardown_guard: Option<TeardownGuard>,
}

impl CompletedVm {
    fn failed(t_start_us: u64, board_rev: u64, rec: VmRecord) -> Self {
        Self {
            t_start_us,
            board_rev,
            beat_err_us: None,
            rec,
            _teardown_guard: None,
        }
    }
}

/// Mode, scene, revision, board pixels, per-tile PONG ordering, lineages, and keyframe dirty flag
/// serialized under one mutex so transitions, receipt classification, board writes, and keyframe
/// snapshots cannot race.
struct BoardState {
    mode: StartsMode,
    scene_id: u16,
    rev: u64,
    keyframe_dirty: bool,
    board: Vec<u8>,
    tile_order: Vec<(u64, u32)>,
    lineages: Vec<LineageSummary>,
    /// Viewers connected, one for each live [`ViewerSeat`]. Counted here and not by
    /// `tx.receiver_count()`, so that asking whether a viewer is alone and counting it in are one
    /// step under this lock.
    viewers: usize,
    /// Those of them that want the beat; it is held while there is one.
    beat_wishes: usize,
}

impl BoardState {
    /// Switch mode and advance `rev` only when `mode` actually changes.
    fn set_mode(&mut self, mode: StartsMode) -> bool {
        if self.mode == mode {
            return false;
        }
        self.mode = mode;
        self.rev += 1;
        self.tile_order.fill((0, 0));
        if mode == StartsMode::Remember {
            for i in 0..BOARD_TILES {
                let o = i * 4;
                self.board[o] = 22;
                self.board[o + 1] = 24;
                self.board[o + 2] = 28;
                self.board[o + 3] = b' ';
            }
            for l in &self.lineages {
                let idx = usize::from(l.tile);
                if idx < BOARD_TILES {
                    let o = idx * 4;
                    self.board[o] = l.r;
                    self.board[o + 1] = l.g;
                    self.board[o + 2] = l.b;
                    self.board[o + 3] = b'0' + (l.gen % 10) as u8;
                }
            }
        }
        self.keyframe_dirty = true;
        true
    }

    /// Switch scene and advance `rev` only when `scene_id` actually changes.
    fn set_scene(&mut self, scene_id: u16) -> bool {
        if scene_id >= SCENE_COUNT || self.scene_id == scene_id {
            return false;
        }
        self.scene_id = scene_id;
        self.rev += 1;
        self.tile_order.fill((0, 0));
        self.keyframe_dirty = true;
        true
    }
}

/// What a socket streams from: the frames broadcast from now on, and the keyframe they follow.
type Subscription = (broadcast::Receiver<Arc<Vec<u8>>>, Arc<Vec<u8>>);

/// One connected viewer, from [`SharedEngine::join`] until its socket ends.
struct ViewerSeat {
    engine: Arc<SharedEngine>,
    /// This socket's own `audio_sync`.
    wants_beat: bool,
}

impl ViewerSeat {
    /// Take this socket's wish and hold the board to the beat while any socket wants it.
    fn want_beat(&mut self, on: bool) {
        let mut st = self
            .engine
            .board_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.wants_beat != on {
            self.wants_beat = on;
            if on {
                st.beat_wishes += 1;
            } else {
                st.beat_wishes = st.beat_wishes.saturating_sub(1);
            }
        }
        self.engine.hold_beat(&mut st);
    }
}

impl Drop for ViewerSeat {
    fn drop(&mut self) {
        if self.wants_beat {
            self.want_beat(false);
        }
        // A drop must not panic: with the lock poisoned that would abort the process.
        let mut st = self
            .engine
            .board_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        st.viewers = st.viewers.saturating_sub(1);
    }
}

#[derive(Debug, Clone, Copy)]
struct PaintOutcome {
    board_rev: u64,
    tile: u16,
    rgb_glyph: (u8, u8, u8, u8),
    ok: bool,
}

struct SharedEngine {
    board_state: Mutex<BoardState>,
    ram_disk: AtomicBool,
    audio_sync: AtomicBool,
    seq: AtomicU64,
    vm_seq: AtomicU32,
    nonce_seq: AtomicU64,
    audit_by_sec: Mutex<BTreeMap<u64, Vec<VmRecord>>>,
    injected_tiles: Mutex<VecDeque<TileTarget>>,
    /// Completed Paint tile outcomes fed back to `ShowSessionState` so failed Paint tiles can be
    /// retried up to `MAX_PAINT_RETRIES`.
    paint_outcomes: Mutex<VecDeque<PaintOutcome>>,
    /// Per-lineage pending viewer colors stored outside each lineage's async mutex so clicks
    /// arriving while a lineage is mid-restore or mid-snapshot are retained instead of dropped.
    /// Per lineage, the colour a viewer gave its card and when. Kept apart from the lineage, whose
    /// own lock a running step holds.
    remember_held: Mutex<Vec<Option<HeldColor>>>,
    active_teardowns: Mutex<BTreeMap<u64, usize>>,
    tx: broadcast::Sender<Arc<Vec<u8>>>,
    active_hosts: u16,
    simulated: bool,
    /// Optional bearer token protecting `POST /admit-keys` (set when supervised by the fleet agent).
    admit_token: Mutex<Option<String>>,
    /// The coordinator's admission keys, which the supervising agent posts: the public listener
    /// admits nobody before.
    gate: Gate,
    /// What `/starts/audit` gives: a grant names its second.
    audits: Arc<Grants<u64>>,
}

impl SharedEngine {
    #[cfg(test)]
    fn new(active_hosts: u16) -> Arc<Self> {
        Self::new_with_simulated(active_hosts, false)
    }

    fn new_with_simulated(active_hosts: u16, simulated: bool) -> Arc<Self> {
        let (tx, _) = broadcast::channel(512);
        let mut board = vec![0u8; BOARD_TILES * 4];
        for i in 0..BOARD_TILES {
            board[i * 4] = 22;
            board[i * 4 + 1] = 24;
            board[i * 4 + 2] = 28;
            board[i * 4 + 3] = b' ';
        }
        let (mode, scene_id) = DEFAULT_BOARD;
        Arc::new(Self {
            board_state: Mutex::new(BoardState {
                mode,
                scene_id,
                rev: 1,
                keyframe_dirty: false,
                board,
                tile_order: vec![(0, 0); BOARD_TILES],
                lineages: Vec::new(),
                viewers: 0,
                beat_wishes: 0,
            }),
            ram_disk: AtomicBool::new(true),
            audio_sync: AtomicBool::new(false),
            seq: AtomicU64::new(1),
            vm_seq: AtomicU32::new(1),
            nonce_seq: AtomicU64::new(0x517c_c1b7_2722_0a95),
            audit_by_sec: Mutex::new(BTreeMap::new()),
            injected_tiles: Mutex::new(VecDeque::new()),
            paint_outcomes: Mutex::new(VecDeque::new()),
            remember_held: Mutex::new(vec![None; REMEMBER_COUNT]),
            active_teardowns: Mutex::new(BTreeMap::new()),
            tx,
            active_hosts,
            simulated,
            admit_token: Mutex::new(None),
            gate: Gate::default(),
            audits: Grants::new("starts-audit", AUDIT_BURST as usize),
        })
    }

    fn require_admit_token(&self, token: String) {
        *self.admit_token.lock().unwrap() = Some(token);
    }

    fn set_admit_keys(&self, keys: Vec<String>) -> bool {
        self.gate.set(&keys)
    }

    fn mark_keyframe_dirty(&self) {
        self.board_state.lock().unwrap().keyframe_dirty = true;
    }

    /// Switch mode and advance `board_rev` only when `mode` actually changes.
    fn set_mode(&self, mode: StartsMode) -> bool {
        self.board_state.lock().unwrap().set_mode(mode)
    }

    /// Switch scene and advance `board_rev` only when `scene_id` actually changes.
    fn set_scene(&self, scene_id: u16) -> bool {
        self.board_state.lock().unwrap().set_scene(scene_id)
    }

    #[cfg(test)]
    fn current_board_rev(&self) -> u64 {
        self.board_state.lock().unwrap().rev
    }

    fn mode_scene_rev(&self) -> (StartsMode, u16, u64) {
        let st = self.board_state.lock().unwrap();
        (st.mode, st.scene_id, st.rev)
    }

    fn board_copy(&self) -> Vec<u8> {
        self.board_state.lock().unwrap().board.clone()
    }

    /// Give the card at `tile` a viewer's colour, in place of any it has. A tile that is no
    /// lineage's card takes none.
    fn hold_remember_color(&self, tile: u16, rgb: (u8, u8, u8)) {
        if let Some(idx) = (0..REMEMBER_COUNT).find(|&i| remember_tile_index(i) == tile) {
            self.remember_held.lock().unwrap()[idx] = Some(HeldColor {
                rgb,
                at: tokio::time::Instant::now(),
            });
        }
    }

    /// The viewer's colour lineage `idx` sets at its next step, while it has one.
    fn held_remember_color(&self, idx: usize) -> Option<(u8, u8, u8)> {
        let held = self.remember_held.lock().unwrap()[idx];
        held.filter(|h| h.at.elapsed() < REMEMBER_COLOR_HOLD)
            .map(|h| h.rgb)
    }

    fn begin_teardown(self: &Arc<Self>, pong_sec: u64) -> TeardownGuard {
        let mut map = self.active_teardowns.lock().unwrap();
        *map.entry(pong_sec).or_insert(0) += 1;
        TeardownGuard {
            engine: Arc::clone(self),
            sec: pong_sec,
        }
    }

    fn has_active_teardown_at_or_before(&self, sec: u64) -> bool {
        let map = self.active_teardowns.lock().unwrap();
        map.keys().next().is_some_and(|&min_sec| min_sec <= sec)
    }

    fn upsert_lineage_and_broadcast(&self, summary: LineageSummary) {
        let mut st = self.board_state.lock().unwrap();
        if let Some(slot) = st.lineages.iter_mut().find(|l| l.tile == summary.tile) {
            *slot = summary;
        } else {
            st.lineages.push(summary);
        }
        st.keyframe_dirty = true;
    }

    fn current_mode(&self) -> StartsMode {
        self.board_state.lock().unwrap().mode
    }

    /// Set the board's beat from the wishes counted under the lock `st` holds.
    fn hold_beat(&self, st: &mut BoardState) {
        self.audio_sync.store(st.beat_wishes > 0, Ordering::Relaxed);
        st.keyframe_dirty = true;
    }

    fn stream_flags(&self) -> u8 {
        let mut f = 0u8;
        if self.audio_sync.load(Ordering::Relaxed) {
            f |= STREAM_FLAG_AUDIO_SYNC;
        }
        if self.ram_disk.load(Ordering::Relaxed) {
            f |= STREAM_FLAG_RAM_DISK;
        }
        if self.simulated {
            f |= STREAM_FLAG_SIMULATED;
        }
        f
    }

    fn next_nonce(&self) -> u64 {
        let n = self.nonce_seq.fetch_add(1, Ordering::Relaxed);
        // SplitMix64 mixing so consecutive nonces are visually distinct.
        let mut z = n.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Count a new viewer in, subscribe it and snapshot the board. A viewer who arrives while
    /// nobody else is connected finds the default board ([`DEFAULT_BOARD`], receipts written to
    /// disk, beat sync off), whatever the last one left. Its pixels stay until the default
    /// scene's VMs flip them.
    fn join(self: &Arc<Self>, base_us: u64) -> (ViewerSeat, Subscription) {
        let mut st = self.board_state.lock().unwrap();
        let alone = st.viewers == 0;
        if alone {
            st.set_mode(DEFAULT_BOARD.0);
            st.set_scene(DEFAULT_BOARD.1);
            self.ram_disk.store(true, Ordering::Relaxed);
            self.audio_sync.store(false, Ordering::Relaxed);
            // Clicks the launcher has not taken yet belong to the last viewer's board.
            self.injected_tiles.lock().unwrap().clear();
            // So does the colour a card was keeping.
            self.remember_held.lock().unwrap().fill(None);
            for l in &mut st.lineages {
                l.flags &= !LINEAGE_FLAG_VIEWER_COLOR;
            }
        }
        let reset = if alone { STREAM_FLAG_RESET } else { 0 };
        // Subscribed before it is counted, so a panic here leaves nobody to give back. The seat
        // is built once the lock is free, because its drop takes the lock.
        let subscription = self.subscribe_locked(&st, base_us, reset);
        st.viewers += 1;
        drop(st);
        let seat = ViewerSeat {
            engine: Arc::clone(self),
            wants_beat: false,
        };
        (seat, subscription)
    }

    /// Atomically subscribe to the broadcast channel and snapshot the current board under
    /// `board_state`, serialized with `run_aggregator`'s broadcast sends so a new socket never
    /// receives an older keyframe after its initial hydration snapshot.
    fn subscribe_with_keyframe(&self, base_us: u64) -> Subscription {
        let st = self.board_state.lock().unwrap();
        self.subscribe_locked(&st, base_us, 0)
    }

    fn subscribe_locked(&self, st: &BoardState, base_us: u64, flags: u8) -> Subscription {
        let rx = self.tx.subscribe();
        let frame = StreamFrame {
            mode: st.mode,
            flags: self.stream_flags() | flags,
            seq: 0,
            base_us,
            payload: StreamPayload::Keyframe {
                cols: BOARD_COLS,
                rows: BOARD_ROWS,
                scene_id: st.scene_id,
                board: st.board.clone(),
                lineages: st.lineages.clone(),
            },
        };
        (rx, Arc::new(frame.encode()))
    }

    fn record_paint_outcome(
        &self,
        board_rev: u64,
        tile: u16,
        rgb_glyph: (u8, u8, u8, u8),
        ok: bool,
    ) {
        let mut q = self.paint_outcomes.lock().unwrap();
        if q.len() >= SHOW_PENDING_CAP {
            q.pop_front();
        }
        q.push_back(PaintOutcome {
            board_rev,
            tile,
            rgb_glyph,
            ok,
        });
    }
}

struct WorkerConfig {
    fcvm_bin: PathBuf,
    run_id: String,
    snapshot: Option<String>,
    stores: Vec<(PathBuf, Arc<Semaphore>)>,
    /// The cgroups the clones are spread over (`clone_cgroups`); empty keeps them in this one.
    clone_cgroups: Vec<PathBuf>,
    /// Slots for VMs being torn down after their answer was verified (`hand_to_reaping`), as
    /// many as the stores' admission slots together.
    reaping: Arc<Semaphore>,
    remember_store: PathBuf,
    remember_sem: Arc<Semaphore>,
    /// How long a simulated Remember guest takes over a step.
    #[cfg(test)]
    sim_remember_hold: Duration,
    /// A simulated lineage whose every step fails.
    #[cfg(test)]
    sim_remember_fail: Option<usize>,
    remember_memory_dir: Option<PathBuf>,
    /// Long-lived reclaim owner for run-owned Remember checkpoints. Its exclusive flock is held
    /// for the process lifetime and released by the kernel on SIGKILL/exit so the next sweep
    /// removes every retained final-generation checkpoint (including linked tmpfs memory files).
    remember_owner_id: String,
    remember_owner: Option<crate::reclaim::Owner>,
    sim_unix_sock: Option<PathBuf>,
    lease_ms: u64,
    guest_key: [u8; 32],
}

impl WorkerConfig {
    /// The cgroup start `vm_seq`'s clone joins: the groups in turn, or none when there are none.
    fn clone_cgroup(&self, vm_seq: u32) -> Option<&Path> {
        let turn = (vm_seq as usize).checked_rem(self.clone_cgroups.len())?;
        Some(&self.clone_cgroups[turn])
    }

    /// Record a run-owned Remember checkpoint BEFORE `fcvm snapshot create` makes it so a crash or
    /// SIGKILL leaves the checkpoint (and its linked `--remember-memory-dir` file) reclaimable.
    fn record_remember_checkpoint(&self, tag: &str) -> Result<PathBuf> {
        let snap_dir = self.remember_store.join("snapshots").join(tag);
        if let Some(owner) = &self.remember_owner {
            let lock = crate::commands::common::snapshot_sibling(&snap_dir, "lock");
            owner.record(crate::reclaim::Resource::SnapshotStaging {
                path: snap_dir.clone(),
                lock,
            })?;
        }
        Ok(snap_dir)
    }

    /// Remove a run-owned Remember checkpoint (and any linked external memory file) and drop its
    /// reclaim entry once the directory is gone.
    async fn retire_remember_checkpoint(&self, tag: &str) {
        let snap_dir = self.remember_store.join("snapshots").join(tag);
        let removed = crate::storage::disk::remove_snapshot_dir(&snap_dir).await;
        if removed.is_ok() && !snap_dir.exists() {
            let _ = crate::reclaim::forget(&self.remember_owner_id, |r| {
                matches!(
                    r,
                    crate::reclaim::Resource::SnapshotStaging { path, .. } if path == &snap_dir
                )
            });
        }
    }
}

/// Try to acquire one store admission permit in round-robin order without blocking or spawning
/// queued tasks when every store is already at capacity.
fn try_acquire_store_permit(
    cfg: &WorkerConfig,
    store_rr: &mut usize,
) -> Option<(usize, OwnedSemaphorePermit)> {
    let n = cfg.stores.len();
    for _ in 0..n {
        let slot = *store_rr % n;
        *store_rr = store_rr.wrapping_add(1);
        if let Ok(permit) = cfg.stores[slot].1.clone().try_acquire_owned() {
            return Some((slot, permit));
        }
    }
    None
}

/// Wait for an admission permit of any store, until `deadline`: a free one at once (round robin),
/// otherwise the first a store gives back. The Ping launcher waits here for the rest of its
/// 50 ms tick instead of leaving a freed slot idle until the next tick: at 4 stores of 32 a slot
/// was idle for 24 ms of its 106 ms cycle.
async fn acquire_store_permit_until(
    cfg: &WorkerConfig,
    store_rr: &mut usize,
    deadline: tokio::time::Instant,
) -> Option<(usize, OwnedSemaphorePermit)> {
    if let Some(got) = try_acquire_store_permit(cfg, store_rr) {
        return Some(got);
    }
    let waits = cfg.stores.iter().enumerate().map(|(slot, (_, sem))| {
        let sem = Arc::clone(sem);
        Box::pin(async move { (slot, sem.acquire_owned().await) })
    });
    tokio::select! {
        ((slot, permit), _, _) = futures_util::future::select_all(waits) => {
            permit.ok().map(|p| (slot, p))
        }
        _ = tokio::time::sleep_until(deadline) => None,
    }
}

/// Remember steps in flight at once: one for each 12.5 starts a second of `--rate`, no more than
/// the lineages or the stores' admission slots together. That is 12 at the 150 of a host that shares Starts
/// with the GPU demos, and every lineage from 450 up.
fn remember_slots(rate: u32, admission_slots: usize) -> usize {
    let by_rate = usize::try_from(u64::from(rate) * 2 / 25).unwrap_or(usize::MAX);
    by_rate.min(admission_slots).clamp(1, REMEMBER_COUNT)
}

/// How long a lineage whose step failed waits before its next one.
const REMEMBER_RETRY_AFTER: Duration = Duration::from_secs(1);

/// A lineage's turn in a step. Dropping it puts the lineage back in the launcher's queue, at the
/// back. It counts as failed until the step says otherwise, so a task that panics waits too.
struct RememberTurn {
    idx: usize,
    failed: bool,
    back: mpsc::UnboundedSender<(usize, bool)>,
}

impl Drop for RememberTurn {
    fn drop(&mut self) {
        let _ = self.back.send((self.idx, self.failed));
    }
}

/// The idle lineages, the one that has waited longest first.
struct RememberQueue {
    idle: VecDeque<(usize, tokio::time::Instant)>,
    back: mpsc::UnboundedSender<(usize, bool)>,
    returns: mpsc::UnboundedReceiver<(usize, bool)>,
}

impl RememberQueue {
    fn new() -> Self {
        let (back, returns) = mpsc::unbounded_channel();
        let now = tokio::time::Instant::now();
        RememberQueue {
            idle: (0..REMEMBER_COUNT).map(|idx| (idx, now)).collect(),
            back,
            returns,
        }
    }

    fn put_back(&mut self, (idx, failed): (usize, bool)) {
        let wait = if failed {
            REMEMBER_RETRY_AFTER
        } else {
            Duration::ZERO
        };
        self.idle
            .push_back((idx, tokio::time::Instant::now() + wait));
    }

    /// The longest-waiting lineage that may run, waiting for one until `deadline`.
    async fn next(&mut self, deadline: tokio::time::Instant) -> Option<RememberTurn> {
        loop {
            while let Ok(back) = self.returns.try_recv() {
                self.put_back(back);
            }
            let now = tokio::time::Instant::now();
            if let Some(at) = self.idle.iter().position(|&(_, from)| from <= now) {
                let (idx, _) = self.idle.remove(at)?;
                return Some(RememberTurn {
                    idx,
                    failed: true,
                    back: self.back.clone(),
                });
            }
            if now >= deadline {
                return None;
            }
            let until = self
                .idle
                .iter()
                .map(|&(_, from)| from)
                .fold(deadline, std::cmp::min);
            tokio::select! {
                Some(back) = self.returns.recv() => self.put_back(back),
                _ = tokio::time::sleep_until(until) => {}
            }
        }
    }
}

/// The most admission slots the stores share by default. On 192 cores 4 stores of 32 had the
/// highest rate; more slots raised only the time to ready (#2958).
pub const MAX_DEFAULT_SLOTS: usize = 128;

/// The admission slots all stores share when `--max-inflight-per-store` is not given, on a host
/// of `cpus` CPUs. A line through the two arm64 hosts measured with 4 stores: 80 slots had the
/// highest rate on 96 cores and 128 on 192 (#2958). It keeps [`MAX_DEFAULT_SLOTS`] past the
/// larger one, and falls no lower than 32 on a small host. No x86_64 host has been measured, so
/// one gets [`MAX_DEFAULT_SLOTS`].
fn default_slots(arch: &str, cpus: usize) -> usize {
    if arch == "aarch64" {
        (32 + cpus / 2).min(MAX_DEFAULT_SLOTS)
    } else {
        MAX_DEFAULT_SLOTS
    }
}

/// Admission slots of each of `stores` stores: `--max-inflight-per-store` if it is given, else
/// the store's share of `default`, rounded down so that the stores together stay within it. At
/// least 1, and within what a semaphore can hold.
fn store_slots(asked: Option<usize>, default: usize, stores: usize) -> usize {
    asked
        .unwrap_or_else(|| default / stores.max(1))
        .clamp(1, Semaphore::MAX_PERMITS)
}

/// Slots of the reaping pool: as many as the stores' admission slots together, within what a
/// semaphore can hold.
fn reaping_slots(stores: &[(PathBuf, Arc<Semaphore>)]) -> usize {
    stores
        .iter()
        .map(|(_, sem)| sem.available_permits())
        .fold(0, usize::saturating_add)
        .min(Semaphore::MAX_PERMITS)
}

/// Give a start's admission slot back once its answer is verified, holding a slot of the reaping
/// pool for its teardown instead: a slow reap then holds no admission, and the VMs alive at once
/// stay within the admission slots plus the reaping slots. The reaping slot is taken first, so a
/// full reaping pool keeps the admission slot until a reap finishes.
async fn hand_to_reaping(
    admission: OwnedSemaphorePermit,
    reaping: &Arc<Semaphore>,
) -> OwnedSemaphorePermit {
    let reap = Arc::clone(reaping)
        .acquire_owned()
        .await
        .expect("the reaping pool is never closed");
    drop(admission);
    reap
}

/// Compute the exact PONG unix second from the exact wire record fields so `TeardownGuard`,
/// `run_aggregator`, and the browser always agree on the same second bucket.
fn record_pong_sec(t_start_us: u64, rec: &VmRecord) -> u64 {
    let start_to_pong_us =
        u64::from(rec.d_ready_us) + u64::from(rec.d_ping_us) + u64::from(rec.d_pong_us);
    (t_start_us + start_to_pong_us) / 1_000_000
}

/// Launch one real clone VM via `fcvm snapshot run` (holding a pre-acquired store permit),
/// connect to its vsock port 5000, send `PING(nonce)`, verify `PONG(HMAC)` within `lease_ms`,
/// tear down, and return the measured `CompletedVm` (carrying its `TeardownGuard`).
/// The `fcvm snapshot run` of one start.
///
/// It runs with `FCVM_CGROUP_PARENT=none`, so the clone makes and removes no scope of its own,
/// and joins `cgroup`, one of the few lasting groups of `clone_cgroups`, when there is one.
/// Every scope is a directory under one parent, and at 512 starts in flight on a 192-core host
/// the mkdir and rmdir waits on that directory's lock (76 ms per start) and `cgroup_mutex`
/// (12 ms) cut the demo from 450.6 to 340.2 verified starts/s. A clone lives about a quarter of
/// a second. Its memory is counted in the group it joins, or without one in the demo's own
/// cgroup (on a fleet host, the agent's delegated unit); none of them sets a memory limit.
fn clone_command(
    fcvm_bin: &Path,
    snapshot: &str,
    vm_name: &str,
    vsock_dir: &Path,
    store_dir: &Path,
    cgroup: Option<&Path>,
) -> Command {
    let mut cmd = Command::new(fcvm_bin);
    cmd.args([
        "snapshot",
        "run",
        "--snapshot",
        snapshot,
        "--name",
        vm_name,
        "--no-dirty-tracking",
    ])
    .arg("--vsock-dir")
    .arg(vsock_dir)
    .env("FCVM_DATA_DIR", store_dir)
    .env(crate::cgroup::PARENT_ENV, "none")
    .env(
        crate::utils::EXIT_WITH_PARENT_ENV,
        std::process::id().to_string(),
    )
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .kill_on_drop(true);
    match cgroup {
        Some(cgroup) => cmd.env(crate::cgroup::JOIN_ENV, cgroup),
        None => cmd.env_remove(crate::cgroup::JOIN_ENV),
    };
    cmd
}

/// How many cgroups the clones are spread over.
const CLONE_CGROUPS: usize = 16;

/// Make the cgroups the clones are spread over, or none where this process may not (it is not
/// root, or the memory controller is off), which leaves the clones in this process's cgroup.
///
/// A clone's restore copies its write set (1,522 runs of 5,595 pages for this guest) with one
/// `madvise(MADV_POPULATE_WRITE)` a run, and each call ends by draining the CPU's batch of new
/// pages onto the LRU of the memory cgroup, under that LRU's lock. With every clone in one cgroup
/// that lock bounded the demo: 128 in flight on a 192-core host gave 842 verified starts a second
/// in one cgroup and 1,203 in 16. 60 processes doing only that copy on a 96-core host managed 615
/// a second in one cgroup, 2,241 in 4 and 3,697 in 12.
fn clone_cgroups() -> Vec<PathBuf> {
    let made = crate::cgroup::shared_groups(
        &crate::cgroup::Hierarchy::system(),
        "starts-clones",
        CLONE_CGROUPS,
    );
    made.unwrap_or_else(|e| {
        info!(reason = %format!("{e:#}"), "clones share this process's cgroup");
        Vec::new()
    })
}

#[allow(clippy::too_many_arguments)]
async fn execute_real_vm_cycle(
    engine: &Arc<SharedEngine>,
    cfg: &WorkerConfig,
    store_slot: usize,
    permit: OwnedSemaphorePermit,
    board_rev: u64,
    target: TileTarget,
    vm_seq: u32,
    nonce: u64,
    armed: bool,
) -> CompletedVm {
    let t0 = Instant::now();
    let t_start_us = unix_us_now();
    let lease_deadline = t0 + Duration::from_millis(cfg.lease_ms);
    let host_idx = store_slot as u8;
    let (store_dir, _) = &cfg.stores[store_slot];

    let color_rgb =
        ((u32::from(target.r)) << 16) | ((u32::from(target.g)) << 8) | u32::from(target.b);
    let req = GuestReq::ping(nonce, u64::from(vm_seq), color_rgb, target.glyph);

    // Non-KVM direct Unix socket path for deterministic local/CI end-to-end tests.
    if let Some(sim_sock) = &cfg.sim_unix_sock {
        let t_ready = Instant::now();
        let mut beat_target: Option<u64> = None;
        if armed {
            let now_us = unix_us_now();
            let target_us = next_beat_target_us(now_us, BEAT_PERIOD_US);
            let wait = Duration::from_micros(target_us.saturating_sub(now_us));
            let remaining = lease_deadline.saturating_duration_since(Instant::now());
            if wait < remaining {
                tokio::time::sleep(wait).await;
                beat_target = Some(target_us);
            }
        }
        let t_ping = Instant::now();
        let remaining = lease_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, host_idx, nonce),
            );
        }
        let res = unix_guest_rpc(sim_sock, req, remaining).await;
        let t_pong = Instant::now();
        if t_pong > lease_deadline {
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, host_idx, nonce),
            );
        }
        return match res {
            Ok(reply) if reply.op == REPLY_PONG && reply.verify_mac(&cfg.guest_key, nonce) => {
                let ready_us = t_ready.duration_since(t0).as_micros().min(u32::MAX as u128) as u32;
                let ping_wait_us = t_ping
                    .duration_since(t_ready)
                    .as_micros()
                    .min(u32::MAX as u128) as u32;
                let pong_us = t_pong
                    .duration_since(t_ping)
                    .as_micros()
                    .min(u32::MAX as u128) as u32;
                let beat_armed_ok = beat_target.is_some();
                let t_pong_us =
                    t_start_us + u64::from(ready_us) + u64::from(ping_wait_us) + u64::from(pong_us);
                let beat_err_us = beat_target.map(|bt| {
                    (t_pong_us as i64 - bt as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32
                });
                let rec = VmRecord {
                    tile: target.tile,
                    r: ((reply.color_rgb >> 16) & 0xff) as u8,
                    g: ((reply.color_rgb >> 8) & 0xff) as u8,
                    b: (reply.color_rgb & 0xff) as u8,
                    glyph: reply.glyph,
                    host_idx,
                    flags: REC_FLAG_VERIFIED_MAC
                        | if beat_armed_ok {
                            REC_FLAG_BEAT_ARMED
                        } else {
                            0
                        },
                    vm_seq,
                    gen: reply.gen.max(1),
                    t_start_du: 0,
                    d_ready_us: ready_us,
                    d_ping_us: ping_wait_us,
                    d_pong_us: pong_us,
                    d_gone_us: 10,
                    mac_tag: reply.mac_tag(),
                    nonce_lo: nonce as u32,
                };
                let guard = engine.begin_teardown(record_pong_sec(t_start_us, &rec));
                CompletedVm {
                    t_start_us,
                    board_rev,
                    beat_err_us,
                    rec,
                    _teardown_guard: Some(guard),
                }
            }
            _ => CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, host_idx, nonce),
            ),
        };
    }

    let Some(snapshot) = &cfg.snapshot else {
        return CompletedVm::failed(
            t_start_us,
            board_rev,
            failed_record(target, vm_seq, host_idx, nonce),
        );
    };

    let Ok(vsock_tmp) = tempfile::tempdir() else {
        return CompletedVm::failed(
            t_start_us,
            board_rev,
            failed_record(target, vm_seq, host_idx, nonce),
        );
    };
    let vsock_sock = vsock_tmp.path().join("vsock.sock");
    let vm_name = format!("starts-{vm_seq}");

    let mut cmd = clone_command(
        &cfg.fcvm_bin,
        snapshot,
        &vm_name,
        vsock_tmp.path(),
        store_dir,
        cfg.clone_cgroup(vm_seq),
    );

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            debug!(%e, "failed to spawn fcvm snapshot run");
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, host_idx, nonce),
            );
        }
    };

    // Wait for vsock.sock to appear, optionally hold warm until the next musical beat when
    // `armed`, and exchange PING -> PONG within `lease_deadline`.
    let beat_period = if armed { Some(BEAT_PERIOD_US) } else { None };
    let mut verified_reply: Option<(GuestReply, Instant, Instant, Instant, Option<u64>)> = None;
    loop {
        let remaining = lease_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        if vsock_sock.exists() {
            let connect_budget = remaining.min(Duration::from_millis(250));
            match vsock_guest_rpc_beat_timed(
                &vsock_sock,
                GUEST_VSOCK_PORT,
                req,
                connect_budget,
                lease_deadline,
                beat_period,
            )
            .await
            {
                Ok((reply, t_ready, t_ping, t_pong, beat_target))
                    if t_pong <= lease_deadline
                        && reply.op == REPLY_PONG
                        && reply.verify_mac(&cfg.guest_key, nonce) =>
                {
                    verified_reply = Some((reply, t_ready, t_ping, t_pong, beat_target));
                    break;
                }
                Ok(_) => break,
                Err(_) => {
                    let sleep_for = lease_deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(2));
                    if sleep_for.is_zero() {
                        break;
                    }
                    tokio::time::sleep(sleep_for).await;
                }
            }
        } else {
            let sleep_for = remaining.min(Duration::from_millis(2));
            tokio::time::sleep(sleep_for).await;
        }
    }

    // Arm the teardown guard BEFORE reaping using the exact wire-field PONG second.
    let mut verified_rec_and_guard =
        verified_reply.map(|(reply, t_ready, t_ping, t_pong, beat_target)| {
            let ready_us = t_ready.duration_since(t0).as_micros().min(u32::MAX as u128) as u32;
            let ping_wait_us = t_ping
                .duration_since(t_ready)
                .as_micros()
                .min(u32::MAX as u128) as u32;
            let pong_us = t_pong
                .duration_since(t_ping)
                .as_micros()
                .min(u32::MAX as u128) as u32;
            let beat_armed_ok = beat_target.is_some();
            let t_pong_us =
                t_start_us + u64::from(ready_us) + u64::from(ping_wait_us) + u64::from(pong_us);
            let beat_err_us = beat_target.map(|bt| {
                (t_pong_us as i64 - bt as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32
            });
            let rec = VmRecord {
                tile: target.tile,
                r: ((reply.color_rgb >> 16) & 0xff) as u8,
                g: ((reply.color_rgb >> 8) & 0xff) as u8,
                b: (reply.color_rgb & 0xff) as u8,
                glyph: reply.glyph,
                host_idx,
                flags: REC_FLAG_VERIFIED_MAC
                    | if beat_armed_ok {
                        REC_FLAG_BEAT_ARMED
                    } else {
                        0
                    },
                vm_seq,
                gen: reply.gen.max(1),
                t_start_du: 0,
                d_ready_us: ready_us,
                d_ping_us: ping_wait_us,
                d_pong_us: pong_us,
                d_gone_us: 0,
                mac_tag: reply.mac_tag(),
                nonce_lo: nonce as u32,
            };
            let guard = engine.begin_teardown(record_pong_sec(t_start_us, &rec));
            (rec, beat_err_us, t_pong, guard)
        });

    // A verified start's admission slot covers launch to answer, and its teardown runs on a
    // reaping slot. A start that failed or expired keeps its slot and is torn down at once.
    let _slot = if verified_rec_and_guard.is_some() {
        hand_to_reaping(permit, &cfg.reaping).await
    } else {
        permit
    };
    // Separate bounded reaping grace period (SIGTERM -> SIGKILL).
    terminate_and_reap(&mut child, EPHEMERAL_REAP_GRACE).await;
    let t_gone = Instant::now();

    match verified_rec_and_guard.take() {
        Some((mut rec, beat_err_us, t_pong, guard)) => {
            rec.d_gone_us = t_gone
                .duration_since(t_pong)
                .as_micros()
                .min(u32::MAX as u128) as u32;
            CompletedVm {
                t_start_us,
                board_rev,
                beat_err_us,
                rec,
                _teardown_guard: Some(guard),
            }
        }
        None => CompletedVm::failed(
            t_start_us,
            board_rev,
            failed_record(target, vm_seq, host_idx, nonce),
        ),
    }
}

fn failed_record(target: TileTarget, vm_seq: u32, host_idx: u8, nonce: u64) -> VmRecord {
    VmRecord {
        tile: target.tile,
        r: target.r,
        g: target.g,
        b: target.b,
        glyph: target.glyph,
        host_idx,
        flags: REC_FLAG_FAILED,
        vm_seq,
        gen: 0,
        t_start_du: 0,
        d_ready_us: 0,
        d_ping_us: 0,
        d_pong_us: 0,
        d_gone_us: 0,
        mac_tag: 0,
        nonce_lo: nonce as u32,
    }
}

struct SecBucket {
    verified: u32,
    failed: u32,
    digest: Digest64,
    latencies: Vec<u32>,
    pong_rtts: Vec<u32>,
    beat_errs: Vec<i32>,
}

impl SecBucket {
    fn new() -> Self {
        Self {
            verified: 0,
            failed: 0,
            digest: Digest64::new(),
            latencies: Vec::with_capacity(256),
            pong_rtts: Vec::with_capacity(256),
            beat_errs: Vec::new(),
        }
    }

    fn into_summary(mut self, sec_unix: u64, active_hosts: u16, scene_id: u16) -> SecondSummary {
        let pct_u32 = |v: &mut Vec<u32>, q: f64| -> u32 {
            if v.is_empty() {
                return 0;
            }
            v.sort_unstable();
            let idx = ((v.len() as f64) * q).floor() as usize;
            v[idx.min(v.len() - 1)]
        };
        let pct_i32_abs = |v: &mut Vec<i32>, q: f64| -> i32 {
            if v.is_empty() {
                return 0;
            }
            v.sort_unstable_by_key(|x| x.unsigned_abs());
            let idx = ((v.len() as f64) * q).floor() as usize;
            v[idx.min(v.len() - 1)]
        };
        SecondSummary {
            sec_unix,
            verified_count: self.verified,
            failed_count: self.failed,
            p50_start_to_pong_us: pct_u32(&mut self.latencies, 0.5),
            p99_start_to_pong_us: pct_u32(&mut self.latencies, 0.99),
            p50_pong_rtt_us: pct_u32(&mut self.pong_rtts, 0.5),
            beat_err_p50_us: pct_i32_abs(&mut self.beat_errs, 0.5),
            beat_err_p99_us: pct_i32_abs(&mut self.beat_errs, 0.99),
            digest_fnv64: self.digest.finish(),
            active_hosts,
            scene_id,
        }
    }
}

/// 20 Hz aggregator: drains completed `CompletedVm`s into `FSTR` v1 `TICK` frames, releases each
/// record's `TeardownGuard` ONLY AFTER accounting for it, and emits strictly-ordered 1 Hz
/// `SECOND_SUMMARY` frames AFTER every tick carrying records for that second.
async fn run_aggregator(engine: Arc<SharedEngine>, mut rx: mpsc::Receiver<CompletedVm>) {
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut buckets: BTreeMap<u64, SecBucket> = BTreeMap::new();
    let mut last_emitted_sec: u64 = (unix_us_now() / 1_000_000).saturating_sub(2);
    const SUMMARY_GRACE_US: u64 = 200_000;

    loop {
        tick.tick().await;
        let base_us = unix_us_now();
        let wall_sec = base_us / 1_000_000;
        let open_fail_sec = wall_sec.max(last_emitted_sec + 1);

        let mut batch: Vec<VmRecord> = Vec::new();
        let mut rx_drained = true;
        // Serialize board_rev read, receipt classification, server-board PONG ordering, keyframe
        // snapshotting, AND in-memory broadcast enqueue under `board_state` so:
        // 1. A transition can never publish superseded pixels in its transition keyframe.
        // 2. Receipts losing per-tile PONG ordering get REC_FLAG_STALE_BOARD before digest/audit/Tick.
        // 3. `subscribe_with_keyframe()` is strictly ordered with every broadcast Keyframe/Tick.
        let (mode, scene_id) = {
            let mut st = engine.board_state.lock().unwrap();
            let mut audit = engine.audit_by_sec.lock().unwrap();
            let cur_board_rev = st.rev;
            let mode = st.mode;
            let scene_id = st.scene_id;
            while let Ok(done) = rx.try_recv() {
                let mut rec = done.rec;
                rec.t_start_du = (done.t_start_us as i64 - base_us as i64)
                    .clamp(i32::MIN as i64, i32::MAX as i64)
                    as i32;
                let verified_ok =
                    (rec.flags & REC_FLAG_VERIFIED_MAC) != 0 && (rec.flags & REC_FLAG_FAILED) == 0;
                if verified_ok {
                    let start_to_pong_us = u64::from(rec.d_ready_us)
                        + u64::from(rec.d_ping_us)
                        + u64::from(rec.d_pong_us);
                    let t_pong_us =
                        (base_us as i64 + i64::from(rec.t_start_du) + start_to_pong_us as i64)
                            .max(0) as u64;
                    if done.board_rev != cur_board_rev {
                        rec.flags |= REC_FLAG_STALE_BOARD;
                    } else if (rec.tile as usize) < BOARD_TILES {
                        let tile_idx = rec.tile as usize;
                        let order = (t_pong_us, rec.vm_seq);
                        if order >= st.tile_order[tile_idx] {
                            st.tile_order[tile_idx] = order;
                            let o = tile_idx * 4;
                            st.board[o] = rec.r;
                            st.board[o + 1] = rec.g;
                            st.board[o + 2] = rec.b;
                            st.board[o + 3] = rec.glyph;
                        } else {
                            // Keep older receipt in digest/audit/Tick, marked non-painting so
                            // newly hydrated or reconnecting viewers never paint it over newer state.
                            rec.flags |= REC_FLAG_STALE_BOARD;
                        }
                    }
                    let rec_sec = t_pong_us / 1_000_000;
                    // Only insert into still-open buckets; TeardownGuard guarantees verified
                    // records arrive before their bucket closes.
                    if rec_sec > last_emitted_sec {
                        let bucket = buckets.entry(rec_sec).or_insert_with(SecBucket::new);
                        bucket.verified += 1;
                        bucket.digest.update_record(&rec);
                        bucket
                            .latencies
                            .push(start_to_pong_us.min(u32::MAX as u64) as u32);
                        bucket.pong_rtts.push(rec.d_pong_us);
                        if let Some(err) = done.beat_err_us {
                            bucket.beat_errs.push(err);
                        }
                    }
                    let audit_bucket = audit.entry(rec_sec).or_default();
                    audit_bucket.push(rec);
                    while audit.len() > 15 {
                        if let Some(oldest) = audit.keys().next().copied() {
                            audit.remove(&oldest);
                        }
                    }
                } else {
                    // Bucket delayed failures by completion second (always open) so a timed-out
                    // start never recreates an already-closed second bucket.
                    let bucket = buckets.entry(open_fail_sec).or_insert_with(SecBucket::new);
                    bucket.failed += 1;
                }
                batch.push(rec);
                // Explicitly drop `done` (and its TeardownGuard) ONLY AFTER accounting into
                // `buckets` above.
                drop(done);
                if batch.len() >= 256 {
                    rx_drained = false;
                    break;
                }
            }
            drop(audit);
            let flags = engine.stream_flags();
            if std::mem::take(&mut st.keyframe_dirty) {
                let frame = StreamFrame {
                    mode,
                    flags,
                    seq: engine.seq.fetch_add(1, Ordering::Relaxed),
                    base_us,
                    payload: StreamPayload::Keyframe {
                        cols: BOARD_COLS,
                        rows: BOARD_ROWS,
                        scene_id,
                        board: st.board.clone(),
                        lineages: st.lineages.clone(),
                    },
                };
                let _ = engine.tx.send(Arc::new(frame.encode()));
            }
            if !batch.is_empty() {
                let frame = StreamFrame {
                    mode,
                    flags,
                    seq: engine.seq.fetch_add(1, Ordering::Relaxed),
                    base_us,
                    payload: StreamPayload::Tick(batch),
                };
                let _ = engine.tx.send(Arc::new(frame.encode()));
            }
            (mode, scene_id)
        };

        let mut pending_summaries: Vec<SecondSummary> = Vec::new();
        if rx_drained {
            let close_up_to = base_us
                .saturating_sub(SUMMARY_GRACE_US)
                .checked_div(1_000_000)
                .unwrap_or(0)
                .saturating_sub(1);
            let next_start = last_emitted_sec + 1;
            for sec in next_start..=close_up_to {
                if engine.has_active_teardown_at_or_before(sec) {
                    break;
                }
                let bucket = buckets.remove(&sec).unwrap_or_else(SecBucket::new);
                pending_summaries.push(bucket.into_summary(sec, engine.active_hosts, scene_id));
                last_emitted_sec = sec;
            }
        }

        let flags = engine.stream_flags();
        for summary in pending_summaries {
            let frame = StreamFrame {
                mode,
                flags,
                seq: engine.seq.fetch_add(1, Ordering::Relaxed),
                base_us,
                payload: StreamPayload::SecondSummary(summary),
            };
            let _ = engine.tx.send(Arc::new(frame.encode()));
        }
    }
}

/// A flap whose start has not come back.
struct InFlight(Arc<Vec<AtomicBool>>, usize);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0[self.1].store(false, Ordering::Relaxed);
    }
}

/// Per-session Show delta tracker so returning to Show (including Paint `scene_id == 4`) after
/// visiting another mode discards stale queued deltas and recomputes fresh deltas against the
/// current board, and unmet Paint deltas remain retryable (bounded to `MAX_PAINT_RETRIES`).
struct ShowSessionState {
    last_show_rev: u64,
    last_scene_id: u16,
    show_step: u32,
    last_advance: Instant,
    pending: VecDeque<TileTarget>,
    /// Full board: viewers' colors waiting, apart from the wave, and whether the last start took
    /// one.
    dabs: VecDeque<TileTarget>,
    dabbed_last: bool,
    paint_desired: HashMap<u16, (TileTarget, u8)>,
    paint_in_flight: HashSet<u16>,
    /// Full board: the flaps in flight.
    flying: Arc<Vec<AtomicBool>>,
    /// What each flap was last sent to show.
    sent: Vec<[u8; 4]>,
}

impl ShowSessionState {
    fn new() -> Self {
        Self {
            last_show_rev: 0,
            last_scene_id: u16::MAX,
            show_step: 0,
            last_advance: Instant::now(),
            pending: VecDeque::new(),
            dabs: VecDeque::new(),
            dabbed_last: false,
            paint_desired: HashMap::new(),
            paint_in_flight: HashSet::new(),
            flying: Arc::new((0..BOARD_TILES).map(|_| AtomicBool::new(false)).collect()),
            sent: vec![[0; 4]; BOARD_TILES],
        }
    }

    fn enqueue_paint(&mut self, target: TileTarget) {
        self.paint_desired.insert(target.tile, (target, 0));
        if !self.paint_in_flight.contains(&target.tile)
            && !self.pending.iter().any(|p| p.tile == target.tile)
        {
            if self.pending.len() >= SHOW_PENDING_CAP {
                self.pending.pop_front();
            }
            self.pending.push_back(target);
        }
    }

    fn record_paint_outcome(
        &mut self,
        board_rev: u64,
        tile: u16,
        rgb_glyph: (u8, u8, u8, u8),
        ok: bool,
    ) {
        if board_rev != self.last_show_rev || self.last_scene_id != 4 {
            return;
        }
        self.paint_in_flight.remove(&tile);
        let Some((desired, retries)) = self.paint_desired.get_mut(&tile).copied() else {
            return;
        };
        let desired_key = (desired.r, desired.g, desired.b, desired.glyph);
        if ok {
            if desired_key == rgb_glyph {
                self.paint_desired.remove(&tile);
            } else if !self.pending.iter().any(|p| p.tile == tile) {
                self.pending.push_back(desired);
            }
        } else {
            let next_retries = retries.saturating_add(1);
            if next_retries < MAX_PAINT_RETRIES {
                self.paint_desired.insert(tile, (desired, next_retries));
                if !self.pending.iter().any(|p| p.tile == tile) {
                    if self.pending.len() >= SHOW_PENDING_CAP {
                        self.pending.pop_front();
                    }
                    self.pending.push_back(desired);
                }
            } else {
                self.paint_desired.remove(&tile);
            }
        }
    }

    fn pop_next(&mut self, is_paint: bool) -> Option<TileTarget> {
        while let Some(target) = self.pending.pop_front() {
            if !is_paint {
                return Some(target);
            }
            if self.paint_in_flight.contains(&target.tile) {
                continue;
            }
            let Some(&(latest, _)) = self.paint_desired.get(&target.tile) else {
                continue;
            };
            self.paint_in_flight.insert(latest.tile);
            return Some(latest);
        }
        None
    }

    /// Full board: queue viewers' colors, up to a board of them; the rest are dropped.
    fn dab(&mut self, dabs: impl IntoIterator<Item = TileTarget>) {
        for dab in dabs {
            let waiting = self.dabs.iter().position(|queued| queued.tile == dab.tile);
            match waiting {
                Some(at) => self.dabs[at] = dab,
                None if self.dabs.len() < BOARD_TILES => self.dabs.push_back(dab),
                None => {}
            }
        }
    }

    /// Full board's flaps waiting for a start.
    #[cfg(test)]
    fn queued(&self) -> usize {
        self.pending.len() + self.dabs.len()
    }

    /// Full board's next flap: a viewer's color or the wave's, by turns while both wait, so that
    /// dabs cannot stop the wave however fast they come. The flap is busy until the returned
    /// guard is dropped. A busy one is passed over rather than waited for, so that an older start
    /// cannot answer after a newer one and leave the older colour.
    fn pop_wave(&mut self) -> Option<(TileTarget, InFlight)> {
        let ready = |q: &VecDeque<TileTarget>| q.iter().position(|p| !self.is_flying(p.tile));
        let target = match (ready(&self.dabs), ready(&self.pending)) {
            (Some(dab), wave) if wave.is_none() || !self.dabbed_last => {
                self.dabbed_last = true;
                self.dabs.remove(dab)?
            }
            (_, Some(wave)) => {
                self.dabbed_last = false;
                self.pending.remove(wave)?
            }
            _ => return None,
        };
        let tile = usize::from(target.tile);
        self.sent[tile] = [target.r, target.g, target.b, target.glyph];
        self.flying[tile].store(true, Ordering::Relaxed);
        Some((target, InFlight(Arc::clone(&self.flying), tile)))
    }

    fn is_flying(&self, tile: u16) -> bool {
        self.flying[usize::from(tile)].load(Ordering::Relaxed)
    }

    /// Queue Full board's frame for `show_step`, all its flaps in the order the wave crosses the
    /// board. The diff of the other scenes would not do: the board lags what is in flight.
    fn push_wave(&mut self) {
        let frame = render_scene_frame(FULL_BOARD_SCENE, self.show_step);
        for tile in wave_order() {
            let o = usize::from(tile) * 4;
            self.pending.push_back(TileTarget {
                tile,
                r: frame[o],
                g: frame[o + 1],
                b: frame[o + 2],
                glyph: frame[o + 3],
            });
        }
    }

    fn refresh(
        &mut self,
        clock_ms: u64,
        board_rev: u64,
        scene_id: u16,
        cur_board: &[u8],
        min_pending: usize,
    ) {
        let now = Instant::now();
        self.refresh_at(now, clock_ms, board_rev, scene_id, cur_board, min_pending);
    }

    fn refresh_at(
        &mut self,
        now: Instant,
        clock_ms: u64,
        board_rev: u64,
        scene_id: u16,
        cur_board: &[u8],
        min_pending: usize,
    ) {
        // New Year's step is the clock's, as the place in its song is on every page, so that the
        // song ticks with the numbers. Half a tick ahead: a step is taken at the tick nearest it.
        let by_clock = (scene_id == NEW_YEAR_SCENE).then(|| {
            let steps =
                (clock_ms + LAUNCH_TICK.as_millis() as u64 / 2) / SCENE_STEP.as_millis() as u64;
            (steps % u64::from(NEW_YEAR_STEPS)) as u32
        });
        if board_rev != self.last_show_rev || scene_id != self.last_scene_id {
            self.last_show_rev = board_rev;
            self.last_scene_id = scene_id;
            self.show_step = by_clock.unwrap_or(0);
            self.pending.clear();
            self.dabs.clear();
            self.paint_desired.clear();
            self.paint_in_flight.clear();
            if scene_id == FULL_BOARD_SCENE {
                self.push_wave();
                return;
            }
            let target_buf = render_scene_frame(scene_id, self.show_step);
            for d in diff_board_frames(cur_board, &target_buf) {
                if self.pending.len() >= SHOW_PENDING_CAP {
                    break;
                }
                let target = TileTarget {
                    tile: d.tile,
                    r: d.r,
                    g: d.g,
                    b: d.b,
                    glyph: d.glyph,
                };
                if scene_id == 4 {
                    self.enqueue_paint(target);
                } else {
                    self.pending.push_back(target);
                }
            }
            self.last_advance = now;
        } else if scene_id == FULL_BOARD_SCENE {
            // The next frame is queued before this one runs out, with no pause between frames.
            let ready = self.pending.iter().filter(|p| !self.is_flying(p.tile));
            if ready.count() < min_pending.max(1) {
                // What is left of this frame is for busy flaps, and the next one has them.
                let flying = Arc::clone(&self.flying);
                self.pending
                    .retain(|p| !flying[usize::from(p.tile)].load(Ordering::Relaxed));
                self.show_step = self.show_step.wrapping_add(1);
                self.push_wave();
            }
        } else if scene_id != 4
            && (by_clock.is_some_and(|step| step != self.show_step)
                || self.pending.len() < min_pending
                    && now + LAUNCH_TICK / 2 >= self.last_advance + SCENE_STEP)
        {
            self.show_step = by_clock.unwrap_or(self.show_step.wrapping_add(1));
            // Counted from when the step was due, so that a tick a little early or late moves no
            // later step. A host that needed longer for this one goes on from now.
            let due = self.last_advance + SCENE_STEP;
            self.last_advance = if now < due + LAUNCH_TICK / 2 {
                due
            } else {
                now
            };
            let target_buf = render_scene_frame(scene_id, self.show_step);
            let mut changed = diff_board_frames(cur_board, &target_buf);
            if by_clock.is_some() {
                // What a slow host still had to flip is in this too. The number goes first, then
                // the greeting; the sparkles start lower at each step, so that none of the board
                // goes without. A flap in flight, up to a beat with music on, waits for a step
                // after it has landed. A number's does not: a count lands whole on its beat, and
                // it is queued up to half a tick before the beat that lands the flaps before it,
                // so such a flap stays queued and goes as soon as it has landed.
                self.pending.clear();
                let rank = |d: &fleet_starts::scenes::TileDelta| {
                    let tile = usize::from(d.tile);
                    new_year_rank(d.r, d.glyph)
                        .min(new_year_rank(cur_board[tile * 4], cur_board[tile * 4 + 3]))
                };
                changed.retain(|d| {
                    let sent = || self.sent[usize::from(d.tile)] == [d.r, d.g, d.b, d.glyph];
                    !self.is_flying(d.tile) || rank(d) == 0 && !sent()
                });
                let first = self.show_step as usize * 280 % BOARD_TILES;
                changed.sort_by_key(|d| {
                    (
                        rank(d),
                        (usize::from(d.tile) + BOARD_TILES - first) % BOARD_TILES,
                    )
                });
            }
            for d in changed {
                if self.pending.len() >= SHOW_PENDING_CAP {
                    break;
                }
                self.pending.push_back(TileTarget {
                    tile: d.tile,
                    r: d.r,
                    g: d.g,
                    b: d.b,
                    glyph: d.glyph,
                });
            }
        }
    }
}

/// The launcher's pacing tick: each tick grants `rate / 20` starts.
const LAUNCH_TICK: Duration = Duration::from_millis(50);

/// The time between two steps of a Show scene, on a host that starts a step's VMs in less.
const SCENE_STEP: Duration = Duration::from_millis(200);

/// Paced launcher dispatching `rate` starts/s across all configured stores in Ping and Show
/// modes (acquiring admission credits BEFORE spawning tasks), and driving serialized stateful
/// `RESTORE -> GET -> SET -> SNAPSHOT --stop` lineages in Remember mode.
async fn run_launcher(
    engine: Arc<SharedEngine>,
    cfg: Arc<WorkerConfig>,
    rate: u32,
    idle_pause: bool,
    tx: mpsc::Sender<CompletedVm>,
) {
    let rate = rate.max(1);
    let mut tick = tokio::time::interval(LAUNCH_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut sweep_tile: u16 = 0;
    let mut store_rr: usize = 0;
    let mut frac_accum: u32 = 0;
    let mut show_state = ShowSessionState::new();
    let base_snap = cfg
        .snapshot
        .clone()
        .unwrap_or_else(|| "starts-base".to_string());
    let remember_lineages: Vec<Arc<tokio::sync::Mutex<RememberLineage>>> = (0..REMEMBER_COUNT)
        .map(|i| {
            let (r, g, b) = PALETTE[i % PALETTE.len()];
            Arc::new(tokio::sync::Mutex::new(RememberLineage {
                idx: i,
                tile: remember_tile_index(i),
                snapshot_tag: base_snap.clone(),
                base_tag: base_snap.clone(),
                gen: 0,
                r,
                g,
                b,
                disk_persisted: false,
                chosen: false,
                chain: CHAIN_ZERO,
                last_pid: 0,
                prev_pid: 0,
                sim_checkpoint: None,
                #[cfg(test)]
                sim_drop_next_set_reply: false,
            }))
        })
        .collect();

    let mut tile_counts = vec![0u16; BOARD_TILES];
    let mut remember_queue = RememberQueue::new();

    loop {
        tick.tick().await;
        if idle_pause && engine.tx.receiver_count() == 0 {
            continue;
        }
        let (mode, scene_id, board_rev) = engine.mode_scene_rev();
        let count = tick_dispatch_count(rate, &mut frac_accum);

        match mode {
            StartsMode::Ping => {
                let tick_end = tokio::time::Instant::now() + LAUNCH_TICK;
                for _ in 0..count {
                    // Acquire admission credit BEFORE spawning so overload drops opportunities
                    // instead of building an unbounded queue of sleeping tasks. A slot given back
                    // before the tick ends is used at once.
                    let Some((store_slot, permit)) =
                        acquire_store_permit_until(&cfg, &mut store_rr, tick_end).await
                    else {
                        break;
                    };
                    let injected = engine.injected_tiles.lock().unwrap().pop_front();
                    let vm_seq = engine.vm_seq.fetch_add(1, Ordering::Relaxed);
                    let target = injected.unwrap_or_else(|| {
                        let tile = sweep_tile;
                        sweep_tile = (sweep_tile + 1) % (BOARD_TILES as u16);
                        let col = tile % BOARD_COLS;
                        let row = tile / BOARD_COLS;
                        let wave =
                            ((vm_seq as usize / 200) + (col as usize / 6) + (row as usize / 5))
                                % PING_PALETTE.len();
                        let (r, g, b) = PING_PALETTE[wave];
                        let tc = &mut tile_counts[usize::from(tile)];
                        *tc = (*tc + 1) % 10;
                        let glyph = b'0' + (*tc as u8);
                        TileTarget {
                            tile,
                            r,
                            g,
                            b,
                            glyph,
                        }
                    });
                    let nonce = engine.next_nonce();
                    let cfg_c = Arc::clone(&cfg);
                    let engine_c = Arc::clone(&engine);
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        let done = execute_real_vm_cycle(
                            &engine_c, &cfg_c, store_slot, permit, board_rev, target, vm_seq,
                            nonce, false,
                        )
                        .await;
                        let _ = tx_c.send(done).await;
                    });
                }
            }
            StartsMode::Show => {
                let is_paint = scene_id == 4;
                let full_board = scene_id == FULL_BOARD_SCENE;
                let armed =
                    engine.audio_sync.load(Ordering::Relaxed) && MUSIC_SCENES.contains(&scene_id);
                let cur = engine.board_copy();
                let clock_ms = scene_clock_ms(unix_us_now(), armed);
                show_state.refresh(clock_ms, board_rev, scene_id, &cur, count as usize);
                {
                    let mut outcomes = engine.paint_outcomes.lock().unwrap();
                    while let Some(o) = outcomes.pop_front() {
                        show_state.record_paint_outcome(o.board_rev, o.tile, o.rgb_glyph, o.ok);
                    }
                }
                {
                    let mut q = engine.injected_tiles.lock().unwrap();
                    if full_board {
                        show_state.dab(q.drain(..));
                    }
                    while let Some(t) = q.pop_front() {
                        if is_paint {
                            show_state.enqueue_paint(t);
                        } else {
                            if show_state.pending.len() >= SHOW_PENDING_CAP {
                                show_state.pending.pop_front();
                            }
                            show_state.pending.push_back(t);
                        }
                    }
                }
                // Full board has a next flap whenever it has a slot, as Ping does.
                let dispatch = if full_board {
                    count as usize
                } else {
                    show_state.pending.len().min(count as usize)
                };
                let tick_end = tokio::time::Instant::now() + LAUNCH_TICK;
                for _ in 0..dispatch {
                    // Acquire credit BEFORE popping from `show_state.pending` so overloaded ticks
                    // leave remaining scene deltas queued instead of spawning waiting tasks.
                    let slot = if full_board {
                        acquire_store_permit_until(&cfg, &mut store_rr, tick_end).await
                    } else {
                        try_acquire_store_permit(&cfg, &mut store_rr)
                    };
                    let Some((store_slot, permit)) = slot else {
                        break;
                    };
                    let next = if full_board || scene_id == NEW_YEAR_SCENE {
                        show_state.pop_wave().map(|(t, flying)| (t, Some(flying)))
                    } else {
                        show_state.pop_next(is_paint).map(|t| (t, None))
                    };
                    let Some((target, flying)) = next else {
                        drop(permit);
                        break;
                    };
                    let vm_seq = engine.vm_seq.fetch_add(1, Ordering::Relaxed);
                    let nonce = engine.next_nonce();
                    let cfg_c = Arc::clone(&cfg);
                    let engine_c = Arc::clone(&engine);
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        let done = execute_real_vm_cycle(
                            &engine_c, &cfg_c, store_slot, permit, board_rev, target, vm_seq,
                            nonce, armed,
                        )
                        .await;
                        drop(flying);
                        if is_paint {
                            let ok = (done.rec.flags & REC_FLAG_VERIFIED_MAC) != 0
                                && (done.rec.flags & REC_FLAG_FAILED) == 0;
                            engine_c.record_paint_outcome(
                                board_rev,
                                target.tile,
                                (target.r, target.g, target.b, target.glyph),
                                ok,
                            );
                        }
                        let _ = tx_c.send(done).await;
                    });
                }
            }
            StartsMode::Remember => {
                let persist_disk = engine.ram_disk.load(Ordering::Relaxed);
                // Colours still queued were dabbed on Show's flaps, not given to a card.
                engine.injected_tiles.lock().unwrap().clear();
                // Every idle lineage starts while there is a slot, and the next one as soon as a
                // slot or a lineage is free before the tick ends.
                let tick_end = tokio::time::Instant::now() + LAUNCH_TICK;
                for _ in 0..count {
                    let permit = tokio::select! {
                        biased;
                        permit = cfg.remember_sem.clone().acquire_owned() => permit,
                        _ = tokio::time::sleep_until(tick_end) => break,
                    };
                    let Ok(permit) = permit else {
                        break;
                    };
                    let Some(mut turn) = remember_queue.next(tick_end).await else {
                        break;
                    };
                    let Ok(lin_guard) = remember_lineages[turn.idx].clone().try_lock_owned() else {
                        continue;
                    };
                    let vm_seq = engine.vm_seq.fetch_add(1, Ordering::Relaxed);
                    let nonce_get = engine.next_nonce();
                    let nonce_set = engine.next_nonce();
                    let cfg_c = Arc::clone(&cfg);
                    let tx_c = tx.clone();
                    let engine_c = Arc::clone(&engine);
                    tokio::spawn(async move {
                        let done = execute_remember_step(
                            &engine_c,
                            &cfg_c,
                            permit,
                            lin_guard,
                            board_rev,
                            vm_seq,
                            nonce_get,
                            nonce_set,
                            persist_disk,
                        )
                        .await;
                        turn.failed = done.rec.flags & REC_FLAG_FAILED != 0;
                        drop(turn);
                        let _ = tx_c.send(done).await;
                    });
                }
            }
        }
    }
}

/// Committed RAM + optional disk state for a simulated Remember lineage so each attempt stages
/// `GET`/`SET` against a disposable copy and commits only after the `SET` reply passes validation.
#[derive(Clone)]
struct SimRememberCheckpoint {
    state: GuestState,
    disk_bytes: Option<Vec<u8>>,
}

/// Disposable per-attempt simulated Unix guest server (used only when `--sim-unix-sock` is set).
/// Dropping it without committing discards staged RAM and disk mutations so generation `N`
/// remains retryable after any missing, late, or invalid `SET` reply.
struct SimRememberGuest {
    _dir: tempfile::TempDir,
    sock_path: PathBuf,
    state_file: PathBuf,
    state: Arc<Mutex<GuestState>>,
    task: tokio::task::JoinHandle<()>,
}

impl SimRememberGuest {
    fn from_checkpoint(cp: &SimRememberCheckpoint, drop_set_reply: bool) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let sock_path = dir.path().join("lin.sock");
        let state_file = dir.path().join("color");
        if let Some(bytes) = &cp.disk_bytes {
            std::fs::write(&state_file, bytes)?;
        }
        let listener = UnixListener::bind(&sock_path)?;
        let state = Arc::new(Mutex::new(cp.state.clone()));
        let task_state = Arc::clone(&state);
        let task_sf = state_file.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&task_state);
                let sf = task_sf.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; GUEST_FRAME_LEN];
                    while stream.read_exact(&mut buf).await.is_ok() {
                        let Ok(req) = GuestReq::decode(&buf) else {
                            break;
                        };
                        let is_set = req.op == fleet_starts::OP_SET;
                        let reply = st.lock().unwrap().handle(req, 100, Some(&sf));
                        if drop_set_reply && is_set {
                            // Simulate an unacknowledged SET: guest mutated its staged state
                            // before the reply was lost/timed out.
                            break;
                        }
                        if stream.write_all(&reply.encode()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        Ok(Self {
            _dir: dir,
            sock_path,
            state_file,
            state,
            task,
        })
    }

    fn snapshot(&self, persist_disk: bool) -> Result<SimRememberCheckpoint> {
        let state = self.state.lock().unwrap().clone();
        let disk_bytes = if persist_disk {
            Some(std::fs::read(&self.state_file).with_context(|| {
                format!(
                    "capture simulated Remember disk {}",
                    self.state_file.display()
                )
            })?)
        } else {
            None
        };
        Ok(SimRememberCheckpoint { state, disk_bytes })
    }
}

impl Drop for SimRememberGuest {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// How long a Remember card keeps the colour a viewer gave it, unless given a newer one.
const REMEMBER_COLOR_HOLD: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
struct HeldColor {
    rgb: (u8, u8, u8),
    at: tokio::time::Instant,
}

struct RememberLineage {
    idx: usize,
    tile: u16,
    snapshot_tag: String,
    base_tag: String,
    gen: u32,
    r: u8,
    g: u8,
    b: u8,
    disk_persisted: bool,
    /// Whether the card's committed colour is a viewer's.
    chosen: bool,
    chain: [u8; 32],
    last_pid: u32,
    prev_pid: u32,
    sim_checkpoint: Option<SimRememberCheckpoint>,
    #[cfg(test)]
    sim_drop_next_set_reply: bool,
}

fn chosen_flag(chosen: bool) -> u8 {
    if chosen {
        LINEAGE_FLAG_VIEWER_COLOR
    } else {
        0
    }
}

/// Execute one serialized stateful `RESTORE -> GET(verify old state) -> SET(new color) ->
/// SNAPSHOT --stop` generation for a single Remember lineage, enforcing `cfg.lease_ms` end-to-end.
#[allow(clippy::too_many_arguments)]
async fn execute_remember_step(
    engine: &Arc<SharedEngine>,
    cfg: &WorkerConfig,
    _permit: OwnedSemaphorePermit,
    mut lin: OwnedMutexGuard<RememberLineage>,
    board_rev: u64,
    vm_seq: u32,
    nonce_get: u64,
    nonce_set: u64,
    persist_disk: bool,
) -> CompletedVm {
    let t0 = Instant::now();
    let t_start_us = unix_us_now();
    let lease_deadline = t0 + Duration::from_millis(cfg.lease_ms);
    let tile = lin.tile;
    let lin_idx = lin.idx;
    let next_gen = lin.gen + 1;
    let held = engine.held_remember_color(lin_idx);
    let (next_r, next_g, next_b) =
        held.unwrap_or_else(|| PALETTE[(next_gen as usize + lin_idx) % PALETTE.len()]);
    let next_glyph = b'0' + (next_gen % 10) as u8;
    let next_color_rgb =
        ((u32::from(next_r)) << 16) | ((u32::from(next_g)) << 8) | u32::from(next_b);
    let expected_next_chain = chain_step(&lin.chain, next_gen, next_color_rgb, u64::from(vm_seq));
    let target = TileTarget {
        tile,
        r: next_r,
        g: next_g,
        b: next_b,
        glyph: next_glyph,
    };

    // Publish phase=1 (empty outline) BEFORE restoring so viewers see the old VM is gone and
    // the tile stays empty until GET verifies the restored VM's state.
    engine.upsert_lineage_and_broadcast(LineageSummary {
        tile,
        r: lin.r,
        g: lin.g,
        b: lin.b,
        phase: 1,
        flags: chosen_flag(lin.chosen && engine.held_remember_color(lin_idx).is_some()),
        gen: lin.gen,
        last_pid: lin.last_pid,
        prev_pid: lin.prev_pid,
        snapshot_us: 0,
        chain_prefix: lin.chain[..8].try_into().unwrap(),
    });

    let check_disk = lin.gen > 0 && lin.disk_persisted;
    let prev_color_rgb = ((u32::from(lin.r)) << 16) | ((u32::from(lin.g)) << 8) | u32::from(lin.b);
    let prev_chain_prefix: [u8; 8] = lin.chain[..8].try_into().unwrap();

    // Non-KVM simulated Unix path: stage each attempt against a disposable copy of the committed
    // RAM + disk checkpoint, committing only after SET's reply passes all checks within lease.
    if cfg.sim_unix_sock.is_some() {
        #[cfg(test)]
        let drop_set_reply = std::mem::take(&mut lin.sim_drop_next_set_reply);
        #[cfg(not(test))]
        let drop_set_reply = false;
        #[cfg(test)]
        let drop_set_reply = drop_set_reply || cfg.sim_remember_fail == Some(lin_idx);
        let committed = lin
            .sim_checkpoint
            .get_or_insert_with(|| SimRememberCheckpoint {
                state: GuestState::new(cfg.guest_key, 20_000 + lin_idx as u32),
                disk_bytes: None,
            });
        let Ok(staged) = SimRememberGuest::from_checkpoint(committed, drop_set_reply) else {
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, 0, nonce_get),
            );
        };
        let sock_path = staged.sock_path.clone();
        let t_ping = Instant::now();
        let remaining = lease_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, 0, nonce_get),
            );
        }
        let get_res =
            unix_guest_rpc(&sock_path, GuestReq::get(nonce_get, check_disk), remaining).await;
        let Ok(gr) = get_res else {
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, 0, nonce_get),
            );
        };
        if Instant::now() > lease_deadline
            || gr.op != REPLY_STATE
            || !gr.verify_mac(&cfg.guest_key, nonce_get)
            || gr.gen != lin.gen
            || gr.chain_prefix != prev_chain_prefix
            || (lin.gen > 0 && gr.color_rgb != prev_color_rgb)
            || (check_disk && (gr.flags & REPLY_FLAG_DISK_VERIFIED) == 0)
        {
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, 0, nonce_get),
            );
        }
        let remaining = lease_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, 0, nonce_set),
            );
        }
        #[cfg(test)]
        if !drop_set_reply {
            tokio::time::sleep(cfg.sim_remember_hold).await;
        }
        let set_req = GuestReq::set(
            nonce_set,
            lin.gen,
            next_color_rgb,
            next_glyph,
            u64::from(vm_seq),
            persist_disk,
        );
        let set_res = unix_guest_rpc(&sock_path, set_req, remaining).await;
        let t_pong = Instant::now();
        let Ok(sr) = set_res else {
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, 0, nonce_set),
            );
        };
        if t_pong > lease_deadline
            || sr.op != REPLY_STATE
            || !sr.verify_mac(&cfg.guest_key, nonce_set)
            || sr.gen != next_gen
            || sr.chain_prefix != expected_next_chain[..8]
            || (persist_disk && (sr.flags & REPLY_FLAG_DISK_PERSISTED) == 0)
        {
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, 0, nonce_set),
            );
        }

        // Capture the verified staged checkpoint (requiring disk bytes when persistence was
        // requested) BEFORE committing RAM state or consuming the queued color.
        let Ok(captured) = staged.snapshot(persist_disk) else {
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, 0, nonce_set),
            );
        };
        lin.sim_checkpoint = Some(captured);

        let disk_ok = (check_disk && (gr.flags & REPLY_FLAG_DISK_VERIFIED) != 0)
            || (!check_disk && persist_disk && (sr.flags & REPLY_FLAG_DISK_PERSISTED) != 0);
        lin.prev_pid = lin.last_pid;
        lin.last_pid = 10_000 + vm_seq;
        lin.gen = next_gen;
        lin.r = next_r;
        lin.g = next_g;
        lin.b = next_b;
        lin.chain = expected_next_chain;
        lin.disk_persisted = persist_disk;
        lin.chosen = held.is_some();

        engine.upsert_lineage_and_broadcast(LineageSummary {
            tile,
            r: next_r,
            g: next_g,
            b: next_b,
            phase: 2,
            flags: 1
                | if disk_ok { 2 } else { 0 }
                | chosen_flag(lin.chosen && engine.held_remember_color(lin_idx).is_some()),
            gen: next_gen,
            last_pid: lin.last_pid,
            prev_pid: lin.prev_pid,
            snapshot_us: 10,
            chain_prefix: sr.chain_prefix,
        });
        let ready_us = t_ping.duration_since(t0).as_micros().min(u32::MAX as u128) as u32;
        let pong_us = t_pong
            .duration_since(t_ping)
            .as_micros()
            .min(u32::MAX as u128) as u32;
        let mut flags = REC_FLAG_VERIFIED_MAC | REC_FLAG_REMEMBER_GET_OK;
        if disk_ok {
            flags |= REC_FLAG_DISK_VERIFIED;
        }
        let rec = VmRecord {
            tile,
            r: next_r,
            g: next_g,
            b: next_b,
            glyph: next_glyph,
            host_idx: (lin_idx % cfg.stores.len()) as u8,
            flags,
            vm_seq,
            gen: next_gen,
            t_start_du: 0,
            d_ready_us: ready_us,
            d_ping_us: 0,
            d_pong_us: pong_us,
            d_gone_us: 10,
            mac_tag: sr.mac_tag(),
            nonce_lo: nonce_set as u32,
        };
        let guard = engine.begin_teardown(record_pong_sec(t_start_us, &rec));
        return CompletedVm {
            t_start_us,
            board_rev,
            beat_err_us: None,
            rec,
            _teardown_guard: Some(guard),
        };
    }

    // Real Firecracker stateful loop: RESTORE(gen N) -> GET(verify old) -> SET(gen N+1) ->
    // SNAPSHOT --stop into a fresh generation-specific tag so failure leaves gen N intact.
    let Ok(vsock_tmp) = tempfile::tempdir() else {
        return CompletedVm::failed(
            t_start_us,
            board_rev,
            failed_record(target, vm_seq, 0, nonce_get),
        );
    };
    let vsock_sock = vsock_tmp.path().join("vsock.sock");
    let vm_name = format!("starts-lin-{lin_idx:02}-g{next_gen}-{vm_seq}");
    let next_tag = remember_gen_tag(&lin.base_tag, &cfg.run_id, lin_idx, next_gen);

    let mut run_cmd = Command::new(&cfg.fcvm_bin);
    run_cmd
        .args([
            "snapshot",
            "run",
            "--snapshot",
            &lin.snapshot_tag,
            "--name",
            &vm_name,
        ])
        .arg("--vsock-dir")
        .arg(vsock_tmp.path())
        .env("FCVM_DATA_DIR", &cfg.remember_store)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    arm_pdeathsig(&mut run_cmd, libc::SIGTERM);

    let mut child = match run_cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            warn!(%e, snapshot = %lin.snapshot_tag, "remember: failed to spawn fcvm snapshot run");
            return CompletedVm::failed(
                t_start_us,
                board_rev,
                failed_record(target, vm_seq, 0, nonce_get),
            );
        }
    };
    let child_pid = child.id().unwrap_or(0);

    // 1. Poll vsock.sock and execute GET (verify old RAM + optional disk) then SET (advance gen)
    // within `lease_deadline`.
    let mut rpc_result: Option<(GuestReply, GuestReply, Instant, Instant)> = None;
    loop {
        let remaining = lease_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        if vsock_sock.exists() {
            // The guest kernel accepts the connection before the restored program runs again, so
            // only the connect is retried. The replies have until the lease ends, as in Ping: a
            // GET or SET given up early may still reach the guest and move its state.
            let connect_budget = remaining.min(Duration::from_millis(250));
            let attempt = tokio::time::timeout(remaining, async {
                let (mut reader, mut writer) = tokio::time::timeout(
                    connect_budget,
                    vsock_connect(&vsock_sock, GUEST_VSOCK_PORT),
                )
                .await
                .context("connect to the restored guest")??;
                let t_ping = Instant::now();
                let get_reply = vsock_exchange(
                    &mut reader,
                    &mut writer,
                    GuestReq::get(nonce_get, check_disk),
                )
                .await?;
                if get_reply.op != REPLY_STATE || !get_reply.verify_mac(&cfg.guest_key, nonce_get) {
                    bail!("GET failed MAC or op verification");
                }
                if get_reply.gen != lin.gen || get_reply.chain_prefix != prev_chain_prefix {
                    bail!(
                        "GET state continuity mismatch: got gen={} expected gen={}",
                        get_reply.gen,
                        lin.gen
                    );
                }
                if lin.gen > 0 && get_reply.color_rgb != prev_color_rgb {
                    bail!(
                        "GET color continuity mismatch: got {:06x} expected {:06x}",
                        get_reply.color_rgb,
                        prev_color_rgb
                    );
                }
                if check_disk && (get_reply.flags & REPLY_FLAG_DISK_VERIFIED) == 0 {
                    bail!("GET disk verification failed on restored lineage");
                }
                let set_req = GuestReq::set(
                    nonce_set,
                    lin.gen,
                    next_color_rgb,
                    next_glyph,
                    u64::from(vm_seq),
                    persist_disk,
                );
                let set_reply = vsock_exchange(&mut reader, &mut writer, set_req).await?;
                let t_set_done = Instant::now();
                if set_reply.op != REPLY_STATE || !set_reply.verify_mac(&cfg.guest_key, nonce_set) {
                    bail!("SET failed MAC or op verification");
                }
                if set_reply.gen != next_gen || set_reply.chain_prefix != expected_next_chain[..8] {
                    bail!("SET chain/gen mismatch");
                }
                if persist_disk && (set_reply.flags & REPLY_FLAG_DISK_PERSISTED) == 0 {
                    bail!("SET did not confirm disk fsync");
                }
                Ok::<(GuestReply, GuestReply, Instant, Instant), anyhow::Error>((
                    get_reply, set_reply, t_ping, t_set_done,
                ))
            })
            .await;

            match attempt {
                Ok(Ok((gr, sr, t_ping, t_set_done))) if t_set_done <= lease_deadline => {
                    rpc_result = Some((gr, sr, t_ping, t_set_done));
                    break;
                }
                Ok(Ok(_)) => break,
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    if msg.contains("continuity mismatch") || msg.contains("verification failed") {
                        warn!(lin_idx, %msg, "remember state check failed");
                        break;
                    }
                    let sleep_for = lease_deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(5));
                    if sleep_for.is_zero() {
                        break;
                    }
                    tokio::time::sleep(sleep_for).await;
                }
                Err(_) => {
                    let sleep_for = lease_deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(5));
                    if sleep_for.is_zero() {
                        break;
                    }
                    tokio::time::sleep(sleep_for).await;
                }
            }
        } else {
            let sleep_for = remaining.min(Duration::from_millis(2));
            tokio::time::sleep(sleep_for).await;
        }
    }

    let Some((get_reply, set_reply, t_ping, t_set_done)) = rpc_result else {
        terminate_and_reap(&mut child, HELPER_REAP_GRACE).await;
        return CompletedVm::failed(
            t_start_us,
            board_rev,
            failed_record(target, vm_seq, 0, nonce_get),
        );
    };

    let ready_us = t_ping.duration_since(t0).as_micros().min(u32::MAX as u128) as u32;
    let pong_us = t_set_done
        .duration_since(t_ping)
        .as_micros()
        .min(u32::MAX as u128) as u32;
    let disk_ok = (check_disk && (get_reply.flags & REPLY_FLAG_DISK_VERIFIED) != 0)
        || (!check_disk && persist_disk && (set_reply.flags & REPLY_FLAG_DISK_PERSISTED) != 0);
    let mut rec_flags = REC_FLAG_VERIFIED_MAC | REC_FLAG_REMEMBER_GET_OK;
    if disk_ok {
        rec_flags |= REC_FLAG_DISK_VERIFIED;
    }
    let mut rec = VmRecord {
        tile,
        r: next_r,
        g: next_g,
        b: next_b,
        glyph: next_glyph,
        host_idx: cfg.stores.len().saturating_sub(1) as u8,
        flags: rec_flags,
        vm_seq,
        gen: next_gen,
        t_start_du: 0,
        d_ready_us: ready_us,
        d_ping_us: 0,
        d_pong_us: pong_us,
        d_gone_us: 0,
        mac_tag: set_reply.mac_tag(),
        nonce_lo: nonce_set as u32,
    };
    let guard = engine.begin_teardown(record_pong_sec(t_start_us, &rec));

    // 2. Record `next_tag` for owner-death reclamation BEFORE spawning `fcvm snapshot create`,
    // then snapshot the mutated VM within the remaining `lease_ms` budget.
    let snap_remaining = lease_deadline.saturating_duration_since(Instant::now());
    let mut snap_ok = false;
    if !snap_remaining.is_zero() {
        if let Err(e) = cfg.record_remember_checkpoint(&next_tag) {
            warn!(
                lin_idx,
                %e,
                tag = %next_tag,
                "remember: failed to record checkpoint for owner-death reclamation"
            );
        } else {
            let await_secs = snap_remaining.as_secs().max(1).to_string();
            let mut snap_cmd = Command::new(&cfg.fcvm_bin);
            snap_cmd
                .args([
                    "snapshot",
                    "create",
                    "--pid",
                    &child_pid.to_string(),
                    "--tag",
                    &next_tag,
                    "--stop",
                    "--await-restore",
                    &await_secs,
                    // One step restores this snapshot, once. The probe is a restore of its own,
                    // for snapshots with many clones, and it would run within this lease.
                    "--no-probe",
                ])
                .env("FCVM_DATA_DIR", &cfg.remember_store)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            snap_cmd.args(lin.memory_args(cfg));
            arm_pdeathsig(&mut snap_cmd, libc::SIGTERM);

            match snap_cmd.spawn() {
                Ok(mut snap_child) => {
                    let mut stderr_pipe = snap_child.stderr.take();
                    let stderr_reader = tokio::spawn(async move {
                        let mut buf = Vec::new();
                        if let Some(ref mut s) = stderr_pipe {
                            let _ = s.read_to_end(&mut buf).await;
                        }
                        buf
                    });
                    match wait_child_with_timeout(&mut snap_child, snap_remaining).await {
                        Ok(Some(status))
                            if status.success() && Instant::now() <= lease_deadline =>
                        {
                            snap_ok = true;
                        }
                        Ok(Some(status)) => {
                            let stderr_bytes = stderr_reader.await.unwrap_or_default();
                            warn!(
                                lin_idx,
                                %status,
                                stderr = %String::from_utf8_lossy(&stderr_bytes).trim(),
                                "remember: fcvm snapshot create --stop failed"
                            );
                        }
                        Ok(None) => {
                            stderr_reader.abort();
                            warn!(
                                lin_idx,
                                "remember: fcvm snapshot create timed out within lease"
                            );
                        }
                        Err(e) => {
                            stderr_reader.abort();
                            warn!(lin_idx, %e, "remember: error waiting on fcvm snapshot create");
                        }
                    }
                }
                Err(e) => {
                    warn!(lin_idx, %e, "remember: failed to spawn fcvm snapshot create");
                }
            }
        }
    }

    if !snap_ok {
        terminate_and_reap(&mut child, HELPER_REAP_GRACE).await;
        // Best-effort cleanup of any partially published `next_tag` owned by this run. The next
        // step retries from `lin.snapshot_tag`, unless the create had begun to write over it.
        if is_owned_remember_tag(&lin.base_tag, &cfg.run_id, &next_tag) {
            cfg.retire_remember_checkpoint(&next_tag).await;
        }
        if let Some(lost) = lin.restart_if_consumed(cfg) {
            warn!(
                lin_idx, %lost,
                "remember: a save failed after it had begun to write over the previous \
                 generation; the lineage starts again from the base"
            );
            cfg.retire_remember_checkpoint(&lost).await;
            engine.upsert_lineage_and_broadcast(LineageSummary {
                tile,
                r: 0,
                g: 0,
                b: 0,
                phase: 0,
                flags: 0,
                gen: 0,
                last_pid: lin.last_pid,
                prev_pid: lin.prev_pid,
                snapshot_us: 0,
                chain_prefix: [0; 8],
            });
        }
        return CompletedVm::failed(
            t_start_us,
            board_rev,
            failed_record(target, vm_seq, 0, nonce_set),
        );
    }

    // Wait for `--stop` to finish stopping the VM (bounded reaping grace).
    if tokio::time::timeout(HELPER_REAP_GRACE, child.wait())
        .await
        .is_err()
    {
        terminate_and_reap(&mut child, HELPER_REAP_GRACE).await;
    }
    let t_gone = Instant::now();
    let snap_us = t_gone
        .duration_since(t_set_done)
        .as_micros()
        .min(u32::MAX as u128) as u32;
    rec.d_gone_us = snap_us;

    // Commit the new checkpoint tag, consume the queued color, and retire the previous
    // generation's checkpoint owned by this run (never the shared base snapshot). The newly
    // committed `next_tag` remains registered on `cfg.remember_owner` for owner-death reclaim.
    let prev_tag = std::mem::replace(&mut lin.snapshot_tag, next_tag);
    if is_owned_remember_tag(&lin.base_tag, &cfg.run_id, &prev_tag) {
        cfg.retire_remember_checkpoint(&prev_tag).await;
    }

    lin.prev_pid = lin.last_pid;
    lin.last_pid = child_pid;
    lin.gen = next_gen;
    lin.r = next_r;
    lin.g = next_g;
    lin.b = next_b;
    lin.chain = expected_next_chain;
    lin.disk_persisted = persist_disk;
    lin.chosen = held.is_some();

    engine.upsert_lineage_and_broadcast(LineageSummary {
        tile,
        r: next_r,
        g: next_g,
        b: next_b,
        phase: 2,
        flags: 1
            | if disk_ok { 2 } else { 0 }
            | chosen_flag(lin.chosen && engine.held_remember_color(lin_idx).is_some()),
        gen: next_gen,
        last_pid: lin.last_pid,
        prev_pid: lin.prev_pid,
        snapshot_us: snap_us,
        chain_prefix: set_reply.chain_prefix,
    });

    CompletedVm {
        t_start_us,
        board_rev,
        beat_err_us: None,
        rec,
        _teardown_guard: Some(guard),
    }
}

impl RememberLineage {
    /// The `snapshot create` flags that say where the next generation's memory goes. With a
    /// memory directory the pages the VM changed are written over the previous generation's
    /// file, which only this lineage reads. The first generation's parent is the base every
    /// lineage and start restores from: it is never offered.
    fn memory_args(&self, cfg: &WorkerConfig) -> Vec<std::ffi::OsString> {
        let Some(dir) = &cfg.remember_memory_dir else {
            return Vec::new();
        };
        let mut args = vec!["--memory-dir".into(), dir.into()];
        if is_owned_remember_tag(&self.base_tag, &cfg.run_id, &self.snapshot_tag) {
            args.push("--consume-parent".into());
        }
        args
    }

    /// After a failed `snapshot create`, begin again from the base when the create had started
    /// to write over the previous generation's memory: neither generation can be restored then.
    /// Returns the tag that is lost. The lineage says generation 0 from here on, so what the
    /// page shows counts from the start again.
    fn restart_if_consumed(&mut self, cfg: &WorkerConfig) -> Option<String> {
        if !is_owned_remember_tag(&self.base_tag, &cfg.run_id, &self.snapshot_tag) {
            return None;
        }
        let dir = cfg
            .remember_store
            .join("snapshots")
            .join(&self.snapshot_tag);
        crate::storage::consume::ensure_not_consumed(&self.snapshot_tag, &dir).err()?;
        self.gen = 0;
        (self.r, self.g, self.b) = (0, 0, 0);
        self.chosen = false;
        self.disk_persisted = false;
        self.chain = CHAIN_ZERO;
        Some(std::mem::replace(
            &mut self.snapshot_tag,
            self.base_tag.clone(),
        ))
    }
}

/// The audit grants one socket is given: at most this many at once, then one a second.
const AUDIT_BURST: f64 = 3.0;

/// One socket's allowance of audit grants.
struct AuditAllowance {
    left: f64,
    at: tokio::time::Instant,
}

impl AuditAllowance {
    fn new() -> Self {
        AuditAllowance {
            left: AUDIT_BURST,
            at: tokio::time::Instant::now(),
        }
    }

    fn take(&mut self) -> bool {
        let now = tokio::time::Instant::now();
        self.left = (self.left + now.duration_since(self.at).as_secs_f64()).min(AUDIT_BURST);
        self.at = now;
        let ok = self.left >= 1.0;
        if ok {
            self.left -= 1.0;
        }
        ok
    }
}

/// The receipts of the second the request's grant names. They are copied under the lock the
/// aggregator takes and written out after it.
async fn audit_handler(headers: HeaderMap, State(engine): State<Arc<SharedEngine>>) -> Response {
    let sec = match engine.audits.redeem(&headers) {
        Ok(sec) => sec,
        Err(refused) => return refused,
    };
    let receipts = engine
        .audit_by_sec
        .lock()
        .unwrap()
        .get(&sec)
        .cloned()
        .unwrap_or_default();
    let mut body = String::new();
    for r in &receipts {
        if let Ok(line) = serde_json::to_string(r) {
            body.push_str(&line);
            body.push('\n');
        }
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

async fn ws_handler(ws: WebSocketUpgrade, State(engine): State<Arc<SharedEngine>>) -> Response {
    ws.on_upgrade(move |socket| serve_ws(socket, engine))
}

async fn serve_ws(socket: WebSocket, engine: Arc<SharedEngine>) {
    let (mut sink, mut stream) = socket.split();

    // Atomically count the viewer in, subscribe and snapshot the board under `board_state`
    // (released BEFORE the async WebSocket send) so an earlier broadcast keyframe cannot arrive
    // after hydration. The seat is held until this socket ends.
    let (mut seat, (mut rx, kf)) = engine.join(unix_us_now());
    if sink
        .send(Message::Binary((*kf).clone().into()))
        .await
        .is_err()
    {
        return;
    }

    let (direct_tx, mut direct_rx) = mpsc::channel::<Message>(64);
    let writer_engine = Arc::clone(&engine);
    let writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(msg) = direct_rx.recv() => {
                    if sink.send(msg).await.is_err() {
                        break;
                    }
                }
                res = rx.recv() => {
                    match res {
                        Ok(bytes) => {
                            if sink.send(Message::Binary((*bytes).clone().into())).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            let now_us = unix_us_now();
                            let gap = StreamFrame {
                                mode: writer_engine.current_mode(),
                                flags: writer_engine.stream_flags(),
                                seq: 0,
                                base_us: now_us,
                                payload: StreamPayload::Gap {
                                    from_seq: 0,
                                    to_seq: skipped,
                                    dropped_records: (skipped as u32).saturating_mul(50),
                                },
                            };
                            if sink.send(Message::Binary(gap.encode().into())).await.is_err() {
                                break;
                            }
                            // Atomically rebase the broadcast receiver and snapshot current board
                            // state so lagged viewers jump cleanly past historical backlog frames.
                            let (new_rx, resync) = writer_engine.subscribe_with_keyframe(now_us);
                            rx = new_rx;
                            if sink.send(Message::Binary((*resync).clone().into())).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    let audits = engine.audits.open();
    let mut allowance = AuditAllowance::new();
    while let Some(Ok(msg)) = stream.next().await {
        let Message::Text(text) = msg else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        match val.get("type").and_then(|v| v.as_str()) {
            Some("sync") => {
                let id = val.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let t_client = val
                    .get("t_client_ms")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let reply = serde_json::json!({
                    "type": "sync_reply",
                    "id": id,
                    "t_client_ms": t_client,
                    "t_coord_ms": unix_ms_now(),
                    // This host answers `audit`.
                    "audit": true,
                    // It draws the scene ids below this.
                    "scenes": SCENE_COUNT,
                    "beat_scenes": MUSIC_SCENES,
                });
                let _ = direct_tx.try_send(Message::Text(reply.to_string().into()));
            }
            Some("audit") => {
                if let Some(sec) = val.get("sec").and_then(|v| v.as_u64()) {
                    let grant = allowance.take().then(|| audits.grant(sec));
                    let reply = serde_json::json!({"type": "audit", "sec": sec, "grant": grant});
                    let _ = direct_tx.try_send(Message::Text(reply.to_string().into()));
                }
            }
            Some("mode") => {
                if let Some(m) = val.get("mode").and_then(|v| v.as_str()) {
                    let parsed = match m {
                        "ping" => Some(StartsMode::Ping),
                        "remember" => Some(StartsMode::Remember),
                        "show" => Some(StartsMode::Show),
                        _ => None,
                    };
                    if let Some(mode) = parsed {
                        engine.set_mode(mode);
                    }
                }
            }
            Some("scene") => {
                if let Some(id) = val.get("scene_id").and_then(|v| v.as_u64()) {
                    // An id this host has no picture for is left alone.
                    engine.set_scene(u16::try_from(id).unwrap_or(u16::MAX));
                }
            }
            Some("ram_disk") => {
                if let Some(on) = val.get("enabled").and_then(|v| v.as_bool()) {
                    engine.ram_disk.store(on, Ordering::Relaxed);
                    engine.mark_keyframe_dirty();
                }
            }
            Some("audio_sync") => {
                if let Some(on) = val.get("enabled").and_then(|v| v.as_bool()) {
                    seat.want_beat(on);
                }
            }
            Some("inject_color") => {
                // No tile, no colour: there is no flap or card to assume.
                let Some(tile) = val
                    .get("tile")
                    .and_then(|v| v.as_u64())
                    .and_then(|t| u16::try_from(t).ok())
                else {
                    continue;
                };
                let r = val.get("r").and_then(|v| v.as_u64()).unwrap_or(245) as u8;
                let g = val.get("g").and_then(|v| v.as_u64()).unwrap_or(166) as u8;
                let b = val.get("b").and_then(|v| v.as_u64()).unwrap_or(35) as u8;
                let glyph = val.get("glyph").and_then(|v| v.as_u64()).unwrap_or(32) as u8;
                if (tile as usize) < BOARD_TILES {
                    if engine.current_mode() == StartsMode::Remember {
                        engine.hold_remember_color(tile, (r, g, b));
                    } else {
                        let mut q = engine.injected_tiles.lock().unwrap();
                        if q.len() < 1024 {
                            q.push_back(TileTarget {
                                tile,
                                r,
                                g,
                                b,
                                glyph,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    writer.abort();
}

async fn post_admit_keys_handler(
    headers: HeaderMap,
    State(engine): State<Arc<SharedEngine>>,
    Json(keys): Json<Vec<String>>,
) -> Response {
    let required = engine.admit_token.lock().unwrap().clone();
    if let Some(expected) = required {
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        if !crate::fleet::plain::bearer_is(auth, &expected) {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    if engine.set_admit_keys(keys) {
        StatusCode::OK.into_response()
    } else {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "no usable key in the list; the keys held are unchanged",
        )
            .into_response()
    }
}

/// Public TLS listener `/starts/v1`: enforces coordinator admission before subscribing to the
/// engine broadcast channel (so unverified or unseated connections never receive frames, never
/// trigger microVM launches under `--idle-pause`, and cannot mutate board mode/scene).
async fn admitted_ws_handler(
    ws: WebSocketUpgrade,
    State(engine): State<Arc<SharedEngine>>,
) -> Response {
    if !engine.gate.ready() {
        return (StatusCode::SERVICE_UNAVAILABLE, "no admission keys yet").into_response();
    }
    ws.max_message_size(crate::fleet::aggregate::MAX_VIEWER_MESSAGE)
        .on_upgrade(move |mut socket| async move {
            let first =
                tokio::time::timeout(crate::fleet::aggregate::ADMIT_WAIT, socket.recv()).await;
            let viewer = match first {
                Ok(Some(Ok(Message::Text(t)))) => engine.gate.admit(&t),
                _ => None,
            };
            if viewer.is_none() {
                let _ = socket
                    .send(Message::Close(Some(CloseFrame {
                        code: 1008,
                        reason: "a direct token is required".into(),
                    })))
                    .await;
                return;
            }
            serve_ws(socket, engine).await;
        })
        .into_response()
}

fn build_router(engine: Arc<SharedEngine>) -> Router {
    Router::new()
        .route("/starts/v1", get(ws_handler))
        .route("/starts/audit", get(audit_handler).options(preflight))
        .route("/admit-keys", post(post_admit_keys_handler))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(engine)
}

fn public_router(engine: Arc<SharedEngine>) -> Router {
    Router::new()
        .route("/starts/v1", get(admitted_ws_handler))
        .route("/starts/audit", get(audit_handler).options(preflight))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(engine)
}

/// Make the store `store_dir` when it is missing, as a subvolume of its own: with the stores
/// on the data directory's tree, a `snapshot create` beside 750 starts a second spent 343 to 453 ms
/// at the median in its disk step, against 29 to 32 ms with them apart (#2913).
fn ensure_store(store_dir: &Path) -> Result<crate::paths::DataDirKind> {
    crate::paths::ensure_data_subvolume(store_dir)
        .with_context(|| format!("create store {}", store_dir.display()))
}

/// Make each of the demo's `stores`, and Remember's store when that is one of its own, and say
/// what kind each is, one line a store.
fn ensure_stores<'a>(stores: impl Iterator<Item = &'a Path>, remember: &'a Path) -> Result<()> {
    let mut seen = HashSet::new();
    for store in stores.chain([remember]) {
        let kind = ensure_store(store)?;
        // By the directory, not its name, as in `start_store_pools`.
        let dir = std::fs::canonicalize(store).unwrap_or_else(|_| store.to_path_buf());
        if seen.insert(dir) {
            report_store(store, &kind);
        }
    }
    Ok(())
}

/// The log target of [`report_store`], which `fcvm fleet starts-demo`'s default log filter
/// raises to info (`cli::default_log_filter`).
pub const STORE_LOG_TARGET: &str = "fcvm::fleet::starts::store";

/// Say once what kind of store `store` is, so a host's stores can be told apart from its log.
/// A filesystem that has no subvolumes (the ioctl answers ENOTTY, EOPNOTSUPP or ENOSYS) is
/// expected off btrfs and logs at info; any other refusal logs at warn with its text. Either
/// way the store is the directory that was made.
pub fn report_store(store: &Path, kind: &crate::paths::DataDirKind) {
    use crate::paths::DataDirKind::*;
    let store = store.display();
    match kind {
        NewSubvolume => {
            tracing::info!(target: STORE_LOG_TARGET, %store, "starts store: new btrfs subvolume")
        }
        ExistingSubvolume => {
            tracing::info!(target: STORE_LOG_TARGET, %store, "starts store: existing btrfs subvolume")
        }
        ExistingDirectory => {
            tracing::info!(target: STORE_LOG_TARGET, %store, "starts store: existing directory, left as it is")
        }
        NewDirectory { fallback: None } => {
            tracing::info!(target: STORE_LOG_TARGET, %store, "starts store: new directory")
        }
        NewDirectory {
            fallback: Some(error),
        } => {
            let none = matches!(
                error.raw_os_error(),
                Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::ENOSYS)
            );
            if none {
                tracing::info!(target: STORE_LOG_TARGET, %store, %error, "starts store: new directory, this filesystem has no subvolumes");
            } else {
                tracing::warn!(target: STORE_LOG_TARGET, %store, %error, "starts store: new directory, a subvolume could not be made");
            }
        }
    }
}

/// The base VM's memory, and so every clone's. With the units below masked, a 128 MiB guest held
/// 40 MiB of page cache with 1 MiB free; a clone reread its files after restore and wrote 50 MiB
/// of guest memory in its first 2 s, over the write set's bound (`storage::write_set`), so no
/// set was recorded and every page a clone wrote was a copy-on-write fault. Four pooled stores
/// of 32 slots on a 96-core arm64 host: 80.6 verified starts a second at 128 MiB, 208.0 at 256.
/// A clone holds privately only the pages it writes, so the size costs little per clone.
const BASE_MEMORY_MIB: u32 = 256;

/// The base VM's name server, itself, where nothing serves names. A start answers one PING over
/// vsock and looks no name up. Without a server of its own, each start asks the host's which of
/// them answer, and the guest is not told to go on before a silent one has had its 100 ms.
/// The base VM can resolve no registry either, so the host pulls its image (`--pull host`).
const BASE_DNS: &str = "127.0.0.1";

/// Units the base VM boots without (`systemd.mask=` on its kernel command line). Nothing in it
/// uses them, and in its 128 MiB they left so little memory that the guest read its programs
/// back from the disk again and again, the OOM killer ran, and the boot could take longer than
/// the 90 s it has (#2818). The clones restore this guest, so they run without the units too.
const BASE_MASKED_UNITS: [&str; 7] = [
    "apport.service",
    "e2scrub_reap.service",
    "ModemManager.service",
    "networkd-dispatcher.service",
    "pollinate.service",
    "udisks2.service",
    "unattended-upgrades.service",
];

/// The base VM's `FCVM_BOOT_ARGS`: `own`, this process's, and the masks.
fn base_boot_args(own: Option<String>) -> String {
    own.into_iter()
        .chain(BASE_MASKED_UNITS.map(|unit| format!("systemd.mask={unit}")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Start `fcvm netpool serve --slots <slots> --wait` in `store`. Nothing waits for it: until it
/// has slots, the store's clones build their own namespaces. It waits itself for a pool that
/// still holds the store's lock, which the pool of a demo restarted a moment ago does while it
/// drains, and says so in this process's log (`SUPERVISED_LOG`). It is killed when the returned
/// child is dropped, and with SIGTERM if this process dies.
fn spawn_store_pool(fcvm_bin: &Path, store: &Path, slots: usize) -> Result<Child> {
    let mut cmd = crate::netpool::command(fcvm_bin, crate::netpool::server::Size::fixed(slots));
    cmd.env("FCVM_DATA_DIR", store).kill_on_drop(true);
    arm_pdeathsig(&mut cmd, libc::SIGTERM);
    cmd.spawn().context("spawn fcvm netpool serve")
}

/// Start a namespace pool of `slots` in each of the demo's stores, and one for the `admitted`
/// VMs of Remember's when that is a store of its own, and watch them (`watch_store_pools`).
fn start_store_pools(
    fcvm_bin: &Path,
    stores: &[(PathBuf, Arc<Semaphore>)],
    (remember_store, admitted): (&Path, usize),
    slots: usize,
) -> tokio::task::JoinSet<()> {
    let mut pools = Vec::new();
    let mut seen = HashSet::new();
    let store_dirs = stores.iter().map(|(dir, _)| (dir.as_path(), slots));
    // As many again as it admits, for the pool's own resets.
    let remember = (remember_store, slots.min(2 * admitted));
    for (store_dir, slots) in store_dirs.chain([remember]) {
        // By the directory, not its name: Remember's store is absolute where the same one in
        // `--stores` can be relative.
        let dir = std::fs::canonicalize(store_dir).unwrap_or_else(|_| store_dir.to_path_buf());
        if !seen.insert(dir) {
            continue;
        }
        match spawn_store_pool(fcvm_bin, store_dir, slots) {
            Ok(child) => pools.push((store_dir.to_path_buf(), child)),
            Err(e) => {
                warn!(store = %store_dir.display(), error = %e, "no namespace pool for this store")
            }
        }
    }
    watch_store_pools(pools)
}

/// Keep each store's pool until it exits, and say so when one does: that store's clones then
/// build their own namespaces. Dropping the returned set kills the pools still running.
fn watch_store_pools(pools: Vec<(PathBuf, Child)>) -> tokio::task::JoinSet<()> {
    let mut set = tokio::task::JoinSet::new();
    for (store, mut pool) in pools {
        set.spawn(async move {
            let status = pool.wait().await;
            warn!(store = %store.display(), ?status, "namespace pool exited; this store's clones build their own namespaces");
        });
    }
    set
}

/// Fail unless `store_dir`'s snapshot `tag` was made with the network mode and memory size this
/// demo's base VM has: a bridged clone takes no pooled namespace, and one of too little memory
/// has no write set (`BASE_MEMORY_MIB`). The snapshot is refused and not remade, because another
/// demo may be cloning from it.
///
/// Returns what to tell the operator of one that works and is slower: made without a name server
/// (`BASE_DNS`), it has each start ask the host's.
async fn check_base_snapshot(store_dir: &Path, tag: &str) -> Result<Option<String>> {
    let made = crate::storage::SnapshotManager::new(store_dir.join("snapshots"))
        .load_snapshot(tag)
        .await
        .with_context(|| format!("reading the base snapshot in {}", store_dir.display()))?
        .metadata;
    let network = crate::firecracker::FcNetworkMode::Rootless;
    if made.network_mode != network || made.memory_mib != BASE_MEMORY_MIB {
        let name = |mode| format!("{mode:?}").to_lowercase();
        bail!(
            "snapshot {tag} in {store} was made with {} networking and {} MiB, and this demo needs \
             {} and {BASE_MEMORY_MIB} MiB: name another tag with --snapshot, or once nothing \
             clones from this one, delete it with `FCVM_DATA_DIR={store} fcvm snapshots delete {tag}`",
            name(made.network_mode),
            made.memory_mib,
            name(network),
            store = store_dir.display(),
        );
    }
    Ok(made.source_dns_override().is_none().then(|| {
        format!(
            "snapshot {tag} in {store} was made without --dns, so each start asks the host's name \
             servers, 100 ms when one is silent: name another tag with --snapshot, or once nothing \
             clones from this one, delete it with `FCVM_DATA_DIR={store} fcvm snapshots delete {tag}`",
            store = store_dir.display(),
        )
    }))
}

/// Ensure a base snapshot named `tag` exists in `store_dir`, booting one VM from `image`,
/// verifying `starts-guest` responds with a valid HMAC `PONG` on vsock port 5000, and taking
/// `fcvm snapshot create --pid <pid> --tag <tag> --stop`. Reuses an existing snapshot when
/// `<store_dir>/snapshots/<tag>/config.json` is already present, and refuses one made with
/// another network mode or memory size (`check_base_snapshot`).
async fn ensure_base_snapshot(
    fcvm_bin: &Path,
    store_dir: &Path,
    image: &str,
    tag: &str,
    run_id: &str,
    guest_key: &[u8; 32],
) -> Result<()> {
    let manifest = store_dir.join("snapshots").join(tag).join("config.json");
    if manifest.is_file() {
        if let Some(slower) = check_base_snapshot(store_dir, tag).await? {
            warn!("{slower}");
        }
        info!(store = %store_dir.display(), %tag, "reusing existing starts base snapshot");
        return Ok(());
    }
    // Rootless whoever runs it, root included: only a rootless clone takes a pooled namespace
    // (`--netpool-slots`), and a bridged one builds a namespace and its iptables rules per start.
    let net_mode = "rootless";
    let vsock_tmp = tempfile::tempdir().context("create tempdir for base snapshot vsock")?;
    let vsock_sock = vsock_tmp.path().join("vsock.sock");
    let vm_name = format!("starts-base-{run_id}");
    info!(
        store = %store_dir.display(),
        %image,
        %tag,
        %net_mode,
        "booting starts base VM to create snapshot"
    );

    let mut cmd = Command::new(fcvm_bin);
    cmd.args([
        "podman",
        "run",
        "--name",
        &vm_name,
        "--network",
        net_mode,
        "--mem",
        &BASE_MEMORY_MIB.to_string(),
        "--cpu",
        "1",
        "--dns",
        BASE_DNS,
        "--pull",
        "host",
    ])
    .arg("--vsock-dir")
    .arg(vsock_tmp.path())
    .arg(image)
    .env("FCVM_DATA_DIR", store_dir)
    .env(
        "FCVM_BOOT_ARGS",
        base_boot_args(std::env::var("FCVM_BOOT_ARGS").ok()),
    )
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);
    arm_pdeathsig(&mut cmd, libc::SIGTERM);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawn fcvm podman run {image} for base snapshot {tag}"))?;
    // Drain stderr concurrently into a bounded tail buffer so verbose logging (e.g.
    // RUST_LOG=debug) cannot fill the OS pipe and deadlock the base VM during bootstrap.
    let mut stderr_pipe = child.stderr.take();
    let stderr_drainer = tokio::spawn(async move {
        const MAX_TAIL: usize = 8192;
        let mut tail: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        if let Some(ref mut s) = stderr_pipe {
            while let Ok(n) = s.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                if n >= MAX_TAIL {
                    tail.clear();
                    tail.extend_from_slice(&chunk[n - MAX_TAIL..n]);
                } else {
                    let overflow = (tail.len() + n).saturating_sub(MAX_TAIL);
                    if overflow > 0 {
                        tail.drain(..overflow);
                    }
                    tail.extend_from_slice(&chunk[..n]);
                }
            }
        }
        tail
    });
    let Some(child_pid) = child.id() else {
        terminate_and_reap(&mut child, HELPER_REAP_GRACE).await;
        stderr_drainer.abort();
        bail!("base VM for {tag} exited immediately");
    };

    let boot_deadline = Instant::now() + Duration::from_secs(90);
    let mut ready = false;
    let mut nonce = 0x57a2_7500_u64;
    while Instant::now() < boot_deadline {
        if let Ok(Some(status)) = child.try_wait() {
            let err_buf = tokio::time::timeout(Duration::from_secs(1), stderr_drainer)
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default();
            bail!(
                "starts base VM exited early ({status}): {}",
                String::from_utf8_lossy(&err_buf).trim()
            );
        }
        if vsock_sock.exists() {
            nonce = nonce.wrapping_add(1);
            let req = GuestReq::ping(nonce, 0, 0x002a_a8e0, b'0');
            if let Ok(reply) = vsock_guest_rpc(
                &vsock_sock,
                GUEST_VSOCK_PORT,
                req,
                Duration::from_millis(500),
            )
            .await
            {
                if reply.op == REPLY_PONG && reply.verify_mac(guest_key, nonce) {
                    ready = true;
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    if !ready {
        terminate_and_reap(&mut child, HELPER_REAP_GRACE).await;
        stderr_drainer.abort();
        bail!("starts base VM did not answer vsock PING within 90s");
    }

    let mut snap_cmd = Command::new(fcvm_bin);
    snap_cmd
        .args([
            "snapshot",
            "create",
            "--pid",
            &child_pid.to_string(),
            "--tag",
            tag,
            "--stop",
        ])
        .env("FCVM_DATA_DIR", store_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    arm_pdeathsig(&mut snap_cmd, libc::SIGTERM);

    let out = tokio::time::timeout(Duration::from_secs(60), snap_cmd.output())
        .await
        .context("timed out creating starts base snapshot")?
        .context("failed to run fcvm snapshot create for starts base snapshot")?;
    if !out.status.success() {
        terminate_and_reap(&mut child, HELPER_REAP_GRACE).await;
        stderr_drainer.abort();
        bail!(
            "fcvm snapshot create --tag {tag} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    if tokio::time::timeout(HELPER_REAP_GRACE, child.wait())
        .await
        .is_err()
    {
        terminate_and_reap(&mut child, HELPER_REAP_GRACE).await;
    }
    stderr_drainer.abort();
    info!(store = %store_dir.display(), %tag, "created starts base snapshot");
    Ok(())
}

/// How long the recording restore may run: a hang guard, not a budget.
const RECORD_GUARD: Duration = Duration::from_secs(60);

/// Records the base snapshot's write set from a clone that answers PINGs, before the board starts
/// VMs from it. `snapshot create`'s probe is asked nothing, so its set lacks the pages the guest
/// writes for its first answer, and each start copies them on demand. The first clone that lives
/// for `write_set::RECORD_AFTER` would replace that set, but no start here lives that long. Flat
/// out on a c8gd.metal-48xl the recorded set gave 1,439 verified starts a second against
/// 1,276 (four one-minute rounds each).
///
/// A set is a hint: without one the board runs as before, so a failure is logged.
async fn record_base_write_set(
    fcvm_bin: &Path,
    store_dir: &Path,
    tag: &str,
    run_id: &str,
    guest_key: &[u8; 32],
) {
    let recorded = async {
        let dir = store_dir.join("snapshots").join(tag);
        if !crate::storage::write_set::Target::installed(&dir)?.unrecorded() {
            return Ok(None);
        }
        let vsock = tempfile::tempdir().context("create tempdir for the recording's vsock")?;
        let name = format!("starts-record-{run_id}");
        let mut cmd = crate::commands::podman::restore_probe_command(fcvm_bin, tag, &name);
        cmd.args(["--record-write-set", "--publish"])
            .arg(crate::commands::snapshot::PUBLISH_NONE)
            .arg("--vsock-dir")
            .arg(vsock.path())
            .env("FCVM_DATA_DIR", store_dir);
        let sock = vsock.path().join("vsock.sock");
        let never = tokio_util::sync::CancellationToken::new();
        let mut answers = 0u64;
        {
            let restore = crate::commands::podman::run_recording(&mut cmd, RECORD_GUARD, &never);
            let ask = async {
                loop {
                    let req = GuestReq::ping(answers + 1, 0, 0x00FF_FFFF, b'*');
                    let wait = Duration::from_millis(500);
                    if let Ok(reply) = vsock_guest_rpc(&sock, GUEST_VSOCK_PORT, req, wait).await {
                        answers += u64::from(reply.verify_mac(guest_key, answers + 1));
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::select! {
                done = restore => done?,
                () = ask => unreachable!("asking never ends"),
            }
        }
        anyhow::ensure!(
            crate::storage::write_set::Target::installed(&dir)?
                .recorded()
                .is_some(),
            "the recording restore left no set"
        );
        anyhow::ensure!(answers > 0, "the recording clone answered no PING");
        Ok(Some(answers))
    };
    match recorded.await {
        Ok(None) => {}
        Ok(Some(answers)) => {
            info!(store = %store_dir.display(), %tag, answers, "recorded the starts base write set")
        }
        Err(e) => {
            warn!(store = %store_dir.display(), %tag, error = %format!("{e:#}"), "could not record the starts base write set")
        }
    }
}

/// The tag the board restores. With `--image` each store gets a base made from it; without, the
/// stores already hold `--snapshot`.
async fn prepare_base_snapshot<'a>(
    fcvm_bin: &Path,
    snapshot: Option<String>,
    image: Option<&str>,
    stores: impl Iterator<Item = &'a Path>,
    run_id: &str,
) -> Result<Option<String>> {
    let mut seen = HashSet::new();
    // By the directory, not its name, as `start_store_pools` does.
    let stores: Vec<&Path> = stores
        .filter(|dir| seen.insert(std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())))
        .collect();
    let tag = match (image, snapshot) {
        (Some(image), snapshot) => {
            let tag = snapshot.unwrap_or_else(|| "starts-base".to_string());
            for store_dir in &stores {
                let key = &DEFAULT_GUEST_KEY;
                ensure_base_snapshot(fcvm_bin, store_dir, image, &tag, run_id, key).await?;
            }
            tag
        }
        (None, Some(tag)) => tag,
        (None, None) => return Ok(None),
    };
    // Before any start: a start that holds a generation's recording runs without a set.
    futures_util::future::join_all(stores.iter().map(|store_dir| {
        record_base_write_set(fcvm_bin, store_dir, &tag, run_id, &DEFAULT_GUEST_KEY)
    }))
    .await;
    Ok(Some(tag))
}

pub async fn run(args: FleetStartsDemoArgs) -> Result<()> {
    if args.snapshot.is_none() && args.image.is_none() && args.sim_unix_sock.is_none() {
        bail!("--snapshot <tag>, --image <ref>, or --sim-unix-sock <path> is required");
    }
    let stores_raw = if args.stores.is_empty() {
        vec![crate::paths::data_dir()]
    } else {
        args.stores.clone()
    };
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let slots = store_slots(
        args.max_inflight_per_store,
        default_slots(std::env::consts::ARCH, cpus),
        stores_raw.len(),
    );
    info!(
        slots,
        stores = stores_raw.len(),
        cpus,
        "admission slots of each store"
    );
    let stores: Vec<(PathBuf, Arc<Semaphore>)> = stores_raw
        .into_iter()
        .map(|p| (p, Arc::new(Semaphore::new(slots))))
        .collect();

    let remember_store = args
        .remember_store
        .unwrap_or_else(|| stores.last().unwrap().0.clone());
    let remember_store = if remember_store.is_absolute() {
        remember_store
    } else {
        std::env::current_dir()
            .context("resolve current directory for remember store")?
            .join(remember_store)
    };
    ensure_stores(stores.iter().map(|(dir, _)| dir.as_path()), &remember_store)?;
    if let Some(mem_dir) = &args.remember_memory_dir {
        crate::paths::ensure_dir(mem_dir)
            .with_context(|| format!("create --remember-memory-dir {}", mem_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(mem_dir, std::fs::Permissions::from_mode(0o700))
                .with_context(|| {
                    format!("chmod 0700 --remember-memory-dir {}", mem_dir.display())
                })?;
        }
    }
    let remember_owner_dir = crate::reclaim::owner_dir_in(&remember_store)
        .with_context(|| format!("open reclaim owner dir in {}", remember_store.display()))?;
    // Reclaim any Remember checkpoints (and their external tmpfs memory files) abandoned by a
    // previously stopped or SIGKILLed starts-demo process before starting a new run.
    let _ = crate::reclaim::reclaim_abandoned_in(&remember_owner_dir).await;
    let admission_slots = slots.saturating_mul(stores.len());
    let remember_sem = Arc::new(Semaphore::new(remember_slots(args.rate, admission_slots)));
    let fcvm_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("fcvm"));
    let engine =
        SharedEngine::new_with_simulated(stores.len().max(1) as u16, args.sim_unix_sock.is_some());
    if let Ok(token) = std::env::var(ADMIT_TOKEN_ENV) {
        if !token.is_empty() {
            engine.require_admit_token(token);
        }
    }
    let run_id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();

    let snapshot = if args.sim_unix_sock.is_some() {
        args.snapshot
    } else {
        let dirs = stores
            .iter()
            .map(|(dir, _)| dir.as_path())
            .chain([remember_store.as_path()]);
        prepare_base_snapshot(
            &fcvm_bin,
            args.snapshot,
            args.image.as_deref(),
            dirs,
            &run_id,
        )
        .await?
    };

    // One namespace pool per store, held until `run` returns: dropping `_pools` kills them, and
    // PR_SET_PDEATHSIG does if this process dies.
    let _pools = if args.netpool_slots > 0 && args.sim_unix_sock.is_none() {
        let remember = (remember_store.as_path(), remember_sem.available_permits());
        start_store_pools(&fcvm_bin, &stores, remember, args.netpool_slots)
    } else {
        tokio::task::JoinSet::new()
    };

    let remember_owner_id = format!("starts-demo-{run_id}");
    let remember_owner = crate::reclaim::Owner::begin_in(&remember_owner_dir, &remember_owner_id)
        .with_context(|| format!("begin reclaim owner {remember_owner_id}"))?;
    let cfg = Arc::new(WorkerConfig {
        fcvm_bin,
        run_id,
        snapshot,
        clone_cgroups: clone_cgroups(),
        reaping: Arc::new(Semaphore::new(reaping_slots(&stores))),
        stores,
        remember_store,
        remember_sem,
        #[cfg(test)]
        sim_remember_hold: Duration::ZERO,
        #[cfg(test)]
        sim_remember_fail: None,
        remember_memory_dir: args.remember_memory_dir,
        remember_owner_id,
        remember_owner: Some(remember_owner),
        sim_unix_sock: args.sim_unix_sock,
        lease_ms: args.lease_ms,
        guest_key: DEFAULT_GUEST_KEY,
    });

    // Public TLS listeners are bound before the private listener so once `/healthz` answers,
    // every public address is serving `/starts/v1` and `/starts/audit`.
    let mut public = tokio::task::JoinSet::new();
    if !args.tls_listen.is_empty() {
        let file = args
            .tls_file
            .as_deref()
            .context("--tls-listen needs --tls-file")?;
        let certs = crate::fleet::aggregate::tls::CertFile::load(file)?;
        tokio::spawn(
            certs
                .clone()
                .watch(crate::fleet::aggregate::tls::RELOAD, "starts"),
        );
        for addr in &args.tls_listen {
            let l = crate::fleet::aggregate::tls::TlsListener::bind(addr, certs.clone()).await?;
            info!(local = %l.address(), "starts-demo serving TLS");
            let app = public_router(Arc::clone(&engine));
            let addr = addr.clone();
            public.spawn(async move { (addr, axum::serve(l, app).await) });
        }
    }

    let (rec_tx, rec_rx) = mpsc::channel(4096);
    tokio::spawn(run_aggregator(Arc::clone(&engine), rec_rx));
    tokio::spawn(run_launcher(
        Arc::clone(&engine),
        cfg,
        args.rate,
        args.idle_pause,
        rec_tx,
    ));

    let listener = crate::fleet::plain::bind(&args.listen).await?;
    let local = listener.local_addr()?;
    info!(%local, rate = args.rate, idle_pause = args.idle_pause, "starts-demo server listening");
    let result = tokio::select! {
        r = axum::serve(listener, build_router(engine)) => r.map_err(anyhow::Error::from),
        Some(r) = public.join_next() => match r {
            Ok((addr, Ok(()))) => Err(anyhow::anyhow!("starts-demo TLS listener on {addr} stopped")),
            Ok((addr, Err(e))) => Err(anyhow::Error::from(e).context(format!("serving starts-demo TLS on {addr}"))),
            Err(e) => Err(anyhow::Error::from(e)),
        },
    };
    warn!("starts-demo exited");
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    fn test_cfg(
        dir: &Path,
        sim_sock: Option<PathBuf>,
        max_inflight: usize,
        lease_ms: u64,
    ) -> Arc<WorkerConfig> {
        let run_id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        let owner_id = format!("starts-demo-{run_id}");
        let owner_dir = crate::reclaim::owner_dir_in(dir).unwrap();
        let owner = crate::reclaim::Owner::begin_in(&owner_dir, &owner_id).unwrap();
        Arc::new(WorkerConfig {
            fcvm_bin: PathBuf::from("fcvm"),
            run_id,
            snapshot: None,
            stores: vec![(dir.to_path_buf(), Arc::new(Semaphore::new(max_inflight)))],
            clone_cgroups: Vec::new(),
            reaping: Arc::new(Semaphore::new(max_inflight)),
            remember_store: dir.to_path_buf(),
            remember_sem: Arc::new(Semaphore::new(4)),
            #[cfg(test)]
            sim_remember_hold: Duration::ZERO,
            #[cfg(test)]
            sim_remember_fail: None,
            remember_memory_dir: None,
            remember_owner_id: owner_id,
            remember_owner: Some(owner),
            sim_unix_sock: sim_sock,
            lease_ms,
            guest_key: DEFAULT_GUEST_KEY,
        })
    }

    #[tokio::test]
    async fn real_guest_rpc_and_binary_stream_produce_verified_digest() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("guest.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server_task = tokio::spawn(async move {
            let state = Arc::new(Mutex::new(GuestState::new(DEFAULT_GUEST_KEY, 9001)));
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    let mut buf = [0u8; GUEST_FRAME_LEN];
                    while stream.read_exact(&mut buf).await.is_ok() {
                        let Ok(req) = GuestReq::decode(&buf) else {
                            break;
                        };
                        let reply = st.lock().unwrap().handle(req, 100, None);
                        if stream.write_all(&reply.encode()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let engine = SharedEngine::new(1);
        let cfg = test_cfg(dir.path(), Some(sock), 8, 2000);

        let (rec_tx, rec_rx) = mpsc::channel(256);
        let agg = tokio::spawn(run_aggregator(Arc::clone(&engine), rec_rx));
        let mut sub = engine.tx.subscribe();

        let mut rr = 0usize;
        for i in 0..20u16 {
            let (slot, permit) = try_acquire_store_permit(&cfg, &mut rr).unwrap();
            let done = execute_real_vm_cycle(
                &engine,
                &cfg,
                slot,
                permit,
                engine.current_board_rev(),
                TileTarget {
                    tile: i,
                    r: 245,
                    g: 166,
                    b: 35,
                    glyph: b'A',
                },
                u32::from(i) + 1,
                engine.next_nonce(),
                false,
            )
            .await;
            assert_ne!(done.rec.flags & REC_FLAG_VERIFIED_MAC, 0);
            assert_eq!(done.rec.flags & REC_FLAG_FAILED, 0);
            rec_tx.send(done).await.unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_tick = false;
        while Instant::now() < deadline {
            let raw = tokio::time::timeout(Duration::from_secs(2), sub.recv())
                .await
                .expect("timed out waiting for FSTR tick")
                .unwrap();
            let frame = StreamFrame::decode(&raw).unwrap();
            if let StreamPayload::Tick(recs) = frame.payload {
                assert!(!recs.is_empty());
                assert!(recs.iter().all(|r| (r.flags & REC_FLAG_VERIFIED_MAC) != 0));
                saw_tick = true;
                break;
            }
        }
        assert!(saw_tick, "expected Tick frame within 2 s");

        agg.abort();
        server_task.abort();
    }

    #[tokio::test]
    async fn aggregator_buckets_straddling_records_into_their_pong_second() {
        let engine = SharedEngine::new(1);
        let (rec_tx, rec_rx) = mpsc::channel(32);
        let agg = tokio::spawn(run_aggregator(Arc::clone(&engine), rec_rx));
        let mut sub = engine.tx.subscribe();

        loop {
            let sub_us = unix_us_now() % 1_000_000;
            if (75_000..150_000).contains(&sub_us) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let now_us = unix_us_now();
        let prev_sec = (now_us / 1_000_000) - 1;
        let target_pong_us = prev_sec * 1_000_000 + 950_000;
        let rec = VmRecord {
            tile: 7,
            r: 235,
            g: 75,
            b: 65,
            glyph: b'7',
            host_idx: 0,
            flags: REC_FLAG_VERIFIED_MAC,
            vm_seq: 42,
            gen: 1,
            t_start_du: 0,
            d_ready_us: 250,
            d_ping_us: 0,
            d_pong_us: 250,
            d_gone_us: 1_000,
            mac_tag: 0xdead_beef,
            nonce_lo: 0x1234_5678,
        };
        let late_rec = CompletedVm {
            t_start_us: target_pong_us - 500,
            board_rev: engine.current_board_rev(),
            beat_err_us: None,
            rec,
            _teardown_guard: Some(engine.begin_teardown(prev_sec)),
        };
        rec_tx.send(late_rec).await.unwrap();

        let mut client_buckets: BTreeMap<u64, (Digest64, u32)> = BTreeMap::new();
        let mut saw_late_rec_in_summary = false;
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            let Ok(Ok(raw)) = tokio::time::timeout(Duration::from_millis(200), sub.recv()).await
            else {
                continue;
            };
            let frame = StreamFrame::decode(&raw).unwrap();
            match frame.payload {
                StreamPayload::Tick(recs) => {
                    for r in recs {
                        let start_to_pong = u64::from(r.d_ready_us)
                            + u64::from(r.d_ping_us)
                            + u64::from(r.d_pong_us);
                        let t_pong_us =
                            (frame.base_us as i64 + i64::from(r.t_start_du) + start_to_pong as i64)
                                .max(0) as u64;
                        let sec = t_pong_us / 1_000_000;
                        let entry = client_buckets
                            .entry(sec)
                            .or_insert_with(|| (Digest64::new(), 0));
                        entry.0.update_record(&r);
                        entry.1 += 1;
                    }
                }
                StreamPayload::SecondSummary(s) => {
                    if let Some((d, cnt)) = client_buckets.get(&s.sec_unix) {
                        assert_eq!(s.verified_count, *cnt);
                        assert_eq!(s.digest_fnv64, d.finish());
                        if s.sec_unix == prev_sec && *cnt == 1 {
                            saw_late_rec_in_summary = true;
                        }
                    } else if s.verified_count > 0 {
                        panic!(
                            "summary for sec {} had {} records not seen by client",
                            s.sec_unix, s.verified_count
                        );
                    }
                }
                _ => {}
            }
        }
        assert!(saw_late_rec_in_summary);
        agg.abort();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn spawned_children_die_when_parent_exits() {
        // On Linux PR_SET_PDEATHSIG fires when the spawning OS thread exits. Spawning `sleep 30`
        // from a short-lived thread with `arm_pdeathsig` must deliver SIGTERM immediately when
        // that thread returns (without `arm_pdeathsig`, `sleep 30` would remain alive past 1 s).
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = tokio::runtime::Handle::current();
        std::thread::spawn(move || {
            let _guard = handle.enter();
            let mut cmd = Command::new("sleep");
            cmd.arg("30");
            arm_pdeathsig(&mut cmd, libc::SIGTERM);
            let child = cmd.spawn().unwrap();
            tx.send(child).unwrap();
        })
        .join()
        .unwrap();

        let mut child = rx.recv().unwrap();
        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .expect("child armed with arm_pdeathsig survived spawning thread exit")
            .unwrap();
        assert!(
            !status.success(),
            "expected SIGTERM exit from PR_SET_PDEATHSIG, got {status:?}"
        );
    }

    /// The most a test waits for an event before it says which one never came: under the 120 s
    /// nextest gives a test.
    const HANG_GUARD: Duration = Duration::from_secs(60);

    /// Write `script` as an executable `fcvm` in `dir`.
    fn fake_fcvm(dir: &Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join("fake-fcvm.sh");
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    /// A fake `fcvm` that runs as a pool until it is killed, and the lines its processes write
    /// as they start (`pool_line`).
    fn fake_pool_fcvm(
        dir: &Path,
    ) -> (
        PathBuf,
        tokio::io::Lines<BufReader<tokio::net::unix::pipe::Receiver>>,
    ) {
        let started = dir.join("started");
        nix::unistd::mkfifo(&started, nix::sys::stat::Mode::S_IRWXU).unwrap();
        // Open for writing too, so there is no end of file between two writers.
        let lines = tokio::net::unix::pipe::OpenOptions::new()
            .read_write(true)
            .open_receiver(&started)
            .unwrap();
        let fake = fake_fcvm(
            dir,
            &format!(
                "#!/bin/sh\necho \"$*|$FCVM_DATA_DIR|$RUST_LOG|$(stat -L -c %d:%i /proc/$$/fd/2)\" > '{}'\nexec sleep 600\n",
                started.display()
            ),
        );
        (fake, BufReader::new(lines).lines())
    }

    /// What a pool of `slots` in `store` writes: its arguments, its data directory, its log
    /// filter, and its standard error, which is this process's.
    fn pool_line(slots: usize, store: &Path) -> String {
        use std::os::unix::fs::MetadataExt;
        let stderr = std::fs::metadata("/proc/self/fd/2").unwrap();
        format!(
            "netpool serve --slots {slots} --wait|{}|{}|{}:{}",
            store.display(),
            crate::netpool::server::SUPERVISED_LOG,
            stderr.dev(),
            stderr.ino()
        )
    }

    async fn next_line(
        lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::pipe::Receiver>>,
    ) -> String {
        tokio::time::timeout(HANG_GUARD, lines.next_line())
            .await
            .expect("no pool started")
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn a_store_pool_runs_in_its_store_and_dies_with_the_demo() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store-0");
        std::fs::create_dir_all(&store).unwrap();
        let (fake, mut started) = fake_pool_fcvm(dir.path());

        let child = spawn_store_pool(&fake, &store, 80).unwrap();
        // Taken before the pool is handed over: it names this process whatever becomes of it.
        let pool = crate::utils::ChildPidfd::for_child(&child).expect("a pidfd of the pool");
        let pools = watch_store_pools(vec![(store.clone(), child)]);
        assert_eq!(next_line(&mut started).await, pool_line(80, &store));

        // The demo returning drops the set, and the pool goes with it.
        assert!(!pool.has_exited(), "the pool exited on its own");
        drop(pools);
        tokio::time::timeout(HANG_GUARD, pool.exited())
            .await
            .expect("the pool outlived its watcher set");
    }

    /// Remember's clones take pooled namespaces too, when their store is one of its own; a store
    /// known by two names gets one pool, since a second would only wait for its lock.
    #[tokio::test]
    async fn a_separate_remember_store_gets_a_pool_and_a_shared_one_no_second() {
        let dir = tempfile::tempdir().unwrap();
        let [store, remember] = ["store-0", "remember"].map(|name| dir.path().join(name));
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&remember).unwrap();
        let stores = [(store.clone(), Arc::new(Semaphore::new(1)))];
        let (fake, mut started) = fake_pool_fcvm(dir.path());

        let pools = start_store_pools(&fake, &stores, (&remember, 12), 80);
        assert_eq!(pools.len(), 2, "one pool per store");
        let mut served = [next_line(&mut started).await, next_line(&mut started).await];
        served.sort();
        // Remember's is sized by what it admits, not by the other stores' slots.
        assert_eq!(served, [pool_line(24, &remember), pool_line(80, &store)]);

        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&store, &alias).unwrap();
        assert_eq!(start_store_pools(&fake, &stores, (&alias, 12), 80).len(), 1);
    }

    /// The default admission slots of a store follow the host's CPUs: the best count measured on
    /// 96 and on 192 cores with the agent's four stores (#2958), and bounded either side of
    /// them. `--max-inflight-per-store` wins over it.
    #[test]
    fn default_admission_slots_follow_the_cpus() {
        let of_four = |cpus| store_slots(None, default_slots("aarch64", cpus), 4);
        assert_eq!((of_four(96), of_four(192)), (20, 32));
        assert_eq!((of_four(1), of_four(16), of_four(64)), (8, 10, 16));
        assert_eq!((of_four(384), of_four(usize::MAX)), (32, 32));
        for cpus in [1, 96, 192, 384] {
            assert_eq!(store_slots(None, default_slots("x86_64", cpus), 4), 32);
        }
        assert_eq!(store_slots(None, default_slots("aarch64", 192), 1), 128);
        // Three stores do not divide 128: 126 together, not 129.
        assert_eq!(store_slots(None, MAX_DEFAULT_SLOTS, 3), 42);
        assert_eq!(store_slots(Some(40), default_slots("aarch64", 96), 4), 40);
    }

    /// `--max-inflight-per-store` has no upper bound, and a semaphore does: neither a store's
    /// slots nor their sum may pass it.
    #[test]
    fn admission_and_reaping_slots_stay_within_a_semaphore() {
        assert_eq!(store_slots(Some(0), 128, 4), 1);
        let stores = |asked| {
            let slots = store_slots(Some(asked), 128, 9);
            [(); 9].map(|()| (PathBuf::new(), Arc::new(Semaphore::new(slots))))
        };
        assert_eq!(reaping_slots(&stores(32)), 9 * 32);
        // Nine of these pass usize::MAX together.
        let most = Semaphore::new(reaping_slots(&stores(usize::MAX)));
        assert_eq!(most.available_permits(), Semaphore::MAX_PERMITS);
    }

    /// A `starts-base` snapshot made another way is refused, and left as it is: another demo may
    /// be cloning from it.
    #[tokio::test]
    async fn a_base_snapshot_of_another_network_or_memory_size_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let made = dir.path().join("snapshots/starts-base");
        std::fs::create_dir_all(&made).unwrap();
        // It runs nothing: a reuse needs no fcvm, and a refusal must not remake the snapshot.
        let reuse = |network: &'static str, memory_mib: u32, dns: Option<&str>| {
            let config = serde_json::json!({
                "name": "starts-base",
                "vm_id": "x",
                "generation_id": "5d2cb020-b470-498d-a252-f6b6ca75b712",
                "network_boundary_version": crate::storage::snapshot::SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                "container_start_version": crate::storage::snapshot::SNAPSHOT_CONTAINER_START_VERSION,
                "source_vsock_socket_path": "/source/vsock.sock",
                "memory_path": "/m",
                "vmstate_path": "/v",
                "disk_path": "/d",
                "created_at": "2024-01-15T10:30:00Z",
                "snapshot_type": "User",
                "kind": "Full",
                "metadata": {
                    "image": "localhost/fcvm-starts:test",
                    "vcpu": 1,
                    "memory_mib": memory_mib,
                    "network_mode": network,
                    "dns_override": dns,
                    "network_config": { "tap_device": "t", "guest_mac": "AA:BB:CC:DD:EE:FF" }
                }
            })
            .to_string();
            let manifest = made.join("config.json");
            std::fs::write(&manifest, &config).unwrap();
            let store = dir.path();
            async move {
                let reused = ensure_base_snapshot(
                    Path::new("/nonexistent/fcvm"),
                    store,
                    "localhost/fcvm-starts:test",
                    "starts-base",
                    "testrun1",
                    &DEFAULT_GUEST_KEY,
                )
                .await;
                assert_eq!(std::fs::read_to_string(&manifest).unwrap(), config);
                reused.map_err(|e| format!("{e:#}"))
            }
        };
        reuse("rootless", BASE_MEMORY_MIB, None).await.unwrap();
        // One made before the base VM had a name server of its own works, and the operator is told.
        let told = check_base_snapshot(dir.path(), "starts-base")
            .await
            .unwrap();
        assert!(told.is_some_and(|told| told.contains("snapshots delete starts-base")));
        reuse("rootless", BASE_MEMORY_MIB, Some(BASE_DNS))
            .await
            .unwrap();
        let told = check_base_snapshot(dir.path(), "starts-base").await;
        assert_eq!(told.unwrap(), None);
        for (network, memory_mib) in [("bridged", BASE_MEMORY_MIB), ("rootless", 128)] {
            let refused = reuse(network, memory_mib, Some(BASE_DNS))
                .await
                .expect_err("a snapshot made another way was reused");
            for said in [
                network,
                &memory_mib.to_string(),
                "snapshots delete starts-base",
            ] {
                assert!(refused.contains(said), "{said:?} is not in: {refused}");
            }
        }
    }

    #[test]
    fn the_base_snapshot_is_rootless_for_root_too() {
        // A bridged clone builds a namespace and its iptables rules per start and takes no
        // pooled namespace; root ran bridged until the pools.
        let src = include_str!("starts.rs");
        let body = &src[src.find("async fn ensure_base_snapshot(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("let net_mode = \"rootless\";"));
        assert!(!body.contains("\"bridged\""));
    }

    #[tokio::test]
    async fn a_verified_start_gives_back_its_admission_slot_before_teardown() {
        // A start holds its store's admission slot only until its answer is verified: teardown
        // runs on a slot of the reaping pool, so a slow reap no longer holds admission. The
        // reaping pool bounds the VMs still being torn down; when it is full the admission
        // slot is kept until a reap finishes.
        let admission = Arc::new(Semaphore::new(1));
        let reaping = Arc::new(Semaphore::new(1));
        let permit = admission.clone().try_acquire_owned().unwrap();
        let reap = hand_to_reaping(permit, &reaping).await;
        assert_eq!(
            admission.available_permits(),
            1,
            "admission is free while the VM is reaped"
        );
        assert_eq!(reaping.available_permits(), 0);

        let second = admission.clone().try_acquire_owned().unwrap();
        let mut handoff = std::pin::pin!(hand_to_reaping(second, &reaping));
        assert!(
            handoff.as_mut().now_or_never().is_none(),
            "the handoff waits for a reaping slot"
        );
        assert_eq!(
            admission.available_permits(),
            0,
            "a full reaping pool keeps the admission slot"
        );
        drop(reap);
        let _second_reap = handoff.await;
        assert_eq!(admission.available_permits(), 1);
    }

    #[test]
    fn a_clone_makes_no_cgroup_scope_of_its_own() {
        let cmd = clone_command(
            Path::new("/fcvm"),
            "snap",
            "starts-1",
            Path::new("/vsock"),
            Path::new("/store"),
            Some(Path::new("fcvm.slice/starts-clones-3")),
        );
        let envs: std::collections::HashMap<_, _> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(|v| v.to_owned())))
            .collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new(crate::cgroup::PARENT_ENV)),
            Some(&Some("none".into())),
            "a clone makes no scope under one shared parent"
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new(crate::cgroup::JOIN_ENV)),
            Some(&Some("fcvm.slice/starts-clones-3".into())),
            "it joins the lasting group it was given"
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("FCVM_DATA_DIR")),
            Some(&Some("/store".into()))
        );
    }

    /// Consecutive starts go to different cgroups, so clones started in a row do not share a page
    /// LRU and its lock; with no groups a clone stays in the demo's cgroup.
    #[test]
    fn the_real_start_spreads_its_clones_over_the_cgroups() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg(dir.path(), None, 1, 1_000);
        assert_eq!(cfg.clone_cgroup(7), None);
        Arc::get_mut(&mut cfg).unwrap().clone_cgroups = vec!["a".into(), "b".into()];
        let given: Vec<_> = (0..3).map(|seq| cfg.clone_cgroup(seq).unwrap()).collect();
        assert_eq!(given, ["a", "b", "a"].map(Path::new));

        let src = include_str!("starts.rs");
        let body = &src[src.find("async fn execute_real_vm_cycle(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("cfg.clone_cgroup(vm_seq),"));
    }

    /// Answer as a guest signing with `key` behind Firecracker's host vsock socket.
    async fn serve_vsock_guest(listener: UnixListener, key: [u8; 32]) {
        let state = Arc::new(Mutex::new(GuestState::new(key, 4242)));
        while let Ok((stream, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut read = BufReader::new(read);
                let mut connect = String::new();
                if read.read_line(&mut connect).await.is_err() || !connect.starts_with("CONNECT ") {
                    return;
                }
                if write.write_all(b"OK 5000\n").await.is_err() {
                    return;
                }
                let mut buf = [0u8; GUEST_FRAME_LEN];
                if read.read_exact(&mut buf).await.is_err() {
                    return;
                }
                if let Ok(req) = GuestReq::decode(&buf) {
                    let reply = state.lock().unwrap().handle(req, 100, None);
                    let _ = write.write_all(&reply.encode()).await;
                }
            });
        }
    }

    /// One real start, holding its store's only admission slot, of a fake clone whose guest signs
    /// with `guest_key`. The clone ignores SIGTERM, so its teardown lasts until the SIGKILL.
    fn start_of_a_clone_that_ignores_sigterm(
        dir: &Path,
        guest_key: [u8; 32],
    ) -> (Arc<WorkerConfig>, tokio::task::JoinHandle<CompletedVm>) {
        let guest = dir.join("guest.sock");
        tokio::spawn(serve_vsock_guest(
            UnixListener::bind(&guest).unwrap(),
            guest_key,
        ));
        let fake = fake_fcvm(
            dir,
            &format!(
                "#!/bin/sh\ntrap '' TERM\nwhile [ \"$1\" != --vsock-dir ]; do shift; done\n\
                 ln -s '{}' \"$2/vsock.sock\"\nexec sleep 600\n",
                guest.display()
            ),
        );
        let mut cfg = test_cfg(dir, None, 1, HANG_GUARD.as_millis() as u64);
        {
            let cfg = Arc::get_mut(&mut cfg).unwrap();
            cfg.fcvm_bin = fake;
            cfg.snapshot = Some("starts-base".into());
        }
        let permit = cfg.stores[0].1.clone().try_acquire_owned().unwrap();
        let start = tokio::spawn({
            let cfg = Arc::clone(&cfg);
            async move {
                let engine = SharedEngine::new(1);
                let target = TileTarget {
                    tile: 0,
                    r: 1,
                    g: 2,
                    b: 3,
                    glyph: b'0',
                };
                execute_real_vm_cycle(&engine, &cfg, 0, permit, 0, target, 1, 7, false).await
            }
        });
        (cfg, start)
    }

    #[tokio::test]
    async fn a_verified_start_frees_its_admission_slot_while_its_vm_is_torn_down() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, start) = start_of_a_clone_that_ignores_sigterm(dir.path(), DEFAULT_GUEST_KEY);
        let _slot = tokio::time::timeout(HANG_GUARD, cfg.stores[0].1.acquire())
            .await
            .expect("the start never gave its admission slot back");
        assert!(
            !start.is_finished(),
            "the admission slot came back only after the VM was gone"
        );
        assert_eq!(cfg.reaping.available_permits(), 0, "a reaping slot is held");
        let done = start.await.unwrap();
        assert_ne!(done.rec.flags & REC_FLAG_VERIFIED_MAC, 0);
        assert_eq!(cfg.reaping.available_permits(), 1);
    }

    /// Only a verified start waits for a reaping slot: a failed one is torn down at once on its
    /// admission slot, so a full reaping pool cannot delay it.
    #[tokio::test]
    async fn a_failed_start_is_torn_down_on_its_admission_slot() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, start) = start_of_a_clone_that_ignores_sigterm(dir.path(), [0; 32]);
        let _full = cfg.reaping.clone().try_acquire_owned().unwrap();
        let _slot = tokio::time::timeout(HANG_GUARD, cfg.stores[0].1.acquire())
            .await
            .expect("the failed start waited for a reaping slot");
        assert!(
            start.is_finished(),
            "the admission slot came back before the VM was gone"
        );
        assert_ne!(start.await.unwrap().rec.flags & REC_FLAG_FAILED, 0);
    }

    /// The real start spawns its clone with no `pre_exec` hook, so std uses `posix_spawn`
    /// (vfork) instead of fork, and the clone arms its own parent-death signal from
    /// `FCVM_EXIT_WITH_PARENT`.
    #[test]
    fn the_real_start_spawns_its_clone_without_a_fork() {
        let src = include_str!("starts.rs");
        let body = &src[src.find("async fn execute_real_vm_cycle(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let build = body.find("clone_command(").unwrap();
        let spawn = body[build..].find("cmd.spawn()").expect("the start spawns") + build;
        assert!(
            !body[build..spawn].contains("pre_exec")
                && !body[build..spawn].contains("arm_pdeathsig"),
            "a pre_exec hook on the clone's command makes std fork: {}",
            &body[build..spawn]
        );
        let cmd = clone_command(
            Path::new("/fcvm"),
            "snap",
            "starts-1",
            Path::new("/vsock"),
            Path::new("/store"),
            Some(Path::new("fcvm.slice/starts-clones-3")),
        );
        let envs: HashMap<_, _> = cmd.as_std().get_envs().collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new(crate::utils::EXIT_WITH_PARENT_ENV)),
            Some(&Some(
                std::ffi::OsString::from(std::process::id().to_string()).as_os_str()
            ))
        );
    }

    /// A launcher out of admission slots takes the next one a store gives back, before its
    /// tick ends, instead of waiting for the next tick.
    #[tokio::test]
    async fn the_launcher_takes_a_slot_as_soon_as_a_store_gives_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg(dir.path(), None, 1, 1_000);
        Arc::get_mut(&mut cfg)
            .unwrap()
            .stores
            .push((dir.path().to_path_buf(), Arc::new(Semaphore::new(1))));
        let held0 = cfg.stores[0].1.clone().try_acquire_owned().unwrap();
        let _held1 = cfg.stores[1].1.clone().try_acquire_owned().unwrap();
        let mut rr = 1;
        let mut waiter = std::pin::pin!(acquire_store_permit_until(
            &cfg,
            &mut rr,
            tokio::time::Instant::now() + HANG_GUARD,
        ));
        assert!(
            waiter.as_mut().now_or_never().is_none(),
            "no store has a free slot yet"
        );
        drop(held0);
        let (slot, _taken) = waiter
            .await
            .expect("the slot store 0 gave back (hang guard: the deadline returns None)");
        assert_eq!(slot, 0);
        let mut rr = 0;
        assert!(
            acquire_store_permit_until(&cfg, &mut rr, tokio::time::Instant::now())
                .await
                .is_none()
        );
    }

    /// The Ping launcher waits for a freed slot within its tick (`acquire_store_permit_until`)
    /// instead of giving up the tick when every store is full.
    #[test]
    fn the_ping_launcher_waits_for_a_freed_slot_within_its_tick() {
        let src = include_str!("starts.rs");
        let launcher = &src[src.find("async fn run_launcher(").unwrap()..];
        let ping = &launcher[launcher.find("StartsMode::Ping => {").unwrap()..];
        let ping = &ping[..ping.find("StartsMode::Show =>").unwrap()];
        assert!(ping.contains("acquire_store_permit_until(&cfg, &mut store_rr, tick_end).await"));
        assert!(!ping.contains("try_acquire_store_permit("));
    }

    #[test]
    fn the_demo_makes_its_stores_as_data_directories() {
        // A store is a data directory (FCVM_DATA_DIR for its clones and pool), made with its
        // reclaim area in one rename, so nothing sees it empty.
        let src = include_str!("starts.rs");
        let body = &src[src.find("pub async fn run(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("ensure_stores("));
        assert!(!body.contains("crate::paths::ensure_dir(store_dir)"));
    }
    #[test]
    fn a_store_is_a_subvolume_of_its_own() {
        // Every clone reflinks its disk and unlinks it again in its store. On the data
        // directory's own tree those queue on one root lock with every other VM's disk work.
        let dir = crate::storage::disk::btrfs_tempdir();
        let store = dir.path().join("starts/store-0");
        assert!(matches!(
            ensure_store(&store).unwrap(),
            crate::paths::DataDirKind::NewSubvolume
        ));
        assert!(crate::storage::disk::is_btrfs_subvolume(&store));
        assert!(store.join(crate::reclaim::AREA).is_dir());
        ensure_store(&store).unwrap();
    }

    /// Remember's store is one of `--stores` or a store of its own (`--remember-store`). Its own
    /// is a subvolume too, and every store gets one line, whatever names it has.
    #[test]
    fn a_separate_remember_store_is_a_subvolume_and_every_store_is_logged_once() {
        #[derive(Clone, Default)]
        struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = crate::storage::disk::btrfs_tempdir();
        let logged = |stores: &[&Path], remember: &Path| {
            let out = Sink::default();
            let writer = out.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                ensure_stores(stores.iter().copied(), remember).unwrap()
            });
            let out = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
            out.lines().filter(|l| l.contains("starts store: ")).count()
        };
        let (a, b, own) = (
            dir.path().join("a"),
            dir.path().join("b"),
            dir.path().join("own"),
        );
        assert_eq!(logged(&[&a, &b], &own), 3);
        for store in [&a, &b, &own] {
            assert!(crate::storage::disk::is_btrfs_subvolume(store), "{store:?}");
        }
        // The same directory under another name is the same store.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&b, &link).unwrap();
        assert_eq!(logged(&[&a, &b], &link), 2);
        assert_eq!(logged(&[&a, &b], &b), 2);
    }

    #[tokio::test]
    async fn try_acquire_store_permit_skips_when_all_stores_saturated() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_cfg(dir.path(), None, 2, 1000);
        let mut rr = 0usize;
        let p1 = try_acquire_store_permit(&cfg, &mut rr);
        let p2 = try_acquire_store_permit(&cfg, &mut rr);
        let p3 = try_acquire_store_permit(&cfg, &mut rr);
        assert!(p1.is_some());
        assert!(p2.is_some());
        assert!(
            p3.is_none(),
            "expected None when all store credits are held"
        );
        drop(p1);
        assert!(try_acquire_store_permit(&cfg, &mut rr).is_some());
    }

    #[test]
    fn vm_record_preserves_durations_above_655ms_and_matches_pong_bucket() {
        let t_start_us = 1_700_000_000_300_000u64; // sec S + 300 ms
        let rec = VmRecord {
            tile: 10,
            r: 1,
            g: 2,
            b: 3,
            glyph: b'Z',
            host_idx: 0,
            flags: REC_FLAG_VERIFIED_MAC,
            vm_seq: 1,
            gen: 1,
            t_start_du: 0,
            d_ready_us: 1_100_000, // 1.1 s (> 655.35 ms old u16 cap)
            d_ping_us: 0,
            d_pong_us: 120_000, // 120 ms (> 65.535 ms old u16 cap)
            d_gone_us: 900_000,
            mac_tag: 1,
            nonce_lo: 2,
        };
        let mut bytes = Vec::new();
        rec.write_to(&mut bytes);
        let decoded = VmRecord::read_from(&bytes).unwrap();
        assert_eq!(decoded, rec);
        // 1_700_000_000.300s + 1.100s + 0.120s = 1_700_000_001.520s -> sec S+1.
        assert_eq!(record_pong_sec(t_start_us, &decoded), 1_700_000_001);
    }

    #[tokio::test]
    async fn teardown_guard_in_completed_vm_blocks_close_until_aggregator_accounts_record() {
        let engine = SharedEngine::new(1);
        let (tx, mut rx) = mpsc::channel(4);
        let sec = 1_700_000_050u64;
        let done = CompletedVm {
            t_start_us: sec * 1_000_000 + 500_000,
            board_rev: 1,
            beat_err_us: None,
            rec: failed_record(
                TileTarget {
                    tile: 1,
                    r: 0,
                    g: 0,
                    b: 0,
                    glyph: b' ',
                },
                1,
                0,
                1,
            ),
            _teardown_guard: Some(engine.begin_teardown(sec)),
        };
        tx.send(done).await.unwrap();
        // Even after send completes, the guard inside CompletedVm keeps `sec` protected.
        assert!(engine.has_active_teardown_at_or_before(sec));
        let popped = rx.recv().await.unwrap();
        assert!(engine.has_active_teardown_at_or_before(sec));
        drop(popped);
        assert!(!engine.has_active_teardown_at_or_before(sec));
    }

    #[tokio::test]
    async fn aggregator_counts_delayed_failure_in_open_second_without_leaking_closed_bucket() {
        let engine = SharedEngine::new(1);
        let (rec_tx, rec_rx) = mpsc::channel(16);
        let agg = tokio::spawn(run_aggregator(Arc::clone(&engine), rec_rx));
        let mut sub = engine.tx.subscribe();

        // Send a delayed failure whose start timestamp was 5 seconds in the past (already closed).
        let old_start_us = unix_us_now().saturating_sub(5_000_000);
        let done = CompletedVm {
            t_start_us: old_start_us,
            board_rev: engine.current_board_rev(),
            beat_err_us: None,
            rec: failed_record(
                TileTarget {
                    tile: 2,
                    r: 1,
                    g: 2,
                    b: 3,
                    glyph: b'X',
                },
                9,
                0,
                99,
            ),
            _teardown_guard: None,
        };
        rec_tx.send(done).await.unwrap();

        let mut saw_failed_summary = false;
        let deadline = Instant::now() + Duration::from_millis(2000);
        while Instant::now() < deadline {
            if let Ok(Ok(raw)) = tokio::time::timeout(Duration::from_millis(200), sub.recv()).await
            {
                if let Ok(StreamFrame {
                    payload: StreamPayload::SecondSummary(s),
                    ..
                }) = StreamFrame::decode(&raw)
                {
                    if s.failed_count == 1 {
                        saw_failed_summary = true;
                        break;
                    }
                }
            }
        }
        assert!(
            saw_failed_summary,
            "delayed failure should be counted in an open summary"
        );
        agg.abort();
    }

    #[tokio::test]
    async fn expired_lease_rejects_late_reply_and_emits_failed_record() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("slow.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server_task = tokio::spawn(async move {
            let state = Arc::new(Mutex::new(GuestState::new(DEFAULT_GUEST_KEY, 9002)));
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; GUEST_FRAME_LEN];
                if stream.read_exact(&mut buf).await.is_ok() {
                    // Sleep longer than the 50 ms lease before replying.
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let req = GuestReq::decode(&buf).unwrap();
                    let reply = state.lock().unwrap().handle(req, 100, None);
                    let _ = stream.write_all(&reply.encode()).await;
                }
            }
        });

        let engine = SharedEngine::new(1);
        let cfg = test_cfg(dir.path(), Some(sock), 4, 50);
        let mut rr = 0usize;
        let (slot, permit) = try_acquire_store_permit(&cfg, &mut rr).unwrap();
        let done = execute_real_vm_cycle(
            &engine,
            &cfg,
            slot,
            permit,
            engine.current_board_rev(),
            TileTarget {
                tile: 4,
                r: 255,
                g: 0,
                b: 0,
                glyph: b'!',
            },
            1,
            engine.next_nonce(),
            false,
        )
        .await;
        assert_ne!(done.rec.flags & REC_FLAG_FAILED, 0);
        assert_eq!(done.rec.flags & REC_FLAG_VERIFIED_MAC, 0);
        server_task.abort();
    }

    #[tokio::test]
    async fn reap_child_on_timeout_terminates_and_waits_for_helper() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30").kill_on_drop(true);
        arm_pdeathsig(&mut cmd, libc::SIGTERM);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id().unwrap();

        let status = wait_child_with_timeout(&mut child, Duration::from_millis(50))
            .await
            .unwrap();
        assert!(status.is_none(), "expected timeout");
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "helper pid {pid} should be terminated and reaped before returning"
        );
    }

    #[test]
    fn remember_next_snapshot_tag_is_distinct_per_generation_and_run_and_preserves_base() {
        let base = "starts-base";
        let g1_a = remember_gen_tag(base, "aaaa1111", 4, 1);
        let g2_a = remember_gen_tag(base, "aaaa1111", 4, 2);
        let g3_a = remember_gen_tag(base, "aaaa1111", 4, 3);
        let g4_a = remember_gen_tag(base, "aaaa1111", 4, 4);
        let g1_b = remember_gen_tag(base, "bbbb2222", 4, 1);
        assert_ne!(g1_a, base);
        assert_ne!(g2_a, base);
        assert_ne!(g1_a, g2_a);
        assert_eq!(g3_a, g1_a, "generations alternate across two bounded slots");
        assert_eq!(g4_a, g2_a, "generations alternate across two bounded slots");
        assert_ne!(g1_a, g1_b);
        assert!(is_owned_remember_tag(base, "aaaa1111", &g1_a));
        assert!(!is_owned_remember_tag(base, "aaaa1111", base));
        assert!(!is_owned_remember_tag(base, "aaaa1111", &g1_b));

        // Even a 128-byte base tag stays strictly within the 128-byte snapshot name limit
        // and distinct long bases with the same prefix do not collide.
        let long_a = format!("{}-a", "x".repeat(126));
        let long_b = format!("{}-b", "x".repeat(126));
        assert_eq!(long_a.len(), 128);
        let tag_a = remember_gen_tag(&long_a, "aaaa1111", 35, 1);
        let tag_b = remember_gen_tag(&long_b, "aaaa1111", 35, 1);
        assert!(
            tag_a.len() <= 128,
            "generated tag {} exceeds 128 bytes ({})",
            tag_a,
            tag_a.len()
        );
        assert_ne!(tag_a, tag_b);
        assert!(is_owned_remember_tag(&long_a, "aaaa1111", &tag_a));
        assert!(!is_owned_remember_tag(&long_b, "aaaa1111", &tag_a));
    }

    #[tokio::test]
    async fn sim_remember_lineages_verify_get_before_set_independently() {
        let dir = tempfile::tempdir().unwrap();
        let engine = SharedEngine::new(1);
        let cfg = test_cfg(dir.path(), Some(dir.path().join("unused.sock")), 4, 2000);

        let lin0 = Arc::new(tokio::sync::Mutex::new(RememberLineage {
            idx: 0,
            tile: remember_tile_index(0),
            snapshot_tag: "base".into(),
            base_tag: "base".into(),
            gen: 0,
            r: 0,
            g: 0,
            b: 0,
            disk_persisted: false,
            chosen: false,
            chain: CHAIN_ZERO,
            last_pid: 0,
            prev_pid: 0,
            sim_checkpoint: None,
            sim_drop_next_set_reply: false,
        }));
        let lin1 = Arc::new(tokio::sync::Mutex::new(RememberLineage {
            idx: 1,
            tile: remember_tile_index(1),
            snapshot_tag: "base".into(),
            base_tag: "base".into(),
            gen: 0,
            r: 0,
            g: 0,
            b: 0,
            disk_persisted: false,
            chosen: false,
            chain: CHAIN_ZERO,
            last_pid: 0,
            prev_pid: 0,
            sim_checkpoint: None,
            sim_drop_next_set_reply: false,
        }));

        for expected_gen in 1..=3u32 {
            let p0 = cfg.remember_sem.clone().try_acquire_owned().unwrap();
            let p1 = cfg.remember_sem.clone().try_acquire_owned().unwrap();
            let (d0, d1) = tokio::join!(
                execute_remember_step(
                    &engine,
                    &cfg,
                    p0,
                    lin0.clone().lock_owned().await,
                    1,
                    expected_gen * 10,
                    engine.next_nonce(),
                    engine.next_nonce(),
                    true,
                ),
                execute_remember_step(
                    &engine,
                    &cfg,
                    p1,
                    lin1.clone().lock_owned().await,
                    1,
                    expected_gen * 10 + 1,
                    engine.next_nonce(),
                    engine.next_nonce(),
                    true,
                ),
            );
            for d in [d0, d1] {
                assert_ne!(d.rec.flags & REC_FLAG_VERIFIED_MAC, 0);
                assert_ne!(d.rec.flags & REC_FLAG_REMEMBER_GET_OK, 0);
                assert_ne!(d.rec.flags & REC_FLAG_DISK_VERIFIED, 0);
                assert_eq!(d.rec.gen, expected_gen);
            }
        }
        assert_ne!(lin0.lock().await.chain, lin1.lock().await.chain);
    }

    #[tokio::test]
    async fn stale_board_rev_completion_updates_audit_without_overwriting_new_scene() {
        let engine = SharedEngine::new(1);
        engine.set_mode(StartsMode::Ping);
        engine.set_scene(0);
        let (rec_tx, rec_rx) = mpsc::channel(16);
        let agg = tokio::spawn(run_aggregator(Arc::clone(&engine), rec_rx));
        let mut sub = engine.tx.subscribe();

        let old_rev = engine.current_board_rev();
        // Paint tile 5 green in the current board, then switch scene (advancing board_rev).
        {
            let mut st = engine.board_state.lock().unwrap();
            st.board[5 * 4] = 46;
            st.board[5 * 4 + 1] = 196;
            st.board[5 * 4 + 2] = 134;
            st.board[5 * 4 + 3] = b'G';
        }
        assert!(engine.set_scene(1));

        let now_us = unix_us_now();
        let stale = CompletedVm {
            t_start_us: now_us.saturating_sub(1_000),
            board_rev: old_rev,
            beat_err_us: None,
            rec: VmRecord {
                tile: 5,
                r: 235,
                g: 75,
                b: 65,
                glyph: b'R',
                host_idx: 0,
                flags: REC_FLAG_VERIFIED_MAC,
                vm_seq: 77,
                gen: 1,
                t_start_du: 0,
                d_ready_us: 500,
                d_ping_us: 0,
                d_pong_us: 100,
                d_gone_us: 200,
                mac_tag: 0xabcd,
                nonce_lo: 0x1234,
            },
            _teardown_guard: None,
        };
        rec_tx.send(stale).await.unwrap();

        let mut saw_keyframe_green = false;
        let mut saw_stale_tick = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && (!saw_keyframe_green || !saw_stale_tick) {
            let raw = tokio::time::timeout(Duration::from_secs(2), sub.recv())
                .await
                .expect("frame timeout")
                .unwrap();
            let frame = StreamFrame::decode(&raw).unwrap();
            match frame.payload {
                StreamPayload::Keyframe { board, .. } => {
                    assert_eq!(
                        (
                            board[5 * 4],
                            board[5 * 4 + 1],
                            board[5 * 4 + 2],
                            board[5 * 4 + 3]
                        ),
                        (46, 196, 134, b'G'),
                        "transition keyframe must never contain superseded receipt pixels"
                    );
                    saw_keyframe_green = true;
                }
                StreamPayload::Tick(recs) => {
                    assert_eq!(recs.len(), 1);
                    assert_ne!(recs[0].flags & REC_FLAG_STALE_BOARD, 0);
                    saw_stale_tick = true;
                }
                _ => {}
            }
        }
        assert!(saw_keyframe_green && saw_stale_tick);
        // Server board tile 5 must still hold the newer scene's green pixel, not stale red.
        let b = engine.board_copy();
        assert_eq!(
            (b[5 * 4], b[5 * 4 + 1], b[5 * 4 + 2], b[5 * 4 + 3]),
            (46, 196, 134, b'G')
        );
        agg.abort();
    }

    #[test]
    fn launcher_pacing_honors_rates_below_20_per_second() {
        for rate in [1u32, 5, 19, 20, 60] {
            let mut accum = 0u32;
            let mut total = 0u32;
            let mut zero_ticks = 0u32;
            for _ in 0..20 {
                let c = tick_dispatch_count(rate, &mut accum);
                if c == 0 {
                    zero_ticks += 1;
                }
                total += c;
            }
            assert_eq!(
                total, rate,
                "rate={rate} should dispatch exactly {rate}/s over 20 ticks"
            );
            if rate < 20 {
                assert!(zero_ticks > 0, "rate={rate} must emit zero-launch ticks");
            }
        }
    }

    #[tokio::test]
    async fn beat_armed_cycle_holds_until_beat_boundary_and_reports_measured_beat_error() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("beat.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server_task = tokio::spawn(async move {
            let state = Arc::new(Mutex::new(GuestState::new(DEFAULT_GUEST_KEY, 9003)));
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; GUEST_FRAME_LEN];
                if stream.read_exact(&mut buf).await.is_ok() {
                    // Introduce a known 25 ms guest response delay AFTER PING fires at the beat
                    // boundary so the real beat error is independently known to be >= 20,000 us.
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let req = GuestReq::decode(&buf).unwrap();
                    let reply = state.lock().unwrap().handle(req, 100, None);
                    let _ = stream.write_all(&reply.encode()).await;
                }
            }
        });

        let engine = SharedEngine::new(1);
        let cfg = test_cfg(dir.path(), Some(sock), 4, 2000);
        // Start with at least 150 ms before the next 500 ms beat boundary so our independent
        // expected beat target matches the boundary selected by `execute_real_vm_cycle`.
        let t_before_us = loop {
            let now = unix_us_now();
            if now % BEAT_PERIOD_US < BEAT_PERIOD_US - 150_000 {
                break now;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let expected_beat_target = next_beat_target_us(t_before_us, BEAT_PERIOD_US);

        let mut rr = 0usize;
        let (slot, permit) = try_acquire_store_permit(&cfg, &mut rr).unwrap();
        let done = execute_real_vm_cycle(
            &engine,
            &cfg,
            slot,
            permit,
            engine.current_board_rev(),
            TileTarget {
                tile: 12,
                r: 245,
                g: 166,
                b: 35,
                glyph: b'*',
            },
            1,
            engine.next_nonce(),
            true,
        )
        .await;
        assert_ne!(done.rec.flags & REC_FLAG_VERIFIED_MAC, 0);
        assert_ne!(done.rec.flags & REC_FLAG_BEAT_ARMED, 0);
        assert!(
            done.rec.d_ping_us > 0,
            "armed cycle must hold until beat boundary"
        );
        let t_pong_us = done.t_start_us
            + u64::from(done.rec.d_ready_us)
            + u64::from(done.rec.d_ping_us)
            + u64::from(done.rec.d_pong_us);
        let independent_expected_err = (t_pong_us as i64 - expected_beat_target as i64)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        assert!(
            independent_expected_err >= 20_000,
            "25 ms post-beat guest delay must produce a nonzero beat error >= 20,000 us, got {independent_expected_err}"
        );
        let measured_err = done
            .beat_err_us
            .expect("armed cycle must measure beat error");
        assert_eq!(
            measured_err, independent_expected_err,
            "worker beat_err_us must match independent (t_pong_us - beat_target_us)"
        );

        // Verify SecBucket reports the exact independent expected beat error rather than masking
        // it with synthetic samples or trusting an unchecked worker value.
        let mut bucket = SecBucket::new();
        bucket.beat_errs.push(measured_err);
        let summary = bucket.into_summary(1_700_000_000, 1, 1);
        assert_eq!(summary.beat_err_p50_us, independent_expected_err);
        assert_eq!(summary.beat_err_p99_us, independent_expected_err);
        server_task.abort();
    }

    #[test]
    fn sec_bucket_reports_exact_single_beat_error_and_magnitude_percentiles() {
        let mut single = SecBucket::new();
        single.beat_errs.push(-735);
        let s1 = single.into_summary(1_700_000_000, 1, 1);
        assert_eq!(s1.beat_err_p50_us, -735);
        assert_eq!(s1.beat_err_p99_us, -735);

        let mut multi = SecBucket::new();
        multi.beat_errs.push(420);
        multi.beat_errs.push(-1500);
        multi.beat_errs.push(100);
        let s2 = multi.into_summary(1_700_000_001, 1, 1);
        assert_eq!(s2.beat_err_p50_us, 420);
        assert_eq!(s2.beat_err_p99_us, -1500);
    }

    #[test]
    fn repeated_mode_and_scene_selections_keep_board_rev_unchanged() {
        let engine = SharedEngine::new(1);
        engine.set_mode(StartsMode::Ping);
        engine.set_scene(0);
        let rev0 = engine.current_board_rev();
        assert!(!engine.set_mode(StartsMode::Ping));
        assert!(!engine.set_scene(0));
        assert_eq!(engine.current_board_rev(), rev0);

        assert!(engine.set_mode(StartsMode::Show));
        let rev1 = engine.current_board_rev();
        assert_eq!(rev1, rev0 + 1);
        assert!(!engine.set_mode(StartsMode::Show));
        assert_eq!(engine.current_board_rev(), rev1);

        assert!(engine.set_scene(4));
        let rev2 = engine.current_board_rev();
        assert_eq!(rev2, rev1 + 1);
        assert!(!engine.set_scene(4));
        assert_eq!(engine.current_board_rev(), rev2);
    }

    #[test]
    fn show_session_rebuilds_paint_deltas_after_leaving_and_returning() {
        let mut show = ShowSessionState::new();
        let paint_base = render_scene_frame(4, 0);
        // Enter Paint (scene 4, rev 2) on a board already matching Paint -> no pending deltas.
        show.refresh(0, 2, 4, &paint_base, 20);
        assert!(show.pending.is_empty());

        // Switch to Ping (rev 3) which mutates tile 10, then return to Show/Paint (rev 4).
        let mut mutated = paint_base.clone();
        mutated[10 * 4] = 235;
        mutated[10 * 4 + 1] = 75;
        mutated[10 * 4 + 2] = 65;
        show.refresh(0, 4, 4, &mutated, 20);
        assert!(
            show.pending.iter().any(|t| t.tile == 10),
            "returning to Show/Paint with a new board_rev must rebuild deltas for tiles changed by Ping"
        );
    }

    #[tokio::test]
    async fn sim_remember_remains_retryable_after_unacknowledged_set() {
        let dir = tempfile::tempdir().unwrap();
        let engine = SharedEngine::new(1);
        let cfg = test_cfg(dir.path(), Some(dir.path().join("unused.sock")), 4, 2000);
        let tile = remember_tile_index(0);
        let lin = Arc::new(tokio::sync::Mutex::new(RememberLineage {
            idx: 0,
            tile,
            snapshot_tag: "base".into(),
            base_tag: "base".into(),
            gen: 0,
            r: 0,
            g: 0,
            b: 0,
            disk_persisted: false,
            chosen: false,
            chain: CHAIN_ZERO,
            last_pid: 0,
            prev_pid: 0,
            sim_checkpoint: None,
            sim_drop_next_set_reply: false,
        }));

        // Gen 1 commits normally (with disk persistence).
        let p1 = cfg.remember_sem.clone().try_acquire_owned().unwrap();
        let d1 = execute_remember_step(
            &engine,
            &cfg,
            p1,
            lin.clone().lock_owned().await,
            1,
            1,
            engine.next_nonce(),
            engine.next_nonce(),
            true,
        )
        .await;
        assert_ne!(d1.rec.flags & REC_FLAG_VERIFIED_MAC, 0);
        assert_eq!(lin.lock().await.gen, 1);

        // Gen 2 attempt: queue a custom viewer color, let guest process SET, then drop SET reply.
        engine.hold_remember_color(tile, (99, 88, 77));
        lin.lock().await.sim_drop_next_set_reply = true;
        let p2 = cfg.remember_sem.clone().try_acquire_owned().unwrap();
        let d2 = execute_remember_step(
            &engine,
            &cfg,
            p2,
            lin.clone().lock_owned().await,
            1,
            2,
            engine.next_nonce(),
            engine.next_nonce(),
            true,
        )
        .await;
        assert_ne!(d2.rec.flags & REC_FLAG_FAILED, 0);
        assert_eq!(lin.lock().await.gen, 1);

        // Retry gen 2: committed state must still be at gen 1 and the queued color must still
        // be present so the retry succeeds with (99, 88, 77) and verified disk continuity.
        let p3 = cfg.remember_sem.clone().try_acquire_owned().unwrap();
        let d3 = execute_remember_step(
            &engine,
            &cfg,
            p3,
            lin.clone().lock_owned().await,
            1,
            3,
            engine.next_nonce(),
            engine.next_nonce(),
            true,
        )
        .await;
        assert_ne!(d3.rec.flags & REC_FLAG_VERIFIED_MAC, 0);
        assert_ne!(d3.rec.flags & REC_FLAG_REMEMBER_GET_OK, 0);
        assert_ne!(d3.rec.flags & REC_FLAG_DISK_VERIFIED, 0);
        assert_eq!(d3.rec.gen, 2);
        assert_eq!((d3.rec.r, d3.rec.g, d3.rec.b), (99, 88, 77));
        assert_eq!(lin.lock().await.gen, 2);
    }

    #[tokio::test]
    async fn server_board_preserves_latest_pong_ordering_over_late_teardown() {
        let engine = SharedEngine::new(1);
        let (rec_tx, rec_rx) = mpsc::channel(16);
        let agg = tokio::spawn(run_aggregator(Arc::clone(&engine), rec_rx));
        let mut sub = engine.tx.subscribe();

        let rev = engine.current_board_rev();
        let now_us = unix_us_now();
        // Newer PONG (green, vm_seq=20, t_pong = now - 50ms) arrives FIRST.
        let newer = CompletedVm {
            t_start_us: now_us.saturating_sub(51_000),
            board_rev: rev,
            beat_err_us: None,
            rec: VmRecord {
                tile: 5,
                r: 46,
                g: 196,
                b: 134,
                glyph: b'G',
                host_idx: 0,
                flags: REC_FLAG_VERIFIED_MAC,
                vm_seq: 20,
                gen: 1,
                t_start_du: 0,
                d_ready_us: 900,
                d_ping_us: 0,
                d_pong_us: 100,
                d_gone_us: 500,
                mac_tag: 0x1111,
                nonce_lo: 0x2222,
            },
            _teardown_guard: None,
        };
        // Older PONG (red, vm_seq=10, t_pong = now - 90ms) arrives SECOND after slow teardown.
        let older = CompletedVm {
            t_start_us: now_us.saturating_sub(91_000),
            board_rev: rev,
            beat_err_us: None,
            rec: VmRecord {
                tile: 5,
                r: 235,
                g: 75,
                b: 65,
                glyph: b'R',
                host_idx: 0,
                flags: REC_FLAG_VERIFIED_MAC,
                vm_seq: 10,
                gen: 1,
                t_start_du: 0,
                d_ready_us: 900,
                d_ping_us: 0,
                d_pong_us: 100,
                d_gone_us: 45_000,
                mac_tag: 0x3333,
                nonce_lo: 0x4444,
            },
            _teardown_guard: None,
        };
        rec_tx.send(newer).await.unwrap();
        rec_tx.send(older).await.unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_tick = false;
        while Instant::now() < deadline {
            let raw = tokio::time::timeout(Duration::from_secs(2), sub.recv())
                .await
                .expect("tick timeout")
                .unwrap();
            let frame = StreamFrame::decode(&raw).unwrap();
            if let StreamPayload::Tick(recs) = frame.payload {
                assert_eq!(recs.len(), 2);
                let green = recs.iter().find(|r| r.vm_seq == 20).unwrap();
                let red = recs.iter().find(|r| r.vm_seq == 10).unwrap();
                assert_eq!(green.flags & REC_FLAG_STALE_BOARD, 0);
                assert_ne!(
                    red.flags & REC_FLAG_STALE_BOARD,
                    0,
                    "losing older receipt must be marked REC_FLAG_STALE_BOARD before Tick/audit/digest"
                );
                saw_tick = true;
                break;
            }
        }
        assert!(saw_tick, "expected Tick frame with both receipts");

        let b = engine.board_copy();
        assert_eq!(
            (b[5 * 4], b[5 * 4 + 1], b[5 * 4 + 2], b[5 * 4 + 3]),
            (46, 196, 134, b'G'),
            "older PONG with slower teardown must not overwrite newer tile color on server board"
        );
        let audit_count: usize = engine
            .audit_by_sec
            .lock()
            .unwrap()
            .values()
            .map(Vec::len)
            .sum();
        assert_eq!(
            audit_count, 2,
            "both verified receipts must remain in audit"
        );
        agg.abort();
    }

    #[test]
    fn show_session_retries_failed_paint_deltas_with_bound_and_never_relaunches_succeeded() {
        let mut show = ShowSessionState::new();
        let paint_base = render_scene_frame(4, 0);
        show.refresh(0, 2, 4, &paint_base, 20);
        let target = TileTarget {
            tile: 15,
            r: 235,
            g: 75,
            b: 65,
            glyph: b' ',
        };
        show.enqueue_paint(target);

        // Attempt 1 fails -> tile re-enqueues for retry.
        let t1 = show.pop_next(true).expect("initial paint target");
        assert_eq!(t1.tile, 15);
        assert!(
            show.pop_next(true).is_none(),
            "in-flight tile must not duplicate"
        );
        show.record_paint_outcome(2, 15, (t1.r, t1.g, t1.b, t1.glyph), false);
        let t2 = show.pop_next(true).expect("failed paint tile must retry");
        assert_eq!(t2.tile, 15);

        // Attempt 2 succeeds -> tile is removed and never relaunched.
        show.record_paint_outcome(2, 15, (t2.r, t2.g, t2.b, t2.glyph), true);
        assert!(show.pop_next(true).is_none());

        // Sustained failures on tile 16 stop after MAX_PAINT_RETRIES.
        let t_fail = TileTarget {
            tile: 16,
            r: 42,
            g: 168,
            b: 224,
            glyph: b' ',
        };
        show.enqueue_paint(t_fail);
        for _ in 0..MAX_PAINT_RETRIES {
            let t = show.pop_next(true).expect("retry within bound");
            show.record_paint_outcome(2, 16, (t.r, t.g, t.b, t.glyph), false);
        }
        assert!(
            show.pop_next(true).is_none(),
            "paint retries must be strictly bounded"
        );
    }

    #[tokio::test]
    async fn sim_remember_snapshot_fails_when_persisted_disk_file_is_unreadable() {
        let cp = SimRememberCheckpoint {
            state: GuestState::new(DEFAULT_GUEST_KEY, 9999),
            disk_bytes: None,
        };
        let staged = SimRememberGuest::from_checkpoint(&cp, false).unwrap();
        // Without persistence requested, missing state_file is valid.
        let ok_cp = staged.snapshot(false).unwrap();
        assert!(ok_cp.disk_bytes.is_none());
        // With persistence requested, missing/unreadable state_file must fail rather than
        // silently committing None.
        assert!(staged.snapshot(true).is_err());
    }

    #[tokio::test]
    async fn subscribe_with_keyframe_orders_hydration_with_broadcast_publication() {
        let engine = SharedEngine::new(1);
        engine.set_mode(StartsMode::Ping);
        engine.mark_keyframe_dirty();
        let (_rec_tx, rec_rx) = mpsc::channel(4);
        let agg = tokio::spawn(run_aggregator(Arc::clone(&engine), rec_rx));
        // Let the dirty Ping keyframe publish, then switch to Show and subscribe atomically.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(engine.set_mode(StartsMode::Show));
        let (mut rx, kf_bytes) = engine.subscribe_with_keyframe(unix_us_now());
        let kf = StreamFrame::decode(&kf_bytes).unwrap();
        assert_eq!(kf.mode, StartsMode::Show);
        // Any subsequent broadcast received by `rx` must be Show, never an older Ping keyframe.
        if let Ok(Ok(raw)) = tokio::time::timeout(Duration::from_millis(120), rx.recv()).await {
            let next = StreamFrame::decode(&raw).unwrap();
            assert_eq!(next.mode, StartsMode::Show);
        }
        agg.abort();
    }

    #[tokio::test]
    async fn remember_checkpoints_are_reclaimed_after_owner_death_including_linked_memory() {
        let store = tempfile::tempdir().unwrap();
        let mem_dir = tempfile::tempdir().unwrap();
        let snaps_dir = store.path().join("snapshots");
        let base_dir = snaps_dir.join("starts-base");
        std::fs::create_dir_all(&base_dir).unwrap();

        let owner_dir = crate::reclaim::owner_dir_in(store.path()).unwrap();
        let cfg = test_cfg(store.path(), None, 4, 2000);

        let make_checkpoint = |tag: &str, mem_name: &str| -> (PathBuf, PathBuf) {
            let dir = snaps_dir.join(tag);
            std::fs::create_dir_all(&dir).unwrap();
            let ext_mem = mem_dir.path().join(mem_name);
            std::fs::write(&ext_mem, b"fake-memory-pages").unwrap();
            std::os::unix::fs::symlink(
                &ext_mem,
                dir.join(crate::storage::snapshot::SNAPSHOT_MEMORY_FILE),
            )
            .unwrap();
            (dir, ext_mem)
        };

        // Record generation 1 before creating it, then verify a reclaim sweep while the owner
        // is alive leaves live checkpoints untouched.
        let g1_tag = remember_gen_tag("starts-base", &cfg.run_id, 0, 1);
        cfg.record_remember_checkpoint(&g1_tag).unwrap();
        let (g1_dir, g1_mem) = make_checkpoint(
            &g1_tag,
            &format!("{}g1.bin", crate::storage::disk::LINKED_MEMORY_PREFIX),
        );
        let live_sweep = crate::reclaim::reclaim_abandoned_in(&owner_dir).await;
        assert_eq!(live_sweep.owners, 0);
        assert!(g1_dir.exists());
        assert!(g1_mem.exists());

        // Advance to generation 2 and retire generation 1; generation 2 stays registered on the
        // owner for owner-death reclamation.
        let g2_tag = remember_gen_tag("starts-base", &cfg.run_id, 0, 2);
        cfg.record_remember_checkpoint(&g2_tag).unwrap();
        let (g2_dir, g2_mem) = make_checkpoint(
            &g2_tag,
            &format!("{}g2.bin", crate::storage::disk::LINKED_MEMORY_PREFIX),
        );
        cfg.retire_remember_checkpoint(&g1_tag).await;
        assert!(
            !g1_dir.exists(),
            "retired generation 1 snapshot must be gone"
        );
        assert!(
            !g1_mem.exists(),
            "retired generation 1 linked memory must be gone"
        );
        assert!(g2_dir.exists());
        assert!(g2_mem.exists());

        // Drop `cfg` without completing its owner (same kernel effect as SIGKILL releasing the
        // owner's flock while leaving the JSON record on disk).
        drop(cfg);

        // Next reclaim sweep must remove the retained final-generation checkpoint AND its
        // external linked memory file, while leaving the shared base snapshot intact.
        let after_death = crate::reclaim::reclaim_abandoned_in(&owner_dir).await;
        assert_eq!(after_death.owners, 1);
        assert!(
            !g2_dir.exists(),
            "final-generation Remember snapshot must be reclaimed after owner death"
        );
        assert!(
            !g2_mem.exists(),
            "linked external tmpfs memory file must be reclaimed after owner death"
        );
        assert!(
            base_dir.exists(),
            "shared base snapshot must never be touched by owner-death reclaim"
        );
    }

    /// A generation is saved over the previous one's memory only when that one is the run's own,
    /// never over the base, and a save that failed after it had begun costs the lineage its
    /// state: it starts again from the base and says generation 0. One that failed before that
    /// is tried again from the same generation.
    #[test]
    fn a_remember_save_takes_over_only_its_own_parent_and_restarts_when_it_is_lost() {
        let store = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg(store.path(), None, 4, 2000);
        let own = remember_gen_tag("starts-base", &cfg.run_id, 0, 6);
        let mut lin = RememberLineage {
            idx: 0,
            tile: remember_tile_index(0),
            snapshot_tag: "starts-base".into(),
            base_tag: "starts-base".into(),
            gen: 0,
            r: 0,
            g: 0,
            b: 0,
            disk_persisted: false,
            chosen: false,
            chain: CHAIN_ZERO,
            last_pid: 0,
            prev_pid: 0,
            sim_checkpoint: None,
            sim_drop_next_set_reply: false,
        };
        assert!(lin.memory_args(&cfg).is_empty(), "no memory directory");
        Arc::get_mut(&mut cfg).unwrap().remember_memory_dir = Some("/dev/shm/m".into());
        assert_eq!(lin.memory_args(&cfg), ["--memory-dir", "/dev/shm/m"]);

        for tag in ["starts-base", own.as_str()] {
            std::fs::create_dir_all(store.path().join("snapshots").join(tag)).unwrap();
        }
        let consumed = |tag: &str| {
            store
                .path()
                .join("snapshots")
                .join(tag)
                .join(crate::storage::consume::CONSUMED_FILE)
        };
        std::fs::write(consumed("starts-base"), "").unwrap();
        assert_eq!(
            lin.restart_if_consumed(&cfg),
            None,
            "the base is not the lineage's"
        );

        lin.snapshot_tag = own.clone();
        (lin.gen, lin.r, lin.disk_persisted, lin.chain) = (6, 9, true, [7; 32]);
        lin.chosen = true;
        assert_eq!(
            lin.memory_args(&cfg),
            ["--memory-dir", "/dev/shm/m", "--consume-parent"]
        );
        assert_eq!(
            lin.restart_if_consumed(&cfg),
            None,
            "nothing was written over it"
        );
        assert_eq!((lin.gen, lin.snapshot_tag.as_str()), (6, own.as_str()));

        std::fs::write(consumed(&own), "").unwrap();
        assert_eq!(lin.restart_if_consumed(&cfg), Some(own));
        assert_eq!(
            (lin.gen, lin.r, lin.disk_persisted, lin.chain),
            (0, 0, false, CHAIN_ZERO)
        );
        assert!(!lin.chosen, "the colour of the lost generation is gone");
        assert_eq!(lin.snapshot_tag, "starts-base");
    }

    #[test]
    fn simulated_stream_flag_and_remember_board_clear() {
        let live = SharedEngine::new(1);
        assert_eq!(live.stream_flags() & STREAM_FLAG_SIMULATED, 0);

        let sim = SharedEngine::new_with_simulated(1, true);
        assert_ne!(sim.stream_flags() & STREAM_FLAG_SIMULATED, 0);

        // Dirty tile 5 (non-lineage) in Ping mode, then switch to Remember and verify it clears.
        {
            let mut st = sim.board_state.lock().unwrap();
            st.board[5 * 4] = 245;
            st.board[5 * 4 + 1] = 165;
            st.board[5 * 4 + 2] = 36;
            st.board[5 * 4 + 3] = b'9';
        }
        assert!(sim.set_mode(StartsMode::Remember));
        let board = sim.board_copy();
        assert_eq!(&board[5 * 4..5 * 4 + 4], &[22, 24, 28, b' ']);
    }

    #[tokio::test]
    async fn lag_resync_rebases_broadcast_receiver_so_historical_frames_are_not_replayed() {
        use tokio_tungstenite::tungstenite::Message as WsMsg;

        let engine = SharedEngine::new(1);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn({
            let engine = Arc::clone(&engine);
            async move {
                let _ = axum::serve(listener, build_router(engine)).await;
            }
        });

        let (mut ws, _) = crate::tls_provider::ws_connect(format!("ws://{addr}/starts/v1"))
            .await
            .unwrap();

        // Drain the initial hydration keyframe.
        let init_msg = ws.next().await.unwrap().unwrap();
        let WsMsg::Binary(init_bytes) = init_msg else {
            panic!("expected initial binary keyframe");
        };
        let init_frame = StreamFrame::decode(&init_bytes).unwrap();
        assert!(matches!(init_frame.payload, StreamPayload::Keyframe { .. }));

        // Hold `board_state` out of the writer's way? No: send >512 historical frames synchronously
        // while `ws` is not reading fast enough, overflowing the 512-slot broadcast ring buffer so
        // the server writer hits `RecvError::Lagged`.
        for seq in 1..=700u64 {
            let f = StreamFrame {
                mode: StartsMode::Ping,
                flags: 0,
                seq,
                base_us: 1_000_000 + seq * 1000,
                payload: StreamPayload::Tick(Vec::new()),
            };
            let _ = engine.tx.send(Arc::new(f.encode()));
        }

        // Read frames until we see Gap followed by the authoritative resync Keyframe.
        let mut saw_gap = false;
        let mut saw_resync_kf = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_resync_kf {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let WsMsg::Binary(bytes) = msg else {
                continue;
            };
            let frame = StreamFrame::decode(&bytes).unwrap();
            match frame.payload {
                StreamPayload::Gap { .. } => saw_gap = true,
                StreamPayload::Keyframe { .. } if saw_gap => saw_resync_kf = true,
                _ => {}
            }
        }
        assert!(
            saw_gap,
            "expected Gap frame after overflowing broadcast channel"
        );
        assert!(
            saw_resync_kf,
            "expected authoritative resync Keyframe after Gap"
        );

        // Now broadcast a single new post-resync frame (seq = 9001).
        let fresh = StreamFrame {
            mode: StartsMode::Ping,
            flags: 0,
            seq: 9001,
            base_us: 5_000_000,
            payload: StreamPayload::Tick(Vec::new()),
        };
        let _ = engine.tx.send(Arc::new(fresh.encode()));

        // The very next frame received after the resync Keyframe MUST be seq 9001, NOT a
        // historical frame (seq <= 700) drained from an un-rebased broadcast receiver.
        let next_msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let WsMsg::Binary(next_bytes) = next_msg else {
            panic!("expected binary frame after resync keyframe");
        };
        let next_frame = StreamFrame::decode(&next_bytes).unwrap();
        assert_eq!(
            next_frame.seq, 9001,
            "lag resync must rebase broadcast receiver instead of replaying historical seq {}",
            next_frame.seq
        );

        server.abort();
    }

    /// The first keyframe on a new socket to the plain listener.
    async fn joined(addr: std::net::SocketAddr) -> (ViewerWs, StreamFrame) {
        let (mut ws, _) = crate::tls_provider::ws_connect(format!("ws://{addr}/starts/v1"))
            .await
            .unwrap();
        loop {
            if let WsMsg::Binary(b) = ws.next().await.unwrap().unwrap() {
                return (ws, StreamFrame::decode(&b).unwrap());
            }
        }
    }

    fn board_of(kf: &StreamFrame) -> (StartsMode, u16) {
        let StreamPayload::Keyframe { scene_id, .. } = &kf.payload else {
            panic!("not a keyframe");
        };
        (kf.mode, *scene_id)
    }

    /// Send `asks`, then wait for a sync answer: the host reads a socket's messages in order.
    async fn choose(ws: &mut ViewerWs, asks: &[serde_json::Value]) {
        for ask in asks {
            ws.send(WsMsg::Text(ask.to_string().into())).await.unwrap();
        }
        answer(ws, serde_json::json!({"type": "sync", "id": 1})).await;
    }

    /// Close and read to the end of the stream: the host has let go of the viewer by then.
    async fn leave(mut ws: ViewerWs) {
        ws.close(None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(120), async {
            while let Some(Ok(_)) = ws.next().await {}
        })
        .await
        .expect("the host closes its side");
    }

    #[tokio::test]
    async fn a_new_board_is_show_on_the_new_year_scene() {
        let engine = SharedEngine::new(1);
        let (_rx, kf) = engine.subscribe_with_keyframe(unix_us_now());
        assert_eq!(
            board_of(&StreamFrame::decode(&kf).unwrap()),
            (StartsMode::Show, 6)
        );
    }

    #[tokio::test]
    async fn a_viewer_who_arrives_alone_gets_the_default_board() {
        let addr = serve_router(build_router(SharedEngine::new(1))).await;
        let (mut first, _) = joined(addr).await;
        choose(
            &mut first,
            &[
                serde_json::json!({"type": "mode", "mode": "ping"}),
                serde_json::json!({"type": "scene", "scene_id": 3}),
                serde_json::json!({"type": "ram_disk", "enabled": false}),
                serde_json::json!({"type": "audio_sync", "enabled": true}),
            ],
        )
        .await;
        leave(first).await;
        let (_next, kf) = joined(addr).await;
        assert_eq!(board_of(&kf), (StartsMode::Show, 6));
        assert_eq!(kf.flags & STREAM_FLAG_RAM_DISK, STREAM_FLAG_RAM_DISK);
        assert_eq!(kf.flags & STREAM_FLAG_AUDIO_SYNC, 0);
    }

    #[tokio::test]
    async fn a_viewer_who_joins_others_gets_the_board_they_chose() {
        let addr = serve_router(build_router(SharedEngine::new(1))).await;
        let (mut first, _) = joined(addr).await;
        choose(
            &mut first,
            &[serde_json::json!({"type": "mode", "mode": "remember"})],
        )
        .await;
        let (second, kf) = joined(addr).await;
        assert_eq!(kf.mode, StartsMode::Remember);
        // One of the two leaving does not leave the next one alone.
        leave(second).await;
        let (_third, kf) = joined(addr).await;
        assert_eq!(kf.mode, StartsMode::Remember);
    }

    /// The page offers music on these scenes, and says their flaps flip on the beat.
    #[tokio::test]
    async fn every_scene_with_a_song_holds_its_vms_for_the_beat() {
        let dir = tempfile::tempdir().unwrap();
        let sim_sock = dir.path().join("sim-beat.sock");
        let listener = UnixListener::bind(&sim_sock).unwrap();
        let guest_task = tokio::spawn(async move {
            let state = Arc::new(Mutex::new(GuestState::new(DEFAULT_GUEST_KEY, 9004)));
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    let mut buf = [0u8; GUEST_FRAME_LEN];
                    while stream.read_exact(&mut buf).await.is_ok() {
                        let Ok(req) = GuestReq::decode(&buf) else {
                            break;
                        };
                        let reply = st.lock().unwrap().handle(req, 100, None);
                        if stream.write_all(&reply.encode()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        for (scene, armed) in [(0u16, false), (1, true), (2, true), (3, true), (6, true)] {
            let cfg = test_cfg(dir.path(), Some(sim_sock.clone()), 4, 2_000);
            let engine = SharedEngine::new_with_simulated(1, true);
            engine.set_scene(scene);
            engine.audio_sync.store(true, Ordering::Relaxed);
            let (rec_tx, mut rec_rx) = mpsc::channel(128);
            let launcher = tokio::spawn(run_launcher(Arc::clone(&engine), cfg, 40, false, rec_tx));
            let done = tokio::time::timeout(Duration::from_secs(120), rec_rx.recv())
                .await
                .expect("a VM starts")
                .expect("rec channel closed");
            launcher.abort();
            assert_eq!(
                done.rec.flags & REC_FLAG_BEAT_ARMED != 0,
                armed,
                "scene {scene}"
            );
        }
        guest_task.abort();
    }

    /// A page claims the beat only for the scenes its host says it holds.
    #[tokio::test]
    async fn a_sync_reply_names_the_scenes_held_for_the_beat() {
        let addr = serve_router(build_router(SharedEngine::new(1))).await;
        let (mut ws, _) = joined(addr).await;
        let reply = answer(&mut ws, serde_json::json!({"type": "sync", "id": 1})).await;
        assert_eq!(reply["beat_scenes"], serde_json::json!([1, 2, 3, 6]));
    }

    /// The beat is held while any socket wants it, and each socket speaks only for itself.
    #[tokio::test]
    async fn the_beat_is_held_while_any_socket_wants_it() {
        let engine = SharedEngine::new(1);
        let addr = serve_router(build_router(Arc::clone(&engine))).await;
        let held = |engine: &SharedEngine| engine.stream_flags() & STREAM_FLAG_AUDIO_SYNC != 0;
        let sync = |on: bool| [serde_json::json!({"type": "audio_sync", "enabled": on})];
        // Somebody stays who never asks for it, so that nobody later arrives alone.
        let (mut watcher, _) = joined(addr).await;
        let (mut first, _) = joined(addr).await;
        let (mut second, _) = joined(addr).await;
        choose(&mut first, &sync(true)).await;
        choose(&mut second, &sync(true)).await;
        choose(&mut first, &sync(false)).await;
        assert!(held(&engine), "the second socket still wants it");
        // Off twice, and off from a socket that never asked, take nobody else's wish away.
        choose(&mut first, &sync(false)).await;
        choose(&mut watcher, &sync(false)).await;
        assert!(held(&engine), "the second socket still wants it");
        choose(&mut second, &sync(false)).await;
        assert!(!held(&engine), "both turned it off");

        choose(&mut first, &sync(true)).await;
        engine.board_state.lock().unwrap().keyframe_dirty = false;
        leave(first).await;
        assert!(!held(&engine), "the socket that wanted it has gone");
        assert!(
            engine.board_state.lock().unwrap().keyframe_dirty,
            "the others are told"
        );
    }

    /// A page sends its choices again only to a host that says it went back to its default for
    /// this socket. Bit 4 of the stream flags.
    #[tokio::test]
    async fn only_the_keyframe_of_a_viewer_who_arrives_alone_says_the_board_was_reset() {
        let engine = SharedEngine::new(1);
        let addr = serve_router(build_router(Arc::clone(&engine))).await;
        let (_first, kf) = joined(addr).await;
        assert_eq!(kf.flags & 0x10, 0x10, "the viewer is alone");
        let (_second, kf) = joined(addr).await;
        assert_eq!(kf.flags & 0x10, 0, "somebody is watching");
        let (_rx, resync) = engine.subscribe_with_keyframe(unix_us_now());
        assert_eq!(StreamFrame::decode(&resync).unwrap().flags & 0x10, 0);
    }

    #[test]
    fn a_seat_gives_its_place_back_on_a_poisoned_lock_and_never_below_zero() {
        let engine = SharedEngine::new(1);
        drop(ViewerSeat {
            engine: Arc::clone(&engine),
            wants_beat: false,
        });
        assert_eq!(engine.board_state.lock().unwrap().viewers, 0);
        let poisoner = Arc::clone(&engine);
        let _ = std::thread::spawn(move || {
            let _held = poisoner.board_state.lock().unwrap();
            panic!("poison the board");
        })
        .join();
        drop(ViewerSeat {
            engine: Arc::clone(&engine),
            wants_beat: false,
        });
        let st = engine.board_state.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(st.viewers, 0);
    }

    /// A join that panics must unwind: a seat built while the lock is held would take it again as
    /// it drops.
    #[test]
    fn a_join_that_panics_unwinds_and_counts_nobody() {
        let engine = SharedEngine::new(1);
        // A board of the wrong size is refused by the keyframe's encoder.
        engine.board_state.lock().unwrap().board.pop();
        let joining = Arc::clone(&engine);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let joined = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(joining.join(0));
            }));
            done_tx.send(joined.is_err()).unwrap();
        });
        let panicked = done_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the join never unwound");
        assert!(panicked);
        let st = engine.board_state.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(st.viewers, 0);
    }

    /// The smokes prove a board by its verified starts, which in Show come only from tiles a
    /// scene changes: the default scene has to go on changing.
    #[test]
    fn every_step_of_the_default_scene_changes_tiles() {
        for step in 0..64 {
            let now = render_scene_frame(1, step);
            let next = render_scene_frame(1, step + 1);
            assert!(!diff_board_frames(&now, &next).is_empty(), "step {step}");
        }
    }

    #[tokio::test]
    async fn idle_pause_skips_launches_until_viewer_subscribes() {
        let dir = tempfile::tempdir().unwrap();
        let sim_sock = dir.path().join("sim-idle.sock");
        let listener = UnixListener::bind(&sim_sock).unwrap();
        let guest_task = tokio::spawn(async move {
            let state = Arc::new(Mutex::new(GuestState::new(DEFAULT_GUEST_KEY, 9001)));
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    let mut buf = [0u8; GUEST_FRAME_LEN];
                    while stream.read_exact(&mut buf).await.is_ok() {
                        let Ok(req) = GuestReq::decode(&buf) else {
                            break;
                        };
                        let reply = st.lock().unwrap().handle(req, 100, None);
                        if stream.write_all(&reply.encode()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let cfg = test_cfg(dir.path(), Some(sim_sock), 4, 2_000);
        let engine = SharedEngine::new_with_simulated(1, true);
        let initial_vm_seq = engine.vm_seq.load(Ordering::Relaxed);
        let (rec_tx, mut rec_rx) = mpsc::channel(128);

        let launcher = tokio::spawn(run_launcher(
            Arc::clone(&engine),
            cfg,
            40,
            true, // idle_pause = true
            rec_tx,
        ));

        // With 0 subscribers, launcher must stay completely idle.
        tokio::time::sleep(Duration::from_millis(220)).await;
        assert!(
            rec_rx.try_recv().is_err(),
            "idle_pause must dispatch 0 VMs when no viewer is subscribed"
        );
        assert_eq!(engine.vm_seq.load(Ordering::Relaxed), initial_vm_seq);

        // Once a viewer subscribes, launches start immediately.
        let _rx = engine.tx.subscribe();
        let done = tokio::time::timeout(Duration::from_secs(2), rec_rx.recv())
            .await
            .expect("expected VM launch after subscriber connected")
            .expect("rec channel closed");
        assert_ne!(done.rec.flags & REC_FLAG_VERIFIED_MAC, 0);

        launcher.abort();
        guest_task.abort();
    }

    /// The guest kernel accepts at once and the restored program answers later: the step waits.
    #[tokio::test]
    async fn remember_waits_for_a_guest_program_that_answers_late() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let guest_sock = dir.path().join("guest.sock");
        let listener = UnixListener::bind(&guest_sock).unwrap();
        let guest_disk = dir.path().join("color");
        let guest = tokio::spawn(async move {
            let state = Arc::new(Mutex::new(GuestState::new(DEFAULT_GUEST_KEY, 9001)));
            while let Ok((stream, _)) = listener.accept().await {
                let state = Arc::clone(&state);
                let disk = guest_disk.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut read = BufReader::new(read);
                    let mut connect = String::new();
                    read.read_line(&mut connect).await.unwrap();
                    write.write_all(b"OK 1\n").await.unwrap();
                    tokio::time::sleep(Duration::from_millis(900)).await;
                    let mut buf = [0u8; GUEST_FRAME_LEN];
                    while read.read_exact(&mut buf).await.is_ok() {
                        let req = GuestReq::decode(&buf).unwrap();
                        let reply = state.lock().unwrap().handle(req, 100, Some(&disk));
                        if write.write_all(&reply.encode()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        // `snapshot run` puts the guest's socket where it was asked to. `snapshot create` succeeds,
        // and with its probe it takes longer than the lease.
        let fake_fcvm = dir.path().join("fake-fcvm.sh");
        let script = format!(
            r#"#!/bin/sh
if [ "$2" != run ]; then
  case " $* " in *" --no-probe "*) exit 0 ;; *) exec sleep 30 ;; esac
fi
while [ "$1" != --vsock-dir ]; do shift; done
ln -s "{}" "$2/vsock.sock"
exec sleep 30
"#,
            guest_sock.display()
        );
        std::fs::write(&fake_fcvm, script).unwrap();
        std::fs::set_permissions(&fake_fcvm, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = test_cfg(dir.path(), None, 1, 5_000);
        {
            let cfg = Arc::get_mut(&mut cfg).unwrap();
            cfg.fcvm_bin = fake_fcvm;
            cfg.remember_sem = Arc::new(Semaphore::new(1));
        }
        let engine = SharedEngine::new_with_simulated(1, false);
        engine.set_mode(StartsMode::Remember);
        let (rec_tx, mut rec_rx) = mpsc::channel(16);
        let launcher = tokio::spawn(run_launcher(engine, cfg, 200, false, rec_tx));
        let done = tokio::time::timeout(Duration::from_secs(20), rec_rx.recv())
            .await
            .expect("the first step ends")
            .expect("rec channel closed");
        launcher.abort();
        guest.abort();
        assert_ne!(done.rec.flags & REC_FLAG_REMEMBER_GET_OK, 0);
        assert!(done.rec.d_pong_us >= 850_000, "{} us", done.rec.d_pong_us);
    }

    #[test]
    fn the_base_vm_keeps_boot_args_given_to_the_demo() {
        let given = base_boot_args(Some("loglevel=7".into()));
        assert_eq!(given, format!("loglevel=7 {}", base_boot_args(None)));
    }

    /// The base's write set is recorded once, from a clone that has answered a PING. The probe of
    /// `snapshot create` is asked nothing and no start lives long enough to record one, so the
    /// board ran on a set without the pages of the guest's first answer.
    #[tokio::test]
    async fn the_base_write_set_is_recorded_from_a_clone_that_answers() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let base = store.join("snapshots/starts-base");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("memory.bin"), "m").unwrap();
        let config = serde_json::json!({
            "name": "starts-base",
            "generation_id": uuid::Uuid::new_v4(),
            "network_boundary_version":
                crate::storage::snapshot::SNAPSHOT_NETWORK_BOUNDARY_VERSION,
            "container_start_version": crate::storage::snapshot::SNAPSHOT_CONTAINER_START_VERSION,
            "source_vsock_socket_path": "/source/vsock.sock",
            "vm_id": "vm-1",
            "memory_path": base.join("memory.bin"),
            "vmstate_path": "/v",
            "disk_path": "/d",
            "created_at": "2024-01-15T10:30:00Z",
            "snapshot_type": "User",
            "kind": "Full",
            "metadata": {
                "image": "localhost/fcvm-starts:test",
                "vcpu": 1,
                "memory_mib": BASE_MEMORY_MIB,
                "network_mode": "rootless",
                "network_config": { "tap_device": "t", "guest_mac": "AA:BB:CC:DD:EE:FF" }
            }
        });
        std::fs::write(base.join("config.json"), config.to_string()).unwrap();
        let set = crate::storage::write_set::Target::installed(&base).unwrap();
        let (guest, front) = (dir.path().join("guest.sock"), dir.path().join("front.sock"));
        let (answered, runs) = (dir.path().join("answered"), dir.path().join("runs"));
        tokio::spawn(serve_vsock_guest(
            UnixListener::bind(&guest).unwrap(),
            DEFAULT_GUEST_KEY,
        ));
        let listener = UnixListener::bind(&front).unwrap();
        tokio::spawn({
            let answered = answered.clone();
            async move {
                while let Ok((mut host, _)) = listener.accept().await {
                    let mut vm = UnixStream::connect(&guest).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut host, &mut vm).await;
                    std::fs::write(&answered, "").unwrap();
                }
            }
        });
        // The clone records its set, and is gone, only after its guest has answered.
        let fake = fake_fcvm(
            dir.path(),
            &format!(
                "#!/bin/sh\necho \"$FCVM_DATA_DIR $*\" >> '{runs}'\n\
                 while [ \"$1\" != --vsock-dir ]; do shift; done\nln -s '{front}' \"$2/vsock.sock\"\n\
                 while [ ! -e '{answered}' ]; do sleep 0.02; done\necho '0 4096' > '{set}'\n",
                runs = runs.display(),
                front = front.display(),
                answered = answered.display(),
                set = set.sidecar().display(),
            ),
        );
        for _ in 0..2 {
            let record =
                record_base_write_set(&fake, &store, "starts-base", "run1", &DEFAULT_GUEST_KEY);
            tokio::time::timeout(HANG_GUARD, record).await.unwrap();
        }
        assert!(set.recorded().is_some());
        let runs = std::fs::read_to_string(&runs).unwrap();
        assert_eq!(runs.lines().count(), 1, "recorded once: {runs}");
        assert!(runs.starts_with(&format!("{} snapshot run", store.display())));
        assert!(runs.contains("--record-write-set") && runs.contains("--publish none"));
        // Before the board takes a start.
        let src = include_str!("starts.rs");
        let body = &src[src.find("pub async fn run(").unwrap()..];
        assert!(
            body.find("prepare_base_snapshot(").unwrap() < body.find("start_store_pools(").unwrap()
        );
    }

    /// `--snapshot` without `--image` names a snapshot the stores already hold. Its write set is
    /// the probe's until a clone records one, so every store's is recorded too.
    #[tokio::test]
    async fn the_write_set_of_a_given_snapshot_is_recorded_in_every_store() {
        let dir = tempfile::tempdir().unwrap();
        let stores = [dir.path().join("a"), dir.path().join("b")];
        for store in &stores {
            let base = store.join("snapshots/given");
            std::fs::create_dir_all(&base).unwrap();
            std::fs::write(base.join("memory.bin"), "m").unwrap();
            let config = serde_json::json!({
                "name": "given",
                "generation_id": uuid::Uuid::new_v4(),
                "network_boundary_version":
                    crate::storage::snapshot::SNAPSHOT_NETWORK_BOUNDARY_VERSION,
                "container_start_version":
                    crate::storage::snapshot::SNAPSHOT_CONTAINER_START_VERSION,
                "source_vsock_socket_path": "/source/vsock.sock",
                "vm_id": "vm-1",
                "memory_path": base.join("memory.bin"),
                "vmstate_path": "/v",
                "disk_path": "/d",
                "created_at": "2024-01-15T10:30:00Z",
                "snapshot_type": "User",
                "kind": "Full",
                "metadata": {
                    "image": "localhost/fcvm-starts:test",
                    "vcpu": 1,
                    "memory_mib": BASE_MEMORY_MIB,
                    "network_mode": "rootless",
                    "network_config": { "tap_device": "t", "guest_mac": "AA:BB:CC:DD:EE:FF" }
                }
            });
            std::fs::write(base.join("config.json"), config.to_string()).unwrap();
        }
        let runs = dir.path().join("runs");
        let fake = fake_fcvm(
            dir.path(),
            &format!(
                "#!/bin/sh\necho \"$FCVM_DATA_DIR $*\" >> '{}'\n",
                runs.display()
            ),
        );
        // The remember store is one of the stores, named another way: once is enough. It is
        // absolute where the same one in `--stores` can be relative.
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&stores[1], &alias).unwrap();
        let dirs = stores.iter().chain([&alias]).map(PathBuf::as_path);
        let prepared = prepare_base_snapshot(&fake, Some("given".into()), None, dirs, "run1");
        let tag = tokio::time::timeout(HANG_GUARD, prepared)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tag.as_deref(), Some("given"));
        let runs = std::fs::read_to_string(&runs).unwrap_or_default();
        let mut lines: Vec<&str> = runs.lines().collect();
        lines.sort_unstable();
        assert_eq!(lines.len(), 2, "one recording restore a store: {runs}");
        for (line, store) in lines.iter().zip(&stores) {
            assert!(line.starts_with(&format!("{} snapshot run", store.display())));
            assert!(line.contains("--snapshot given") && line.contains("--record-write-set"));
        }
    }

    #[tokio::test]
    async fn ensure_base_snapshot_masks_unused_units_and_drains_large_stderr() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        std::fs::create_dir_all(&store_dir).unwrap();
        let fake_fcvm = dir.path().join("fake-fcvm.sh");
        let vsock_record = dir.path().join("vsock-dir.txt");
        let boot_args_record = dir.path().join("boot-args.txt");
        let mem_record = dir.path().join("mem.txt");
        let dns_record = dir.path().join("dns.txt");
        let pull_record = dir.path().join("pull.txt");

        // Fake `fcvm` binary:
        // - `podman run`: records `--vsock-dir` and FCVM_BOOT_ARGS, writes 256 KiB to stderr (exceeding Linux's 64 KiB
        //   pipe buffer so an undrained stderr pipe deadlocks), then touches `stderr-flushed` and
        //   sleeps until stopped.
        // - `snapshot create`: writes `<FCVM_DATA_DIR>/snapshots/<tag>/config.json` and exits 0.
        let script = format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
sub="${{1:-}}"
shift || true
if [ "$sub" = "podman" ]; then
  vdir=""
  while [ $# -gt 0 ]; do
    if [ "$1" = "--vsock-dir" ]; then
      vdir="$2"
      shift 2
    elif [ "$1" = "--mem" ]; then
      printf '%s' "$2" > "{mem_record}"
      shift 2
    elif [ "$1" = "--dns" ]; then
      printf '%s' "$2" > "{dns_record}"
      shift 2
    elif [ "$1" = "--pull" ]; then
      printf '%s' "$2" > "{pull_record}"
      shift 2
    else
      shift
    fi
  done
  printf '%s' "${{FCVM_BOOT_ARGS:-}}" > "{boot_args_record}"
  printf '%s' "$vdir" > "{vsock_record}"
  python3 -c 'import sys; sys.stderr.write("x" * 262144); sys.stderr.flush()'
  touch "$vdir/stderr-flushed"
  sleep 30
elif [ "$sub" = "snapshot" ]; then
  tag=""
  while [ $# -gt 0 ]; do
    if [ "$1" = "--tag" ]; then
      tag="$2"
      shift 2
    else
      shift
    fi
  done
  mkdir -p "$FCVM_DATA_DIR/snapshots/$tag"
  printf '{{}}' > "$FCVM_DATA_DIR/snapshots/$tag/config.json"
  exit 0
fi
exit 1
"#,
            boot_args_record = boot_args_record.display(),
            mem_record = mem_record.display(),
            dns_record = dns_record.display(),
            pull_record = pull_record.display(),
            vsock_record = vsock_record.display()
        );
        std::fs::write(&fake_fcvm, script).unwrap();
        std::fs::set_permissions(&fake_fcvm, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Background fake vsock server: only binds `vsock.sock` AFTER the child finishes writing
        // 256 KiB to stderr and creates `stderr-flushed`.
        let record_watch = vsock_record.clone();
        let vsock_helper = tokio::spawn(async move {
            let vdir = loop {
                if let Ok(text) = std::fs::read_to_string(&record_watch) {
                    if !text.is_empty() {
                        break PathBuf::from(text);
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            while !vdir.join("stderr-flushed").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let sock = vdir.join("vsock.sock");
            let listener = UnixListener::bind(&sock).unwrap();
            serve_vsock_guest(listener, DEFAULT_GUEST_KEY).await;
        });

        let res = tokio::time::timeout(
            Duration::from_secs(4),
            ensure_base_snapshot(
                &fake_fcvm,
                &store_dir,
                "localhost/fcvm-starts:test",
                "starts-base",
                "testrun1",
                &DEFAULT_GUEST_KEY,
            ),
        )
        .await;

        vsock_helper.abort();
        let inner = res.expect("ensure_base_snapshot deadlocked on child stderr pipe");
        inner.expect("ensure_base_snapshot should succeed once stderr is drained");
        let boot_args = std::fs::read_to_string(&boot_args_record).unwrap();
        // 128 MiB left the masked guest no room to keep its page cache, and its clones no
        // write set (BASE_MEMORY_MIB).
        let mem: u32 = std::fs::read_to_string(&mem_record)
            .unwrap()
            .parse()
            .unwrap();
        assert!(mem >= 256, "the base VM boots with {mem} MiB");
        // Its own name server, so that no start waits for one of the host's that is silent.
        let dns = std::fs::read_to_string(&dns_record).unwrap_or_default();
        assert_eq!(dns, "127.0.0.1", "the base VM's --dns");
        // With that name server the guest finds no registry (#3281), so the host pulls the image.
        let pull = std::fs::read_to_string(&pull_record).unwrap_or_default();
        assert_eq!(pull, "host", "the base VM's --pull");
        for unit in BASE_MASKED_UNITS {
            let mask = format!("systemd.mask={unit}");
            assert!(boot_args.split(' ').any(|arg| arg == mask), "{boot_args}");
        }
        assert!(store_dir
            .join("snapshots")
            .join("starts-base")
            .join("config.json")
            .is_file());
    }

    /// No route of either listener returns the admission keys, whatever the method: every path in
    /// the routers' source is asked, so a route added later is asked too.
    #[tokio::test]
    async fn no_route_returns_the_admission_keys() {
        let key = "5a".repeat(32);
        let engine = SharedEngine::new_with_simulated(1, true);
        engine.set_admit_keys(vec![key.clone()]);
        let source = include_str!("starts.rs");
        for (name, app) in [
            ("build_router", build_router(Arc::clone(&engine))),
            ("public_router", public_router(Arc::clone(&engine))),
        ] {
            let asked = crate::fleet::plain::tests::ask_every_route(source, name, app, &key).await;
            assert!(
                asked.contains(&"/starts/audit".to_string()),
                "{name}: {asked:?}"
            );
        }
    }

    use tokio_tungstenite::tungstenite::Message as WsMsg;
    type ViewerWs = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// `app` served on loopback for the test's life.
    async fn serve_router(app: Router) -> std::net::SocketAddr {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        addr
    }

    /// A viewer's socket admitted with `key`, its first keyframe read.
    async fn admitted_viewer(
        addr: std::net::SocketAddr,
        key: &crate::fleet::coord::admission::AdmitKey,
        viewer: &str,
    ) -> ViewerWs {
        let (mut ws, _) = crate::tls_provider::ws_connect(format!("ws://{addr}/starts/v1"))
            .await
            .unwrap();
        let token = key.direct_token(viewer, crate::fleet::now_ms() / 1000 + 600);
        ws.send(WsMsg::Text(
            crate::fleet::aggregate::admit_first_message(&token).into(),
        ))
        .await
        .unwrap();
        loop {
            match ws.next().await.unwrap().unwrap() {
                WsMsg::Binary(_) => return ws,
                WsMsg::Close(c) => panic!("not admitted: {c:?}"),
                _ => {}
            }
        }
    }

    /// The next text of the type `wanted` over the socket.
    async fn next_of(ws: &mut ViewerWs, wanted: &str) -> serde_json::Value {
        loop {
            if let WsMsg::Text(t) = ws.next().await.unwrap().unwrap() {
                let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                if v["type"] == wanted {
                    return v;
                }
            }
        }
    }

    /// The answer to `ask` over the socket: the first text of its type.
    async fn answer(ws: &mut ViewerWs, ask: serde_json::Value) -> serde_json::Value {
        ws.send(WsMsg::Text(ask.to_string().into())).await.unwrap();
        let wanted = match ask["type"].as_str().unwrap() {
            "sync" => "sync_reply",
            other => other,
        };
        tokio::time::timeout(Duration::from_secs(60), next_of(ws, wanted))
            .await
            .expect("the host answers")
    }

    async fn grant_for(ws: &mut ViewerWs, sec: u64) -> String {
        let a = answer(ws, serde_json::json!({"type": "audit", "sec": sec})).await;
        assert_eq!(a["sec"], sec);
        a["grant"].as_str().expect("a grant").to_string()
    }

    /// `GET /starts/audit<query>` with `bearer`: its status and body.
    async fn audit(
        addr: std::net::SocketAddr,
        query: &str,
        bearer: Option<&str>,
    ) -> (StatusCode, String) {
        let http = crate::tls_provider::client_builder()
            .no_proxy()
            .build()
            .unwrap();
        let mut r = http.get(format!("http://{addr}/starts/audit{query}"));
        if let Some(b) = bearer {
            r = r.bearer_auth(b);
        }
        let r = r.send().await.unwrap();
        (r.status(), r.text().await.unwrap())
    }

    fn a_receipt(tile: u16) -> VmRecord {
        VmRecord {
            tile,
            r: 1,
            g: 2,
            b: 3,
            glyph: 48,
            host_idx: 0,
            flags: REC_FLAG_VERIFIED_MAC,
            vm_seq: 9,
            gen: 1,
            t_start_du: 0,
            d_ready_us: 1,
            d_ping_us: 1,
            d_pong_us: 1,
            d_gone_us: 0,
            mac_tag: 1,
            nonce_lo: 1,
        }
    }

    /// The receipts of a second are given once for each grant an open viewer's socket was given,
    /// on either listener: nothing, an admission, a forged value, a used one, and one presented
    /// for another socket are refused, and no answer says which.
    #[tokio::test]
    async fn the_audit_needs_a_grant_of_an_open_socket() {
        use crate::fleet::coord::admission::AdmitKey;
        let key = AdmitKey([7; 32]);
        for router in [public_router, build_router] {
            let engine = SharedEngine::new_with_simulated(1, true);
            engine.require_admit_token("secret-agent-token".into());
            engine
                .audit_by_sec
                .lock()
                .unwrap()
                .extend([(100, vec![a_receipt(5)]), (101, vec![a_receipt(6)])]);
            let addr = serve_router(router(Arc::clone(&engine))).await;
            let refused = StatusCode::UNAUTHORIZED;
            assert_eq!(audit(addr, "?sec=100", None).await.0, refused, "no keys");
            engine.set_admit_keys(vec![key.hex()]);
            let mut a = admitted_viewer(addr, &key, "v-1").await;
            let mut b = admitted_viewer(addr, &key, "v-2").await;
            let admission = key.direct_token("v-1", crate::fleet::now_ms() / 1000 + 600);
            let forged = AdmitKey([8; 32])
                .direct_token("starts-audit.1.1", crate::fleet::now_ms() / 1000 + 60);
            for given in [None, Some(""), Some(&*admission), Some(&*forged)] {
                for query in ["", "?sec=100"] {
                    let (status, body) = audit(addr, query, given).await;
                    assert_eq!((status, &*body), (refused, ""), "{given:?} {query}");
                }
            }
            let of_a = grant_for(&mut a, 100).await;
            let of_b = grant_for(&mut b, 101).await;
            // The signed part of one with the mac of the other: neither socket's.
            let (signed, _) = of_a.rsplit_once('.').unwrap();
            let (_, mac) = of_b.rsplit_once('.').unwrap();
            let spliced = format!("{signed}.{mac}");
            assert_eq!(audit(addr, "", Some(&spliced)).await.0, refused);
            let (status, body) = audit(addr, "", Some(&of_a)).await;
            assert_eq!(status, StatusCode::OK);
            let lines: Vec<VmRecord> = body
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(lines, [a_receipt(5)], "the second the grant names");
            assert_eq!(audit(addr, "", Some(&of_a)).await.0, refused, "used");
            // What a second is fetched for is in the grant, not the URL.
            let (status, body) = audit(addr, "?sec=100", Some(&of_b)).await;
            assert_eq!(status, StatusCode::OK);
            assert!(body.contains("\"tile\":6"), "{body}");
            // An unused grant ends with its socket: the host closes a socket after dropping them.
            let unused = grant_for(&mut a, 100).await;
            a.close(None).await.unwrap();
            while let Some(Ok(_)) = a.next().await {}
            assert_eq!(audit(addr, "", Some(&unused)).await.0, refused, "closed");
        }
    }

    /// Three at once, then one for each second that passes, and never more than three saved up.
    #[tokio::test(start_paused = true)]
    async fn an_audit_allowance_is_three_and_then_one_a_second() {
        let mut a = AuditAllowance::new();
        let mut taken = || (0..5).filter(|_| a.take()).count();
        assert_eq!(taken(), 3);
        for (wait_ms, more) in [(0, 0), (999, 0), (1, 1), (2_500, 2), (3_600_000, 3)] {
            tokio::time::advance(Duration::from_millis(wait_ms)).await;
            assert_eq!(taken(), more, "after {wait_ms} ms more");
        }
    }

    /// The host keeps a socket to that allowance; over it the answer has no grant.
    #[tokio::test]
    async fn a_socket_is_given_a_bounded_number_of_audit_grants() {
        use crate::fleet::coord::admission::AdmitKey;
        let engine = SharedEngine::new_with_simulated(1, true);
        engine.require_admit_token("secret-agent-token".into());
        let key = AdmitKey([7; 32]);
        engine.set_admit_keys(vec![key.hex()]);
        let addr = serve_router(public_router(Arc::clone(&engine))).await;
        let mut ws = admitted_viewer(addr, &key, "v-1").await;
        let sync = answer(&mut ws, serde_json::json!({"type": "sync", "id": 1})).await;
        assert_eq!(sync["audit"], true, "the host says it answers audit");
        // The clock stands still but for what the test adds: nothing else here has a timer.
        tokio::time::pause();
        for given in [3, 1] {
            let mut grants = 0;
            for _ in 0..20 {
                let ask = serde_json::json!({"type": "audit", "sec": 100});
                ws.send(WsMsg::Text(ask.to_string().into())).await.unwrap();
                let a = next_of(&mut ws, "audit").await;
                grants += usize::from(a["grant"].is_string());
            }
            assert_eq!(grants, given);
            tokio::time::advance(Duration::from_secs(1)).await;
        }
    }

    /// No keys, whether none came or an empty or unusable list did, admits nobody to the public
    /// listener, with or without a supervising agent.
    #[tokio::test]
    async fn no_admission_keys_admits_nobody() {
        for supervised in [true, false] {
            for keys in [None, Some(vec![]), Some(vec!["not hex".to_string()])] {
                let engine = SharedEngine::new_with_simulated(1, true);
                if supervised {
                    engine.require_admit_token("secret-agent-token".into());
                }
                if let Some(keys) = keys.clone() {
                    engine.set_admit_keys(keys);
                }
                let addr = serve_router(public_router(Arc::clone(&engine))).await;
                let e = crate::tls_provider::ws_connect(format!("ws://{addr}/starts/v1"))
                    .await
                    .err()
                    .unwrap_or_else(|| panic!("opened: supervised {supervised}, keys {keys:?}"));
                assert!(e.to_string().contains("503"), "{e}");
            }
        }
    }

    /// A posted list with no usable key is refused with 422 and changes nothing: a viewer with
    /// a token of the key held is still admitted.
    #[tokio::test]
    async fn a_list_without_a_usable_key_leaves_the_keys_held() {
        use crate::fleet::coord::admission::AdmitKey;
        let engine = SharedEngine::new_with_simulated(1, true);
        engine.require_admit_token("secret-agent-token".into());
        let private = serve_router(build_router(Arc::clone(&engine))).await;
        let public = serve_router(public_router(Arc::clone(&engine))).await;
        let http = crate::tls_provider::client_builder()
            .no_proxy()
            .build()
            .unwrap();
        let post = |keys: Vec<String>| {
            let r = http
                .post(format!("http://{private}/admit-keys"))
                .bearer_auth("secret-agent-token")
                .json(&keys);
            async move {
                let r = r.send().await.unwrap();
                (r.status().as_u16(), r.text().await.unwrap())
            }
        };
        let key = AdmitKey([7; 32]);
        assert_eq!(
            post(vec!["zz".into()]).await.0,
            422,
            "none held, none given"
        );
        assert_eq!(post(vec![key.hex()]).await.0, 200);
        for keys in [vec![], vec!["zz".to_string()]] {
            let (status, said) = post(keys).await;
            assert_eq!(status, 422);
            assert!(
                said.contains("no usable key") && !said.contains("zz"),
                "{said}"
            );
            assert!(engine.gate.ready(), "the key held is gone");
            admitted_viewer(public, &key, "v-1").await;
        }
    }

    #[tokio::test]
    async fn public_router_enforces_direct_admission_before_subscribing() {
        use crate::fleet::coord::admission::AdmitKey;
        use tokio_tungstenite::tungstenite::Message as WsMsg;

        let engine = SharedEngine::new_with_simulated(1, true);
        engine.require_admit_token("secret-agent-token".into());

        let pub_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pub_addr = pub_listener.local_addr().unwrap();
        let pub_router = public_router(Arc::clone(&engine));
        let pub_server = tokio::spawn(async move {
            let _ = axum::serve(pub_listener, pub_router).await;
        });

        let priv_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let priv_addr = priv_listener.local_addr().unwrap();
        let priv_router = build_router(Arc::clone(&engine));
        let priv_server = tokio::spawn(async move {
            let _ = axum::serve(priv_listener, priv_router).await;
        });

        let http = crate::tls_provider::client_builder()
            .no_proxy()
            .build()
            .unwrap();

        // 1. Before any admission keys are posted, public /starts/v1 refuses with 503.
        let pre = crate::tls_provider::ws_connect(format!("ws://{pub_addr}/starts/v1")).await;
        assert!(
            pre.is_err(),
            "public /starts/v1 must refuse before admission keys arrive"
        );

        // 2. Wrong bearer token on POST /admit-keys is refused with 403.
        let key = AdmitKey([7; 32]);
        let bad_post = http
            .post(format!("http://{priv_addr}/admit-keys"))
            .bearer_auth("wrong-token")
            .json(&vec![key.hex()])
            .send()
            .await
            .unwrap();
        assert_eq!(bad_post.status(), StatusCode::FORBIDDEN);

        // 3. Valid bearer posts admission keys.
        let ok_post = http
            .post(format!("http://{priv_addr}/admit-keys"))
            .bearer_auth("secret-agent-token")
            .json(&vec![key.hex()])
            .send()
            .await
            .unwrap();
        assert_eq!(ok_post.status(), StatusCode::OK);

        // 4. An unadmitted client sending a mode command is closed with 1008 without
        // subscribing or changing board mode.
        let (mut bad_ws, _) = crate::tls_provider::ws_connect(format!("ws://{pub_addr}/starts/v1"))
            .await
            .unwrap();
        bad_ws
            .send(WsMsg::Text(r#"{"type":"mode","mode":"ping"}"#.into()))
            .await
            .unwrap();
        let close_msg = tokio::time::timeout(Duration::from_secs(2), bad_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match close_msg {
            WsMsg::Close(Some(cf)) => assert_eq!(u16::from(cf.code), 1008),
            other => panic!("expected Close(1008) for unadmitted client, got {other:?}"),
        }
        assert_eq!(engine.tx.receiver_count(), 0);
        assert_eq!(engine.current_mode(), DEFAULT_BOARD.0);

        // 5. An admitted client presenting a valid direct token subscribes and receives Keyframe.
        let exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600;
        let token = key.direct_token("v-1", exp);
        let (mut ok_ws, _) = crate::tls_provider::ws_connect(format!("ws://{pub_addr}/starts/v1"))
            .await
            .unwrap();
        ok_ws
            .send(WsMsg::Text(
                crate::fleet::aggregate::admit_first_message(&token).into(),
            ))
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), ok_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let WsMsg::Binary(bytes) = first else {
            panic!("expected initial binary Keyframe after valid admit token, got {first:?}");
        };
        let frame = StreamFrame::decode(&bytes).unwrap();
        assert!(matches!(frame.payload, StreamPayload::Keyframe { .. }));
        assert_eq!(engine.tx.receiver_count(), 1);

        drop(ok_ws);
        pub_server.abort();
        priv_server.abort();
    }

    /// A guest that answers each ping after `hold` of the test's clock.
    async fn serve_slow_guest(listener: UnixListener, hold: Duration) {
        let state = Arc::new(Mutex::new(GuestState::new(DEFAULT_GUEST_KEY, 9001)));
        while let Ok((mut stream, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let mut buf = [0u8; GUEST_FRAME_LEN];
                while stream.read_exact(&mut buf).await.is_ok() {
                    let Ok(req) = GuestReq::decode(&buf) else {
                        break;
                    };
                    tokio::time::sleep(hold).await;
                    let reply = state.lock().unwrap().handle(req, 100, None);
                    if stream.write_all(&reply.encode()).await.is_err() {
                        break;
                    }
                }
            });
        }
    }

    /// The records of `run` of the Full board launcher at `rate`, on 32 admission slots and a
    /// guest that answers after 20 ms: 640 a second if a slot freed inside a tick waits for the
    /// next one, 1,600 if it is used at once.
    async fn full_board_records(rate: u32, run: Duration) -> Vec<CompletedVm> {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("guest.sock");
        let server = tokio::spawn(serve_slow_guest(
            UnixListener::bind(&sock).unwrap(),
            Duration::from_millis(20),
        ));
        let engine = SharedEngine::new(1);
        engine.set_mode(StartsMode::Show);
        engine.set_scene(FULL_BOARD_SCENE);
        let cfg = test_cfg(dir.path(), Some(sock), 32, 3_600_000);
        let (tx, mut rx) = mpsc::channel(4096);
        let launcher = tokio::spawn(run_launcher(engine, cfg, rate, false, tx));
        let end = tokio::time::Instant::now() + run;
        let mut got = Vec::new();
        loop {
            tokio::select! {
                done = rx.recv() => got.push(done.expect("the launcher stays up")),
                _ = tokio::time::sleep_until(end) => break,
            }
        }
        launcher.abort();
        server.abort();
        got
    }

    async fn the_full_board_runs_at(rate: u32) {
        let secs = 10u32;
        let got = full_board_records(rate, Duration::from_secs(secs.into())).await;
        assert!(got
            .iter()
            .all(|d| d.rec.flags & (REC_FLAG_VERIFIED_MAC | REC_FLAG_FAILED)
                == REC_FLAG_VERIFIED_MAC));
        let n = got.len() as u32;
        let asked = rate * secs;
        eprintln!("Full board at {rate}/s: {n} verified starts in {secs} s of the test's clock");
        assert!(n >= asked - asked * 3 / 100, "{n} of {asked}");
        assert!(n <= asked + rate / 20 + 1, "{n} of {asked}");
        // Dispatch follows the wave, frame after frame.
        let mut by_dispatch: Vec<(u32, u16)> =
            got.iter().map(|d| (d.rec.vm_seq, d.rec.tile)).collect();
        by_dispatch.sort_unstable();
        let order = wave_order();
        for (i, (_, tile)) in by_dispatch.iter().take(2 * BOARD_TILES).enumerate() {
            assert_eq!(*tile, order[i % BOARD_TILES], "dispatch {i}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_full_board_reaches_the_rate_of_a_starts_host() {
        the_full_board_runs_at(1_050).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_full_board_reaches_the_rate_beside_the_gpu_demos() {
        the_full_board_runs_at(150).await;
    }

    /// A flap in flight is passed over, not waited for: a slower start of it would otherwise
    /// answer after the newer one and leave the older colour on the board.
    #[test]
    fn a_flap_is_not_started_again_while_it_is_in_flight() {
        let mut s = ShowSessionState::new();
        let dark = vec![0u8; BOARD_TILES * 4];
        let order = wave_order();
        s.refresh(0, 2, FULL_BOARD_SCENE, &dark, 50);
        let (first, flying) = s.pop_wave().unwrap();
        assert_eq!(first.tile, order[0]);
        let mut rest = Vec::new();
        for _ in 1..BOARD_TILES {
            let (t, _guard) = s.pop_wave().unwrap();
            rest.push(t.tile);
        }
        assert_eq!(rest, order[1..]);
        // The next frame is queued before this one runs out, and starts with the busy flap.
        s.refresh(0, 2, FULL_BOARD_SCENE, &dark, 50);
        assert_eq!(s.pending.len(), BOARD_TILES);
        let (next, _guard) = s.pop_wave().unwrap();
        assert_eq!(next.tile, order[1], "the busy flap is passed over");
        drop(flying);
        let (again, _guard) = s.pop_wave().unwrap();
        assert_eq!(again.tile, order[0]);
    }

    #[test]
    fn the_other_scenes_still_step_at_most_every_200_ms() {
        let mut s = ShowSessionState::new();
        let dark = vec![0u8; BOARD_TILES * 4];
        s.refresh(0, 2, 1, &dark, 50);
        s.pending.clear();
        s.refresh(0, 2, 1, &dark, 50);
        assert!(s.pending.is_empty(), "stepped inside the floor");
        s.last_advance = Instant::now() - SCENE_STEP;
        let shown = render_scene_frame(1, 0);
        s.refresh(0, 2, 1, &shown, 50);
        let want: Vec<u16> = diff_board_frames(&shown, &render_scene_frame(1, 1))
            .iter()
            .map(|d| d.tile)
            .collect();
        assert!(!want.is_empty() && want.len() < BOARD_TILES);
        assert_eq!(s.pending.iter().map(|t| t.tile).collect::<Vec<_>>(), want);
    }

    /// The shared GPU host starts 150 VMs a second, half of what every step of New Year takes.
    /// From 9 on, each number is whole within its second, also with music on, when a VM holds its
    /// flap and its slot for the beat and the slots allow 256 starts a second at most. On a Starts
    /// host with music on, each number is whole on the beat the song ticks on, and so is the first
    /// half of the year. The greeting stands from two seconds after midnight to the loop's last
    /// two, when it is taken down.
    #[test]
    fn a_host_too_slow_for_every_step_still_shows_the_numbers() {
        let of_rank = |frame: &[u8], rank: u8| -> Vec<u8> {
            let shown = |c: &[u8]| (new_year_rank(c[0], c[3]) == rank) as u8 * c[3];
            frame.chunks(4).map(shown).collect()
        };
        // The host's ticks are not on the beat: they run any time after it.
        // A start is ready `took` µs after its tick.
        for (rate, armed, late, took) in [
            (1300, true, 0, 90_000),
            (1300, true, 30, 90_000),
            (1300, true, 0, 200_000),
            (150, false, 0, 90_000),
            (150, true, 0, 90_000),
        ] {
            // With starts that slow only the loop's 10 is looked at.
            let slow = took == 200_000;
            let mut s = ShowSessionState::new();
            let mut board = vec![0u8; BOARD_TILES * 4];
            let start = (32_000 * 55_000_000u64 + 7_300 + late) * 1000;
            let (t0, mut accum, mut flying, mut whole) = (Instant::now(), 0, Vec::new(), 0);
            for ms in (0..100_000u64).step_by(50) {
                let now_us = start + ms * 1000;
                flying.retain(|(lands, t, _): &(u64, TileTarget, InFlight)| {
                    if *lands <= now_us {
                        let o = usize::from(t.tile) * 4;
                        board[o..o + 4].copy_from_slice(&[t.r, t.g, t.b, t.glyph]);
                    }
                    *lands > now_us
                });
                let at = (now_us / 1000 - late) % 32_000;
                let rank = match at {
                    0..1_000 if rate == 150 => 2,
                    0..10_000 => 0,
                    10_000 if armed && rate == 1300 => 0,
                    12_000..30_000 => 1,
                    _ => 2,
                };
                let on_beat = armed && rate == 1300 && rank == 0;
                if ms > 10_000
                    && rank < 2
                    && (!slow || at == 0)
                    && at % 1000 == if on_beat { 0 } else { 950 }
                {
                    let step = (at / 1000) as u32 * 5 + if on_beat { 0 } else { 4 };
                    let want = of_rank(&render_scene_frame(NEW_YEAR_SCENE, step), rank);
                    let mut shown = of_rank(&board, rank);
                    if at == 10_000 {
                        // The last six flaps of the 1 go a beat later.
                        shown
                            .iter_mut()
                            .zip(&want)
                            .for_each(|(s, w)| *s = (*s).min(*w));
                    }
                    let same = shown == want;
                    assert!(
                        same,
                        "{rate}/s, music {armed}, {late} ms, {took} µs, {at} ms of the song"
                    );
                    whole += 1;
                }
                let count = tick_dispatch_count(rate, &mut accum) as usize;
                let (now, clock) = (
                    t0 + Duration::from_millis(ms),
                    scene_clock_ms(now_us, armed),
                );
                s.refresh_at(now, clock, 2, NEW_YEAR_SCENE, &board, count);
                for _ in 0..count.min(MAX_DEFAULT_SLOTS - flying.len()) {
                    let Some((target, guard)) = s.pop_wave() else {
                        break;
                    };
                    let o = usize::from(target.tile) * 4;
                    let sent = [target.r, target.g, target.b, target.glyph];
                    assert_ne!(board[o..o + 4], sent, "no start for what a flap shows");
                    // The slower starts of a busy host.
                    let ready = now_us + took;
                    let beat = next_beat_target_us(ready, BEAT_PERIOD_US);
                    flying.push((if armed { beat } else { ready }, target, guard));
                }
            }
            assert!(whole >= if slow { 2 } else { 70 }, "{whole}");
        }
    }

    /// The song's place in its loop is the clock's (`computeMusicOffsetSec`), and so is the
    /// countdown's: the number k from the start of second 10 - k of every 32 s, whenever the scene
    /// was chosen and however long the host stood still.
    #[test]
    fn new_years_numbers_turn_on_the_clocks_seconds() {
        let dark = vec![0u8; BOARD_TILES * 4];
        let t0 = Instant::now();
        for chosen_ms in [7_300u64, 31_990, 12_040] {
            let mut s = ShowSessionState::new();
            for ms in (0..90_000)
                .step_by(50)
                .filter(|ms| !(40_000..43_000).contains(ms))
            {
                let clock = 32_000 * 55_000_000 + chosen_ms + ms;
                s.pending.clear();
                s.refresh_at(
                    t0 + Duration::from_millis(ms),
                    clock,
                    2,
                    NEW_YEAR_SCENE,
                    &dark,
                    50,
                );
                let exact = (clock % 32_000) as f64 / 200.0;
                let off = (f64::from(s.show_step) - exact + 80.0).rem_euclid(160.0) - 80.0;
                assert!(
                    (-1.0..=0.2).contains(&off),
                    "{clock}: step {} at {exact}",
                    s.show_step
                );
            }
        }
    }

    /// Ticks come every 50 ms, some a little early. No step is lost or gained.
    #[test]
    fn a_scene_steps_every_200_ms_though_ticks_come_a_little_early_or_late() {
        let mut s = ShowSessionState::new();
        let dark = vec![0u8; BOARD_TILES * 4];
        let t0 = Instant::now();
        s.refresh_at(t0, 0, 2, 3, &dark, 50);
        let mut stepped = Vec::new();
        for tick in 1..=200u64 {
            s.pending.clear();
            let before = s.show_step;
            let early = [0, 900, 0, 400][(tick % 4) as usize] + tick % 7 * 100;
            let now = t0 + Duration::from_micros(tick * 50_000 - early);
            s.refresh_at(now, 0, 2, 3, &dark, 50);
            if s.show_step != before {
                stepped.push(tick);
            }
        }
        assert_eq!(stepped, (1..=50).map(|n| n * 4).collect::<Vec<u64>>());
    }

    /// A host that needed longer for a step goes on from there. It does not hurry to catch up.
    #[test]
    fn a_scene_that_fell_behind_does_not_catch_up() {
        let mut s = ShowSessionState::new();
        let dark = vec![0u8; BOARD_TILES * 4];
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        s.refresh_at(t0, 0, 2, 3, &dark, 50);
        assert!(s.pending.len() >= 50);
        s.refresh_at(at(1000), 0, 2, 3, &dark, 50);
        assert_eq!(s.show_step, 0, "stepped with flaps still waiting");
        let steps: Vec<u32> = [1050, 1100, 1200, 1250, 1450]
            .map(|ms| {
                s.pending.clear();
                s.refresh_at(at(ms), 0, 2, 3, &dark, 50);
                s.show_step
            })
            .to_vec();
        assert_eq!(steps, [1, 1, 1, 2, 3]);
    }

    #[tokio::test]
    async fn an_unknown_scene_is_refused_and_the_host_says_how_many_it_draws() {
        let engine = SharedEngine::new(1);
        let addr = serve_router(build_router(Arc::clone(&engine))).await;
        let (mut ws, _) = crate::tls_provider::ws_connect(format!("ws://{addr}/starts/v1"))
            .await
            .unwrap();
        let reply = answer(&mut ws, serde_json::json!({"type": "sync", "id": 1})).await;
        assert_eq!(reply["scenes"], 7);
        for id in [3u64, 7, 65_535, 65_541] {
            ws.send(WsMsg::Text(
                serde_json::json!({"type": "scene", "scene_id": id})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        }
        answer(&mut ws, serde_json::json!({"type": "sync", "id": 2})).await;
        assert_eq!(engine.mode_scene_rev().1, 3, "only scene 3 was taken");
    }

    /// The records of `run` of the Remember launcher at `rate` with `slots` steps in flight and a
    /// simulated guest that takes `CYCLE` over each, with the test's clock at each record.
    async fn remember_records(
        rate: u32,
        slots: usize,
        fail: Option<usize>,
        run: Duration,
    ) -> Vec<(Duration, CompletedVm)> {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_cfg(
            dir.path(),
            Some(dir.path().join("unused.sock")),
            4,
            3_600_000,
        );
        {
            let cfg = Arc::get_mut(&mut cfg).expect("the test holds the only handle");
            cfg.remember_sem = Arc::new(Semaphore::new(slots));
            cfg.sim_remember_hold = CYCLE;
            cfg.sim_remember_fail = fail;
        }
        let engine = SharedEngine::new(1);
        engine.set_mode(StartsMode::Remember);
        let (tx, mut rx) = mpsc::channel(1024);
        let start = tokio::time::Instant::now();
        let launcher = tokio::spawn(run_launcher(engine, cfg, rate, false, tx));
        let end = start + run;
        let mut got = Vec::new();
        loop {
            tokio::select! {
                done = rx.recv() => got.push((start.elapsed(), done.expect("the launcher stays up"))),
                _ = tokio::time::sleep_until(end) => break,
            }
        }
        launcher.abort();
        got
    }

    /// The median Remember cycle measured on staging.
    const CYCLE: Duration = Duration::from_millis(236);

    /// Each lineage's verified steps in order: its generations follow each other one by one, a
    /// cycle apart at least, so none ran twice at once.
    fn steps_by_lineage(got: &[(Duration, CompletedVm)]) -> Vec<usize> {
        (0..REMEMBER_COUNT)
            .map(|i| {
                let own: Vec<_> = got
                    .iter()
                    .filter(|(_, d)| d.rec.tile == remember_tile_index(i))
                    .filter(|(_, d)| d.rec.flags & REC_FLAG_FAILED == 0)
                    .collect();
                for (n, (at, d)) in own.iter().enumerate() {
                    assert_eq!(d.rec.gen as usize, n + 1, "lineage {i}");
                    if n > 0 {
                        assert!(*at - own[n - 1].0 >= CYCLE, "lineage {i} at {at:?}");
                    }
                }
                own.len()
            })
            .collect()
    }

    async fn remember_runs_at(rate: u32, slots: usize, per_sec: f64) {
        let secs = 10u64;
        let got = remember_records(rate, slots, None, Duration::from_secs(secs)).await;
        let steps = steps_by_lineage(&got);
        let n: usize = steps.iter().sum();
        eprintln!(
            "Remember with {slots} slots at {rate}/s: {n} steps in {secs} s of the test's clock"
        );
        assert_eq!(n, got.len(), "every step verified");
        let want = per_sec * secs as f64;
        assert!(
            (n as f64) >= want * 0.95 && (n as f64) <= want * 1.02,
            "{n} of {want}"
        );
        let (least, most) = (steps.iter().min().unwrap(), steps.iter().max().unwrap());
        assert!(
            most - least <= 1,
            "no lineage waits while another runs again: {steps:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn remember_runs_every_lineage_at_once_on_a_starts_host() {
        remember_runs_at(1_050, 36, 36.0 / 0.236).await;
    }

    #[tokio::test(start_paused = true)]
    async fn remember_keeps_twelve_slots_busy_beside_the_gpu_demos() {
        remember_runs_at(150, 12, 12.0 / 0.236).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_remember_lineage_waits_before_it_is_tried_again() {
        let got = remember_records(1_050, 36, Some(0), Duration::from_secs(10)).await;
        let tried: Vec<Duration> = got
            .iter()
            .filter(|(_, d)| d.rec.tile == remember_tile_index(0))
            .map(|(at, d)| {
                assert_ne!(d.rec.flags & REC_FLAG_FAILED, 0);
                *at
            })
            .collect();
        assert!(
            tried.len() >= 8 && tried.len() <= 11,
            "{} tries in 10 s",
            tried.len()
        );
        for pair in tried.windows(2) {
            assert!(pair[1] - pair[0] >= Duration::from_secs(1), "{pair:?}");
        }
        // The others keep their pace.
        assert!(
            got.len() - tried.len() >= 1_400,
            "{}",
            got.len() - tried.len()
        );
    }

    #[test]
    fn remember_takes_its_slots_from_the_rate_and_the_admission_slots() {
        // The agent gives four stores of 32.
        assert_eq!(remember_slots(150, 128), 12, "the GPU host");
        assert_eq!(remember_slots(1_050, 128), REMEMBER_COUNT, "a Starts host");
        assert_eq!(remember_slots(449, 128), 35);
        assert_eq!(remember_slots(450, 128), REMEMBER_COUNT);
        assert_eq!(remember_slots(1_050, 4), 4);
        assert_eq!(remember_slots(1, 128), 1);
    }

    fn lineage_at(idx: usize) -> Arc<tokio::sync::Mutex<RememberLineage>> {
        Arc::new(tokio::sync::Mutex::new(RememberLineage {
            idx,
            tile: remember_tile_index(idx),
            snapshot_tag: "base".into(),
            base_tag: "base".into(),
            gen: 0,
            r: 0,
            g: 0,
            b: 0,
            disk_persisted: false,
            chosen: false,
            chain: CHAIN_ZERO,
            last_pid: 0,
            prev_pid: 0,
            sim_checkpoint: None,
            sim_drop_next_set_reply: false,
        }))
    }

    async fn step_of(
        engine: &Arc<SharedEngine>,
        cfg: &Arc<WorkerConfig>,
        lin: &Arc<tokio::sync::Mutex<RememberLineage>>,
    ) -> VmRecord {
        let permit = cfg.remember_sem.clone().try_acquire_owned().unwrap();
        execute_remember_step(
            engine,
            cfg,
            permit,
            lin.clone().lock_owned().await,
            1,
            engine.vm_seq.fetch_add(1, Ordering::Relaxed),
            engine.next_nonce(),
            engine.next_nonce(),
            false,
        )
        .await
        .rec
    }

    /// Send `messages` over a viewer's socket and wait until the host has read them.
    async fn viewer_sends(engine: &Arc<SharedEngine>, messages: &[serde_json::Value]) {
        let addr = serve_router(build_router(Arc::clone(engine))).await;
        let (mut ws, _) = crate::tls_provider::ws_connect(format!("ws://{addr}/starts/v1"))
            .await
            .unwrap();
        // This viewer arrived alone, to the default board; the messages are Remember's.
        answer(&mut ws, serde_json::json!({"type": "sync", "id": 0})).await;
        engine.set_mode(StartsMode::Remember);
        for m in messages {
            ws.send(WsMsg::Text(m.to_string().into())).await.unwrap();
        }
        answer(&mut ws, serde_json::json!({"type": "sync", "id": 1})).await;
    }

    fn colour(tile: Option<u16>, r: u8) -> serde_json::Value {
        let mut m = serde_json::json!({"type": "inject_color", "r": r, "g": 22, "b": 33});
        if let Some(tile) = tile {
            m["tile"] = tile.into();
        }
        m
    }

    /// The colour flag of `tile`'s lineage as the next keyframe would carry it.
    fn says_chosen(engine: &SharedEngine, tile: u16) -> bool {
        let st = engine.board_state.lock().unwrap();
        let l = st.lineages.iter().find(|l| l.tile == tile).unwrap();
        l.flags & 4 != 0
    }

    #[tokio::test]
    async fn a_viewers_colour_stays_on_its_card_for_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let engine = SharedEngine::new(1);
        let cfg = test_cfg(
            dir.path(),
            Some(dir.path().join("unused.sock")),
            4,
            3_600_000,
        );
        engine.set_mode(StartsMode::Remember);
        let tile = remember_tile_index(2);
        let lin = lineage_at(2);
        viewer_sends(&engine, &[colour(Some(tile), 11)]).await;
        tokio::time::pause();

        for gen in 1..=4 {
            let rec = step_of(&engine, &cfg, &lin).await;
            assert_eq!((rec.gen, rec.r, rec.g, rec.b), (gen, 11, 22, 33));
            assert!(says_chosen(&engine, tile));
        }
        // A step that fails leaves the card its colour.
        lin.lock().await.sim_drop_next_set_reply = true;
        assert_ne!(
            step_of(&engine, &cfg, &lin).await.flags & REC_FLAG_FAILED,
            0
        );
        tokio::time::advance(Duration::from_secs(59)).await;
        let rec = step_of(&engine, &cfg, &lin).await;
        assert_eq!((rec.gen, rec.r), (5, 11), "59 s after the viewer chose it");

        tokio::time::advance(Duration::from_secs(2)).await;
        let rec = step_of(&engine, &cfg, &lin).await;
        let auto = PALETTE[(6 + 2) % PALETTE.len()];
        assert_eq!(
            (rec.gen, (rec.r, rec.g, rec.b)),
            (6, auto),
            "back to automatic"
        );
        assert!(!says_chosen(&engine, tile));
    }

    #[tokio::test]
    async fn a_newer_colour_replaces_the_one_a_card_keeps() {
        let dir = tempfile::tempdir().unwrap();
        let engine = SharedEngine::new(1);
        let cfg = test_cfg(
            dir.path(),
            Some(dir.path().join("unused.sock")),
            4,
            3_600_000,
        );
        engine.set_mode(StartsMode::Remember);
        let tile = remember_tile_index(3);
        let lin = lineage_at(3);
        // Taken also while the lineage's own step holds it.
        let held = lin.clone().lock_owned().await;
        viewer_sends(&engine, &[colour(Some(tile), 11)]).await;
        drop(held);
        assert_eq!(step_of(&engine, &cfg, &lin).await.r, 11);
        viewer_sends(&engine, &[colour(Some(tile), 77)]).await;
        assert_eq!(step_of(&engine, &cfg, &lin).await.r, 77);
        assert_eq!(step_of(&engine, &cfg, &lin).await.r, 77);
    }

    #[tokio::test]
    async fn a_colour_for_no_card_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let engine = SharedEngine::new(1);
        let cfg = test_cfg(
            dir.path(),
            Some(dir.path().join("unused.sock")),
            4,
            3_600_000,
        );
        engine.set_mode(StartsMode::Remember);
        let not_a_card = (0..BOARD_TILES as u16)
            .find(|t| (0..REMEMBER_COUNT).all(|i| remember_tile_index(i) != *t))
            .unwrap();
        viewer_sends(&engine, &[colour(None, 11), colour(Some(not_a_card), 11)]).await;
        for idx in 0..REMEMBER_COUNT {
            let rec = step_of(&engine, &cfg, &lineage_at(idx)).await;
            assert_ne!(rec.r, 11, "card {idx} took a colour sent to no card");
            assert!(!says_chosen(&engine, remember_tile_index(idx)));
        }
    }

    #[test]
    fn a_flood_of_dabs_neither_grows_full_boards_queue_nor_stops_its_wave() {
        let board = vec![0u8; BOARD_TILES * 4];
        let mut show = ShowSessionState::new();
        let dabs = |n: usize| {
            (0..n).map(|i| TileTarget {
                tile: (i % BOARD_TILES) as u16,
                r: 1,
                g: 2,
                b: 3,
                glyph: 32,
            })
        };
        // 100 ticks of the 53 starts of 1,050/s, with 10,000 dabs before each.
        let (mut dabbed, mut waved) = (0, 0);
        for _ in 0..100 {
            show.refresh(0, 1, FULL_BOARD_SCENE, &board, 53);
            show.dab(dabs(10_000));
            assert!(
                show.queued() <= SHOW_PENDING_CAP + BOARD_TILES,
                "{} flaps queued",
                show.queued()
            );
            for _ in 0..53 {
                let (target, flying) = show.pop_wave().expect("a next flap");
                drop(flying);
                if (target.r, target.g, target.b) == (1, 2, 3) {
                    dabbed += 1;
                } else {
                    waved += 1;
                }
            }
        }
        assert!(show.show_step >= 2, "the wave stood at {}", show.show_step);
        assert!(waved >= 2_600 && dabbed >= 2_600, "{waved} {dabbed}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_remember_step_that_panics_waits_before_its_lineage_runs_again() {
        let mut queue = RememberQueue::new();
        let now = tokio::time::Instant::now;
        let mut turns = Vec::new();
        for _ in 0..REMEMBER_COUNT {
            turns.push(queue.next(now()).await.expect("an idle lineage"));
        }
        let turn = turns.pop().unwrap();
        let idx = turn.idx;
        let step = tokio::spawn(async move {
            let _turn = turn;
            panic!("a step that panics");
        });
        assert!(step.await.unwrap_err().is_panic());
        let soon = now() + REMEMBER_RETRY_AFTER / 2;
        assert!(queue.next(soon).await.is_none(), "tried again at once");
        let later = now() + REMEMBER_RETRY_AFTER;
        assert_eq!(queue.next(later).await.expect("it runs again").idx, idx);
    }

    #[tokio::test]
    async fn a_viewer_who_arrives_alone_finds_no_card_held() {
        let dir = tempfile::tempdir().unwrap();
        let engine = SharedEngine::new(1);
        let cfg = test_cfg(
            dir.path(),
            Some(dir.path().join("unused.sock")),
            4,
            3_600_000,
        );
        let tile = remember_tile_index(2);
        let first = engine.join(0);
        engine.hold_remember_color(tile, (11, 22, 33));
        assert_eq!(step_of(&engine, &cfg, &lineage_at(2)).await.r, 11);
        let second = engine.join(0);
        assert_eq!(engine.held_remember_color(2), Some((11, 22, 33)));
        assert!(says_chosen(&engine, tile), "somebody was watching");
        drop(first);
        drop(second);
        let _alone = engine.join(0);
        assert_eq!(engine.held_remember_color(2), None);
        assert!(!says_chosen(&engine, tile));
    }

    #[test]
    fn one_flap_dabbed_over_and_over_leaves_room_for_the_others() {
        let dab = |tile: u16, r: u8| TileTarget {
            tile,
            r,
            g: 2,
            b: 3,
            glyph: 32,
        };
        let mut show = ShowSessionState::new();
        show.dab((0..=BOARD_TILES).map(|i| dab(7, (i % 251) as u8)));
        show.dab([dab(8, 9)]);
        let mut got = Vec::new();
        while let Some((target, flying)) = show.pop_wave() {
            drop(flying);
            got.push((target.tile, target.r));
        }
        assert_eq!(got, [(7, (BOARD_TILES % 251) as u8), (8, 9)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_step_in_flight_over_a_board_reset_does_not_mark_its_card() {
        let dir = tempfile::tempdir().unwrap();
        let engine = SharedEngine::new(1);
        let mut cfg = test_cfg(
            dir.path(),
            Some(dir.path().join("unused.sock")),
            4,
            3_600_000,
        );
        Arc::get_mut(&mut cfg).unwrap().sim_remember_hold = Duration::from_secs(1);
        let tile = remember_tile_index(2);
        let lin = lineage_at(2);
        engine.hold_remember_color(tile, (11, 22, 33));
        let step = tokio::spawn({
            let (engine, cfg, lin) = (Arc::clone(&engine), Arc::clone(&cfg), Arc::clone(&lin));
            async move { step_of(&engine, &cfg, &lin).await }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _alone = engine.join(0);
        let rec = step.await.unwrap();
        assert_eq!(rec.r, 11, "the step began with the colour");
        assert!(!says_chosen(&engine, tile), "no card holds a colour");
        step_of(&engine, &cfg, &lin).await;
        assert!(!says_chosen(&engine, tile));
    }
}
