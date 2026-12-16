//! Live coordinator + host worker engine for the `?mode=starts` Solari split-flap demo.
//!
//! Serves:
//! - `GET /starts/v1` (WebSocket): 20 Hz `FSTR` v1 binary frames (`TICK`, `KEYFRAME`,
//!   `SECOND_SUMMARY`, `GAP`) plus JSON viewer intents (`sync`, `mode`, `scene`, `ram_disk`,
//!   `audio_sync`, `inject_color`).
//! - `GET /starts/audit?sec=<unix_sec>`: raw verified VM receipts for that second as NDJSON.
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

use crate::cli::FleetStartsDemoArgs;
use anyhow::{bail, Context, Result};
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use fleet_starts::scenes::{
    diff_board_frames, remember_tile_index, render_scene_frame, REMEMBER_COUNT,
};
use fleet_starts::stream::{
    Digest64, LineageSummary, SecondSummary, StartsMode, StreamFrame, StreamPayload, VmRecord,
    BOARD_COLS, BOARD_ROWS, BOARD_TILES, REC_FLAG_BEAT_ARMED, REC_FLAG_DISK_VERIFIED,
    REC_FLAG_FAILED, REC_FLAG_REMEMBER_GET_OK, REC_FLAG_STALE_BOARD, REC_FLAG_VERIFIED_MAC,
};
use fleet_starts::{
    chain_step, GuestReply, GuestReq, GuestState, CHAIN_ZERO, DEFAULT_GUEST_KEY, GUEST_FRAME_LEN,
    GUEST_VSOCK_PORT, REPLY_FLAG_DISK_PERSISTED, REPLY_FLAG_DISK_VERIFIED, REPLY_PONG, REPLY_STATE,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};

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

/// Bounded reaping grace applied AFTER a VM completes or hits its `lease_ms` deadline.
/// Distinct from `lease_ms`: any reply arriving after `lease_ms` is rejected as failed.
const EPHEMERAL_REAP_GRACE: Duration = Duration::from_millis(500);
const HELPER_REAP_GRACE: Duration = Duration::from_secs(2);
const SHOW_PENDING_CAP: usize = BOARD_TILES * 2;
/// Musical beat grid period for Beat Arm mode (120 BPM = 500 ms per beat, matching starts-audio).
const BEAT_PERIOD_US: u64 = 500_000;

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

/// Distinct generation-specific Remember snapshot tag so a failed or timed-out snapshot never
/// overwrites the previous generation's checkpoint needed for retry.
fn remember_gen_tag(base_tag: &str, lin_idx: usize, gen: u32) -> String {
    format!("{base_tag}-lin-{lin_idx:02}-g{gen}")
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

struct SharedEngine {
    mode: AtomicU8,
    scene_id: AtomicU16,
    board_rev: AtomicU64,
    ram_disk: AtomicBool,
    audio_sync: AtomicBool,
    keyframe_dirty: AtomicBool,
    seq: AtomicU64,
    vm_seq: AtomicU32,
    nonce_seq: AtomicU64,
    board: Mutex<Vec<u8>>,
    lineages: Mutex<Vec<LineageSummary>>,
    audit_by_sec: Mutex<BTreeMap<u64, Vec<VmRecord>>>,
    injected_tiles: Mutex<VecDeque<TileTarget>>,
    /// Per-lineage pending viewer colors stored outside each lineage's async mutex so clicks
    /// arriving while a lineage is mid-restore or mid-snapshot are retained instead of dropped.
    remember_injected: Mutex<Vec<Option<(u8, u8, u8)>>>,
    active_teardowns: Mutex<BTreeMap<u64, usize>>,
    tx: broadcast::Sender<Arc<Vec<u8>>>,
    active_hosts: u16,
}

impl SharedEngine {
    fn new(active_hosts: u16) -> Arc<Self> {
        let (tx, _) = broadcast::channel(512);
        let mut board = vec![0u8; BOARD_TILES * 4];
        for i in 0..BOARD_TILES {
            board[i * 4] = 22;
            board[i * 4 + 1] = 24;
            board[i * 4 + 2] = 28;
            board[i * 4 + 3] = b' ';
        }
        Arc::new(Self {
            mode: AtomicU8::new(StartsMode::Ping as u8),
            scene_id: AtomicU16::new(0),
            board_rev: AtomicU64::new(1),
            ram_disk: AtomicBool::new(true),
            audio_sync: AtomicBool::new(false),
            keyframe_dirty: AtomicBool::new(false),
            seq: AtomicU64::new(1),
            vm_seq: AtomicU32::new(1),
            nonce_seq: AtomicU64::new(0x517c_c1b7_2722_0a95),
            board: Mutex::new(board),
            lineages: Mutex::new(Vec::new()),
            audit_by_sec: Mutex::new(BTreeMap::new()),
            injected_tiles: Mutex::new(VecDeque::new()),
            remember_injected: Mutex::new(vec![None; REMEMBER_COUNT]),
            active_teardowns: Mutex::new(BTreeMap::new()),
            tx,
            active_hosts,
        })
    }

    fn mark_keyframe_dirty(&self) {
        self.keyframe_dirty.store(true, Ordering::Release);
    }

    fn advance_board_rev(&self) -> u64 {
        self.board_rev.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn current_board_rev(&self) -> u64 {
        self.board_rev.load(Ordering::Acquire)
    }

    fn queue_remember_color(&self, tile: u16, fallback_idx: usize, rgb: (u8, u8, u8)) {
        let idx = (0..REMEMBER_COUNT)
            .find(|&i| remember_tile_index(i) == tile)
            .unwrap_or(fallback_idx % REMEMBER_COUNT);
        let mut slots = self.remember_injected.lock().unwrap();
        slots[idx] = Some(rgb);
    }

    fn take_remember_color(&self, idx: usize) -> Option<(u8, u8, u8)> {
        let mut slots = self.remember_injected.lock().unwrap();
        slots.get_mut(idx).and_then(Option::take)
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
        {
            let mut ls = self.lineages.lock().unwrap();
            if let Some(slot) = ls.iter_mut().find(|l| l.tile == summary.tile) {
                *slot = summary;
            } else {
                ls.push(summary);
            }
        }
        self.mark_keyframe_dirty();
    }

    fn current_mode(&self) -> StartsMode {
        StartsMode::from_u8(self.mode.load(Ordering::Relaxed)).unwrap_or(StartsMode::Ping)
    }

    fn stream_flags(&self) -> u8 {
        let mut f = 0u8;
        if self.audio_sync.load(Ordering::Relaxed) {
            f |= 1 << 1;
        }
        if self.ram_disk.load(Ordering::Relaxed) {
            f |= 1 << 2;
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

    fn encode_keyframe_with_seq(&self, seq: u64, base_us: u64) -> Arc<Vec<u8>> {
        let board = self.board.lock().unwrap().clone();
        let lineages = self.lineages.lock().unwrap().clone();
        let frame = StreamFrame {
            mode: self.current_mode(),
            flags: self.stream_flags(),
            seq,
            base_us,
            payload: StreamPayload::Keyframe {
                cols: BOARD_COLS,
                rows: BOARD_ROWS,
                scene_id: self.scene_id.load(Ordering::Relaxed),
                board,
                lineages,
            },
        };
        Arc::new(frame.encode())
    }
}

struct WorkerConfig {
    fcvm_bin: PathBuf,
    snapshot: Option<String>,
    stores: Vec<(PathBuf, Arc<Semaphore>)>,
    remember_store: PathBuf,
    remember_sem: Arc<Semaphore>,
    remember_memory_dir: Option<PathBuf>,
    sim_unix_sock: Option<PathBuf>,
    lease_ms: u64,
    guest_key: [u8; 32],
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
#[allow(clippy::too_many_arguments)]
async fn execute_real_vm_cycle(
    engine: &Arc<SharedEngine>,
    cfg: &WorkerConfig,
    store_slot: usize,
    _permit: OwnedSemaphorePermit,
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

    let mut cmd = Command::new(&cfg.fcvm_bin);
    cmd.args([
        "snapshot",
        "run",
        "--snapshot",
        snapshot,
        "--name",
        &vm_name,
        "--no-dirty-tracking",
    ])
    .arg("--vsock-dir")
    .arg(vsock_tmp.path())
    .env("FCVM_DATA_DIR", store_dir)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .kill_on_drop(true);
    arm_pdeathsig(&mut cmd, libc::SIGTERM);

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
        let cur_board_rev = engine.current_board_rev();

        let mut batch: Vec<VmRecord> = Vec::new();
        let mut rx_drained = true;
        {
            let mut board = engine.board.lock().unwrap();
            let mut audit = engine.audit_by_sec.lock().unwrap();
            while let Ok(done) = rx.try_recv() {
                let mut rec = done.rec;
                rec.t_start_du = (done.t_start_us as i64 - base_us as i64)
                    .clamp(i32::MIN as i64, i32::MAX as i64)
                    as i32;
                let verified_ok =
                    (rec.flags & REC_FLAG_VERIFIED_MAC) != 0 && (rec.flags & REC_FLAG_FAILED) == 0;
                if verified_ok {
                    if done.board_rev != cur_board_rev {
                        rec.flags |= REC_FLAG_STALE_BOARD;
                    }
                    let start_to_pong_us = u64::from(rec.d_ready_us)
                        + u64::from(rec.d_ping_us)
                        + u64::from(rec.d_pong_us);
                    let t_pong_us =
                        (base_us as i64 + i64::from(rec.t_start_du) + start_to_pong_us as i64)
                            .max(0) as u64;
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
                    if done.board_rev == cur_board_rev && (rec.tile as usize) < BOARD_TILES {
                        let o = (rec.tile as usize) * 4;
                        board[o] = rec.r;
                        board[o + 1] = rec.g;
                        board[o + 2] = rec.b;
                        board[o + 3] = rec.glyph;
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
        }

        let mut pending_summaries: Vec<SecondSummary> = Vec::new();
        if rx_drained {
            let close_up_to = base_us
                .saturating_sub(SUMMARY_GRACE_US)
                .checked_div(1_000_000)
                .unwrap_or(0)
                .saturating_sub(1);
            let scene_id = engine.scene_id.load(Ordering::Relaxed);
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

        let mode = engine.current_mode();
        let flags = engine.stream_flags();
        if engine.keyframe_dirty.swap(false, Ordering::AcqRel) {
            let seq = engine.seq.fetch_add(1, Ordering::Relaxed);
            let _ = engine
                .tx
                .send(engine.encode_keyframe_with_seq(seq, base_us));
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

/// Paced launcher dispatching `rate` starts/s across all configured stores in Ping and Show
/// modes (acquiring admission credits BEFORE spawning tasks), and driving serialized stateful
/// `RESTORE -> GET -> SET -> SNAPSHOT --stop` lineages in Remember mode.
async fn run_launcher(
    engine: Arc<SharedEngine>,
    cfg: Arc<WorkerConfig>,
    rate: u32,
    tx: mpsc::Sender<CompletedVm>,
) {
    let rate = rate.max(1);
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut sweep_tile: u16 = 0;
    let mut store_rr: usize = 0;
    let mut frac_accum: u32 = 0;
    let mut show_step: u32 = 0;
    let mut last_scene_id: u16 = u16::MAX;
    let mut last_show_advance = Instant::now();
    let mut show_pending: VecDeque<TileTarget> = VecDeque::new();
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
                chain: CHAIN_ZERO,
                last_pid: 0,
                prev_pid: 0,
                sim_guest: None,
            }))
        })
        .collect();

    loop {
        tick.tick().await;
        let mode = engine.current_mode();
        let board_rev = engine.current_board_rev();
        let count = tick_dispatch_count(rate, &mut frac_accum);

        match mode {
            StartsMode::Ping => {
                for _ in 0..count {
                    // Acquire admission credit BEFORE spawning so overload drops opportunities
                    // instead of building an unbounded queue of sleeping tasks.
                    let Some((store_slot, permit)) = try_acquire_store_permit(&cfg, &mut store_rr)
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
                        let (r, g, b) = PALETTE[((vm_seq as usize / 125)
                            + (col as usize / 8)
                            + (row as usize % 2))
                            % PALETTE.len()];
                        let glyph = b'0' + (vm_seq % 10) as u8;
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
                let scene_id = engine.scene_id.load(Ordering::Relaxed);
                let armed =
                    engine.audio_sync.load(Ordering::Relaxed) && (scene_id == 1 || scene_id == 3);
                if scene_id != last_scene_id {
                    last_scene_id = scene_id;
                    show_step = 0;
                    show_pending.clear();
                    let cur = engine.board.lock().unwrap().clone();
                    let target_buf = render_scene_frame(scene_id, 0);
                    for d in diff_board_frames(&cur, &target_buf) {
                        if show_pending.len() >= SHOW_PENDING_CAP {
                            break;
                        }
                        show_pending.push_back(TileTarget {
                            tile: d.tile,
                            r: d.r,
                            g: d.g,
                            b: d.b,
                            glyph: d.glyph,
                        });
                    }
                    last_show_advance = Instant::now();
                } else if scene_id != 4
                    && show_pending.len() < count as usize
                    && last_show_advance.elapsed() >= Duration::from_millis(200)
                {
                    show_step = show_step.wrapping_add(1);
                    last_show_advance = Instant::now();
                    let cur = engine.board.lock().unwrap().clone();
                    let target_buf = render_scene_frame(scene_id, show_step);
                    for d in diff_board_frames(&cur, &target_buf) {
                        if show_pending.len() >= SHOW_PENDING_CAP {
                            break;
                        }
                        show_pending.push_back(TileTarget {
                            tile: d.tile,
                            r: d.r,
                            g: d.g,
                            b: d.b,
                            glyph: d.glyph,
                        });
                    }
                }
                {
                    let mut q = engine.injected_tiles.lock().unwrap();
                    while let Some(t) = q.pop_front() {
                        if show_pending.len() >= SHOW_PENDING_CAP {
                            show_pending.pop_front();
                        }
                        show_pending.push_back(t);
                    }
                }
                let dispatch = show_pending.len().min(count as usize);
                for _ in 0..dispatch {
                    // Acquire credit BEFORE popping from `show_pending` so overloaded ticks leave
                    // remaining scene deltas queued instead of spawning waiting tasks.
                    let Some((store_slot, permit)) = try_acquire_store_permit(&cfg, &mut store_rr)
                    else {
                        break;
                    };
                    let Some(target) = show_pending.pop_front() else {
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
                        let _ = tx_c.send(done).await;
                    });
                }
            }
            StartsMode::Remember => {
                let persist_disk = engine.ram_disk.load(Ordering::Relaxed);
                // Any viewer color injected via `injected_tiles` before switching into Remember
                // is routed into `engine.remember_injected` (which is never blocked by an active
                // lineage's VM cycle mutex).
                {
                    let mut q = engine.injected_tiles.lock().unwrap();
                    while let Some(inj) = q.pop_front() {
                        engine.queue_remember_color(inj.tile, store_rr, (inj.r, inj.g, inj.b));
                    }
                }
                let mut launched = 0usize;
                for _ in 0..REMEMBER_COUNT {
                    if launched >= 2 {
                        break;
                    }
                    let Ok(permit) = cfg.remember_sem.clone().try_acquire_owned() else {
                        break;
                    };
                    let idx = store_rr % REMEMBER_COUNT;
                    store_rr = store_rr.wrapping_add(1);
                    let Ok(lin_guard) = remember_lineages[idx].clone().try_lock_owned() else {
                        drop(permit);
                        continue;
                    };
                    launched += 1;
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
                        let _ = tx_c.send(done).await;
                    });
                }
            }
        }
    }
}

/// Independent per-lineage simulated Unix guest server (used only when `--sim-unix-sock` is set)
/// so each of the 36 Remember lineages verifies `GET` before `SET` against its own RAM and disk
/// state with zero cross-lineage interference.
struct SimRememberGuest {
    _dir: tempfile::TempDir,
    sock_path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl SimRememberGuest {
    fn start(key: [u8; 32], pid: u32) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let sock_path = dir.path().join("lin.sock");
        let state_file = dir.path().join("color");
        let listener = UnixListener::bind(&sock_path)?;
        let state = Arc::new(Mutex::new(GuestState::new(key, pid)));
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&state);
                let sf = state_file.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; GUEST_FRAME_LEN];
                    while stream.read_exact(&mut buf).await.is_ok() {
                        let Ok(req) = GuestReq::decode(&buf) else {
                            break;
                        };
                        let reply = st.lock().unwrap().handle(req, 100, Some(&sf));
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
            task,
        })
    }
}

impl Drop for SimRememberGuest {
    fn drop(&mut self) {
        self.task.abort();
    }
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
    chain: [u8; 32],
    last_pid: u32,
    prev_pid: u32,
    sim_guest: Option<SimRememberGuest>,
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
    let (next_r, next_g, next_b) = engine
        .take_remember_color(lin_idx)
        .unwrap_or_else(|| PALETTE[(next_gen as usize + lin_idx) % PALETTE.len()]);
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
        flags: 0,
        gen: lin.gen,
        last_pid: lin.last_pid,
        prev_pid: lin.prev_pid,
        snapshot_us: 0,
        chain_prefix: lin.chain[..8].try_into().unwrap(),
    });

    let check_disk = lin.gen > 0 && lin.disk_persisted;
    let prev_color_rgb = ((u32::from(lin.r)) << 16) | ((u32::from(lin.g)) << 8) | u32::from(lin.b);
    let prev_chain_prefix: [u8; 8] = lin.chain[..8].try_into().unwrap();

    // Non-KVM simulated Unix path: independent per-lineage guest state, verifying GET BEFORE SET
    // and then verifying SET's reply before committing the new generation.
    if cfg.sim_unix_sock.is_some() {
        if lin.sim_guest.is_none() {
            match SimRememberGuest::start(cfg.guest_key, 20_000 + lin_idx as u32) {
                Ok(g) => lin.sim_guest = Some(g),
                Err(_) => {
                    return CompletedVm::failed(
                        t_start_us,
                        board_rev,
                        failed_record(target, vm_seq, 0, nonce_get),
                    );
                }
            }
        }
        let sock_path = lin.sim_guest.as_ref().unwrap().sock_path.clone();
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

        engine.upsert_lineage_and_broadcast(LineageSummary {
            tile,
            r: next_r,
            g: next_g,
            b: next_b,
            phase: 2,
            flags: 1 | if disk_ok { 2 } else { 0 },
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
    let next_tag = remember_gen_tag(&lin.base_tag, lin_idx, next_gen);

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
            let rpc_budget = remaining.min(Duration::from_millis(500));
            let attempt = tokio::time::timeout(rpc_budget, async {
                let (mut reader, mut writer) = vsock_connect(&vsock_sock, GUEST_VSOCK_PORT).await?;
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

    // 2. Snapshot the mutated VM into the distinct `next_tag` within the remaining `lease_ms`
    // budget, keeping a child handle so timeout kills and reaps the snapshot helper before
    // returning or releasing the lineage mutex.
    let snap_remaining = lease_deadline.saturating_duration_since(Instant::now());
    let mut snap_ok = false;
    if !snap_remaining.is_zero() {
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
            ])
            .env("FCVM_DATA_DIR", &cfg.remember_store)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(mem_dir) = &cfg.remember_memory_dir {
            snap_cmd.arg("--memory-dir").arg(mem_dir);
        }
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
                    Ok(Some(status)) if status.success() && Instant::now() <= lease_deadline => {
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

    if !snap_ok {
        terminate_and_reap(&mut child, HELPER_REAP_GRACE).await;
        // Best-effort cleanup of any partially published `next_tag`, keeping `lin.snapshot_tag`
        // intact for retry.
        let partial_dir = cfg.remember_store.join("snapshots").join(&next_tag);
        let _ = crate::storage::disk::remove_snapshot_dir(&partial_dir).await;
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

    // Commit the new checkpoint tag and retire the previous generation's checkpoint (never the
    // shared base snapshot).
    let prev_tag = std::mem::replace(&mut lin.snapshot_tag, next_tag);
    if prev_tag != lin.base_tag {
        let old_dir = cfg.remember_store.join("snapshots").join(&prev_tag);
        let _ = crate::storage::disk::remove_snapshot_dir(&old_dir).await;
    }

    lin.prev_pid = lin.last_pid;
    lin.last_pid = child_pid;
    lin.gen = next_gen;
    lin.r = next_r;
    lin.g = next_g;
    lin.b = next_b;
    lin.chain = expected_next_chain;
    lin.disk_persisted = persist_disk;

    engine.upsert_lineage_and_broadcast(LineageSummary {
        tile,
        r: next_r,
        g: next_g,
        b: next_b,
        phase: 2,
        flags: 1 | if disk_ok { 2 } else { 0 },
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

#[derive(Deserialize)]
struct AuditQuery {
    sec: Option<u64>,
}

async fn audit_handler(
    Query(q): Query<AuditQuery>,
    State(engine): State<Arc<SharedEngine>>,
) -> Response {
    let body = {
        let audit = engine.audit_by_sec.lock().unwrap();
        let sec = q
            .sec
            .or_else(|| audit.keys().next_back().copied())
            .unwrap_or(0);
        let mut out = String::new();
        if let Some(recs) = audit.get(&sec) {
            for r in recs {
                if let Ok(line) = serde_json::to_string(r) {
                    out.push_str(&line);
                    out.push('\n');
                }
            }
        }
        out
    };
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
    let mut rx = engine.tx.subscribe();

    // Immediate keyframe on connect (seq=0) so client hydrates cleanly without consuming
    // a broadcast sequence number or racing run_aggregator.
    let kf = engine.encode_keyframe_with_seq(0, unix_us_now());
    if sink
        .send(Message::Binary((*kf).clone().into()))
        .await
        .is_err()
    {
        return;
    }

    let (direct_tx, mut direct_rx) = mpsc::channel::<Message>(64);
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
                            let gap = StreamFrame {
                                mode: StartsMode::Ping,
                                flags: 0,
                                seq: 0,
                                base_us: unix_us_now(),
                                payload: StreamPayload::Gap {
                                    from_seq: 0,
                                    to_seq: skipped,
                                    dropped_records: (skipped as u32).saturating_mul(50),
                                },
                            };
                            if sink.send(Message::Binary(gap.encode().into())).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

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
                });
                let _ = direct_tx.try_send(Message::Text(reply.to_string().into()));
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
                        engine.mode.store(mode as u8, Ordering::Relaxed);
                        engine.advance_board_rev();
                        engine.mark_keyframe_dirty();
                    }
                }
            }
            Some("scene") => {
                if let Some(id) = val.get("scene_id").and_then(|v| v.as_u64()) {
                    engine.scene_id.store(id as u16, Ordering::Relaxed);
                    engine.advance_board_rev();
                    engine.mark_keyframe_dirty();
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
                    engine.audio_sync.store(on, Ordering::Relaxed);
                    engine.mark_keyframe_dirty();
                }
            }
            Some("inject_color") => {
                let tile = val.get("tile").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                let r = val.get("r").and_then(|v| v.as_u64()).unwrap_or(245) as u8;
                let g = val.get("g").and_then(|v| v.as_u64()).unwrap_or(166) as u8;
                let b = val.get("b").and_then(|v| v.as_u64()).unwrap_or(35) as u8;
                let glyph = val.get("glyph").and_then(|v| v.as_u64()).unwrap_or(32) as u8;
                if (tile as usize) < BOARD_TILES {
                    if engine.current_mode() == StartsMode::Remember {
                        let fallback = engine.vm_seq.load(Ordering::Relaxed) as usize;
                        engine.queue_remember_color(tile, fallback, (r, g, b));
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

fn build_router(engine: Arc<SharedEngine>) -> Router {
    Router::new()
        .route("/starts/v1", get(ws_handler))
        .route("/starts/audit", get(audit_handler))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(engine)
}

pub async fn run(args: FleetStartsDemoArgs) -> Result<()> {
    if args.snapshot.is_none() && args.sim_unix_sock.is_none() {
        bail!("--snapshot <tag> (or --sim-unix-sock <path> for tests) is required");
    }
    let stores_raw = if args.stores.is_empty() {
        vec![crate::paths::data_dir()]
    } else {
        args.stores.clone()
    };
    let stores: Vec<(PathBuf, Arc<Semaphore>)> = stores_raw
        .into_iter()
        .map(|p| {
            (
                p,
                Arc::new(Semaphore::new(args.max_inflight_per_store.max(1))),
            )
        })
        .collect();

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
    let remember_store = args
        .remember_store
        .unwrap_or_else(|| stores.last().unwrap().0.clone());
    let remember_sem = Arc::new(Semaphore::new(args.max_inflight_per_store.clamp(1, 12)));
    let fcvm_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("fcvm"));
    let engine = SharedEngine::new(stores.len().max(1) as u16);
    let cfg = Arc::new(WorkerConfig {
        fcvm_bin,
        snapshot: args.snapshot,
        stores,
        remember_store,
        remember_sem,
        remember_memory_dir: args.remember_memory_dir,
        sim_unix_sock: args.sim_unix_sock,
        lease_ms: args.lease_ms,
        guest_key: DEFAULT_GUEST_KEY,
    });

    let (rec_tx, rec_rx) = mpsc::channel(4096);
    tokio::spawn(run_aggregator(Arc::clone(&engine), rec_rx));
    tokio::spawn(run_launcher(Arc::clone(&engine), cfg, args.rate, rec_tx));

    let listener = tokio::net::TcpListener::bind(&args.listen)
        .await
        .with_context(|| format!("bind {}", args.listen))?;
    let local = listener.local_addr()?;
    info!(%local, rate = args.rate, "starts-demo server listening");
    axum::serve(listener, build_router(engine))
        .await
        .context("serving starts-demo")?;
    warn!("starts-demo exited");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg(
        dir: &Path,
        sim_sock: Option<PathBuf>,
        max_inflight: usize,
        lease_ms: u64,
    ) -> Arc<WorkerConfig> {
        Arc::new(WorkerConfig {
            fcvm_bin: PathBuf::from("fcvm"),
            snapshot: None,
            stores: vec![(dir.to_path_buf(), Arc::new(Semaphore::new(max_inflight)))],
            remember_store: dir.to_path_buf(),
            remember_sem: Arc::new(Semaphore::new(4)),
            remember_memory_dir: None,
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

        let raw = tokio::time::timeout(Duration::from_secs(2), sub.recv())
            .await
            .expect("timed out waiting for FSTR tick")
            .unwrap();
        let frame = StreamFrame::decode(&raw).unwrap();
        match frame.payload {
            StreamPayload::Tick(recs) => {
                assert!(!recs.is_empty());
                assert!(recs.iter().all(|r| (r.flags & REC_FLAG_VERIFIED_MAC) != 0));
            }
            other => panic!("expected Tick frame, got {other:?}"),
        }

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
    async fn injected_remember_color_is_retained_while_lineage_mutex_is_held() {
        let engine = SharedEngine::new(1);
        let tile = remember_tile_index(3);
        let lin_mutex = Arc::new(tokio::sync::Mutex::new(()));
        let _held = lin_mutex.lock().await;

        // Viewer injects color while lineage 3's mutex is held by an in-flight restore/snapshot.
        engine.queue_remember_color(tile, 0, (12, 34, 56));
        drop(_held);

        assert_eq!(engine.take_remember_color(3), Some((12, 34, 56)));
        assert_eq!(engine.take_remember_color(3), None);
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
    fn remember_next_snapshot_tag_is_distinct_per_generation_and_preserves_base() {
        let base = "starts-base";
        let g1 = remember_gen_tag(base, 4, 1);
        let g2 = remember_gen_tag(base, 4, 2);
        assert_ne!(g1, base);
        assert_ne!(g2, base);
        assert_ne!(g1, g2);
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
            chain: CHAIN_ZERO,
            last_pid: 0,
            prev_pid: 0,
            sim_guest: None,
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
            chain: CHAIN_ZERO,
            last_pid: 0,
            prev_pid: 0,
            sim_guest: None,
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
        let (rec_tx, rec_rx) = mpsc::channel(16);
        let agg = tokio::spawn(run_aggregator(Arc::clone(&engine), rec_rx));
        let mut sub = engine.tx.subscribe();

        let old_rev = engine.current_board_rev();
        // Paint tile 5 green in the current board, then advance board_rev (scene switch).
        {
            let mut b = engine.board.lock().unwrap();
            b[5 * 4] = 46;
            b[5 * 4 + 1] = 196;
            b[5 * 4 + 2] = 134;
            b[5 * 4 + 3] = b'G';
        }
        engine.advance_board_rev();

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

        let raw = tokio::time::timeout(Duration::from_secs(2), sub.recv())
            .await
            .expect("tick timeout")
            .unwrap();
        let frame = StreamFrame::decode(&raw).unwrap();
        match frame.payload {
            StreamPayload::Tick(recs) => {
                assert_eq!(recs.len(), 1);
                assert_ne!(recs[0].flags & REC_FLAG_STALE_BOARD, 0);
            }
            other => panic!("expected Tick, got {other:?}"),
        }
        // Server board tile 5 must still hold the newer scene's green pixel, not stale red.
        let b = engine.board.lock().unwrap();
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
                    let req = GuestReq::decode(&buf).unwrap();
                    let reply = state.lock().unwrap().handle(req, 100, None);
                    let _ = stream.write_all(&reply.encode()).await;
                }
            }
        });

        let engine = SharedEngine::new(1);
        let cfg = test_cfg(dir.path(), Some(sock), 4, 2000);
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
        let measured_err = done
            .beat_err_us
            .expect("armed cycle must measure beat error");

        // Verify SecBucket reports the measured beat error rather than hardcoding 0.
        let mut bucket = SecBucket::new();
        bucket.beat_errs.push(measured_err);
        bucket.beat_errs.push(420);
        bucket.beat_errs.push(-1500);
        let summary = bucket.into_summary(1_700_000_000, 1, 1);
        assert_ne!(summary.beat_err_p99_us, 0);
        server_task.abort();
    }
}
