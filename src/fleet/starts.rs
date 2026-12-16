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
//! 1. Worker launches a clone VM (`fcvm snapshot run --vsock-dir <dir>`) under per-store
//!    semaphore credits and a hard `lease_ms` deadline.
//! 2. Coordinator/worker opens Firecracker's host vsock UDS (`CONNECT 5000\n` -> `OK ...`),
//!    sends a 64-byte `PING` carrying a fresh coordinator `nonce`, and verifies the guest's
//!    `HMAC-SHA256` `PONG`.
//! 3. Worker tears down the VM (`SIGTERM`, escalating to `SIGKILL` on lease expiry) and only
//!    emits a verified `VmRecord` once both `PONG` verification and teardown succeed.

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
    REC_FLAG_FAILED, REC_FLAG_REMEMBER_GET_OK, REC_FLAG_VERIFIED_MAC,
};
use fleet_starts::{
    chain_step, GuestReply, GuestReq, CHAIN_ZERO, DEFAULT_GUEST_KEY, GUEST_FRAME_LEN,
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
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc, Semaphore};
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

fn unix_us_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

fn unix_ms_now() -> f64 {
    unix_us_now() as f64 / 1000.0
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

/// Connect to Firecracker's host vsock UDS, send `CONNECT <port>\n`, verify `OK `, and
/// exchange one 64-byte [`GuestReq`] / [`GuestReply`], returning `(reply, t_ping, t_pong)`
/// where `t_ping` is recorded immediately before writing the 64-byte request frame.
pub async fn vsock_guest_rpc_timed(
    vsock_path: &Path,
    port: u32,
    req: GuestReq,
    timeout: Duration,
) -> Result<(GuestReply, Instant, Instant)> {
    tokio::time::timeout(timeout, async {
        let (mut reader, mut write_half) = vsock_connect(vsock_path, port).await?;
        let t_ping = Instant::now();
        let reply = vsock_exchange(&mut reader, &mut write_half, req).await?;
        let t_pong = Instant::now();
        Ok((reply, t_ping, t_pong))
    })
    .await
    .context("vsock guest RPC timed out")?
}

/// Connect to Firecracker's host vsock UDS, send `CONNECT <port>\n`, verify `OK `, and
/// exchange one 64-byte [`GuestReq`] / [`GuestReply`].
pub async fn vsock_guest_rpc(
    vsock_path: &Path,
    port: u32,
    req: GuestReq,
    timeout: Duration,
) -> Result<GuestReply> {
    let (reply, _, _) = vsock_guest_rpc_timed(vsock_path, port, req, timeout).await?;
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

#[derive(Debug, Clone, Copy)]
struct CompletedVm {
    t_start_us: u64,
    rec: VmRecord,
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

struct SharedEngine {
    mode: AtomicU8,
    scene_id: AtomicU16,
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
            active_teardowns: Mutex::new(BTreeMap::new()),
            tx,
            active_hosts,
        })
    }

    fn mark_keyframe_dirty(&self) {
        self.keyframe_dirty.store(true, Ordering::Release);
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

/// Launch one real clone VM via `fcvm snapshot run`, connect to its vsock port 5000,
/// send `PING(nonce)`, verify `PONG(HMAC)`, tear down, and return the measured `CompletedVm`.
async fn execute_real_vm_cycle(
    engine: &Arc<SharedEngine>,
    cfg: &WorkerConfig,
    store_idx: usize,
    target: TileTarget,
    vm_seq: u32,
    nonce: u64,
    armed: bool,
) -> (CompletedVm, Option<TeardownGuard>) {
    let store_slot = store_idx % cfg.stores.len();
    let host_idx = store_slot as u8;
    let (store_dir, sem) = &cfg.stores[store_slot];
    let Ok(_permit) = sem.clone().acquire_owned().await else {
        return (
            CompletedVm {
                t_start_us: unix_us_now(),
                rec: failed_record(target, vm_seq, host_idx, nonce),
            },
            None,
        );
    };
    let t0 = Instant::now();
    let t_start_us = unix_us_now();

    let color_rgb =
        ((u32::from(target.r)) << 16) | ((u32::from(target.g)) << 8) | u32::from(target.b);
    let req = GuestReq::ping(nonce, u64::from(vm_seq), color_rgb, target.glyph);

    // Non-KVM direct Unix socket path for deterministic local/CI end-to-end tests.
    if let Some(sim_sock) = &cfg.sim_unix_sock {
        let t_ready = Instant::now();
        let t_ping = Instant::now();
        let res = unix_guest_rpc(sim_sock, req, Duration::from_millis(cfg.lease_ms)).await;
        let t_pong = Instant::now();
        return match res {
            Ok(reply) if reply.op == REPLY_PONG && reply.verify_mac(&cfg.guest_key, nonce) => {
                let ready_us = t_ready.duration_since(t0).as_micros() as u64;
                let ping_wait_us = t_ping.duration_since(t_ready).as_micros() as u64;
                let pong_us = t_pong.duration_since(t_ping).as_micros() as u64;
                let pong_sec = (t_start_us + ready_us + ping_wait_us + pong_us) / 1_000_000;
                let guard = engine.begin_teardown(pong_sec);
                (
                    CompletedVm {
                        t_start_us,
                        rec: VmRecord {
                            tile: target.tile,
                            r: ((reply.color_rgb >> 16) & 0xff) as u8,
                            g: ((reply.color_rgb >> 8) & 0xff) as u8,
                            b: (reply.color_rgb & 0xff) as u8,
                            glyph: reply.glyph,
                            host_idx,
                            flags: REC_FLAG_VERIFIED_MAC
                                | if armed { REC_FLAG_BEAT_ARMED } else { 0 },
                            vm_seq,
                            gen: reply.gen.max(1),
                            t_start_du: 0,
                            d_ready_10us: (ready_us / 10).min(u16::MAX as u64) as u16,
                            d_ping_10us: (ping_wait_us / 10).min(u16::MAX as u64) as u16,
                            d_pong_us: pong_us.min(u16::MAX as u64) as u16,
                            d_gone_10us: 1,
                            mac_tag: reply.mac_tag(),
                            nonce_lo: nonce as u32,
                        },
                    },
                    Some(guard),
                )
            }
            _ => (
                CompletedVm {
                    t_start_us,
                    rec: failed_record(target, vm_seq, host_idx, nonce),
                },
                None,
            ),
        };
    }

    let Some(snapshot) = &cfg.snapshot else {
        return (
            CompletedVm {
                t_start_us,
                rec: failed_record(target, vm_seq, host_idx, nonce),
            },
            None,
        );
    };

    let Ok(vsock_tmp) = tempfile::tempdir() else {
        return (
            CompletedVm {
                t_start_us,
                rec: failed_record(target, vm_seq, host_idx, nonce),
            },
            None,
        );
    };
    let vsock_sock = vsock_tmp.path().join("vsock.sock");
    let vm_name = format!("starts-{vm_seq}");

    let mut child = match Command::new(&cfg.fcvm_bin)
        .args([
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
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            debug!(%e, "failed to spawn fcvm snapshot run");
            return (
                CompletedVm {
                    t_start_us,
                    rec: failed_record(target, vm_seq, host_idx, nonce),
                },
                None,
            );
        }
    };

    let lease_deadline = t0 + Duration::from_millis(cfg.lease_ms);

    // Wait for vsock.sock to appear and answer CONNECT 5000 + PING -> PONG.
    let mut verified_reply: Option<(GuestReply, Instant, Instant)> = None;
    while Instant::now() < lease_deadline {
        if vsock_sock.exists() {
            match vsock_guest_rpc_timed(
                &vsock_sock,
                GUEST_VSOCK_PORT,
                req,
                Duration::from_millis(250),
            )
            .await
            {
                Ok((reply, t_ping, t_pong))
                    if reply.op == REPLY_PONG && reply.verify_mac(&cfg.guest_key, nonce) =>
                {
                    verified_reply = Some((reply, t_ping, t_pong));
                    break;
                }
                Ok(_) => break,
                Err(_) => tokio::time::sleep(Duration::from_millis(2)).await,
            }
        } else {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    // Hold teardown guard across SIGTERM/SIGKILL so SecondSummary(pong_sec) never closes
    // before this verified record lands in the aggregator.
    let guard = verified_reply.as_ref().map(|(_, t_ping, t_pong)| {
        let ready_us = t_ping.duration_since(t0).as_micros() as u64;
        let pong_us = t_pong.duration_since(*t_ping).as_micros() as u64;
        let pong_sec = (t_start_us + (ready_us / 10) * 10 + pong_us) / 1_000_000;
        engine.begin_teardown(pong_sec)
    });

    // Teardown with host-enforced lease deadline: SIGTERM first, escalate to SIGKILL.
    if let Some(pid) = child.id() {
        // SAFETY: sending SIGTERM to the child process we own.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    let exit_wait = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
    if exit_wait.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    let t_gone = Instant::now();

    match verified_reply {
        Some((reply, t_ping, t_pong)) => {
            let ready_us = t_ping.duration_since(t0).as_micros() as u64;
            let pong_us = t_pong.duration_since(t_ping).as_micros() as u64;
            let gone_us = t_gone.duration_since(t_pong).as_micros() as u64;
            (
                CompletedVm {
                    t_start_us,
                    rec: VmRecord {
                        tile: target.tile,
                        r: ((reply.color_rgb >> 16) & 0xff) as u8,
                        g: ((reply.color_rgb >> 8) & 0xff) as u8,
                        b: (reply.color_rgb & 0xff) as u8,
                        glyph: reply.glyph,
                        host_idx,
                        flags: REC_FLAG_VERIFIED_MAC | if armed { REC_FLAG_BEAT_ARMED } else { 0 },
                        vm_seq,
                        gen: reply.gen.max(1),
                        t_start_du: 0,
                        d_ready_10us: (ready_us / 10).min(u16::MAX as u64) as u16,
                        d_ping_10us: 0,
                        d_pong_us: pong_us.min(u16::MAX as u64) as u16,
                        d_gone_10us: (gone_us / 10).min(u16::MAX as u64) as u16,
                        mac_tag: reply.mac_tag(),
                        nonce_lo: nonce as u32,
                    },
                },
                guard,
            )
        }
        None => (
            CompletedVm {
                t_start_us,
                rec: failed_record(target, vm_seq, host_idx, nonce),
            },
            None,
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
        d_ready_10us: 0,
        d_ping_10us: 0,
        d_pong_us: 0,
        d_gone_10us: 0,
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
}

impl SecBucket {
    fn new() -> Self {
        Self {
            verified: 0,
            failed: 0,
            digest: Digest64::new(),
            latencies: Vec::with_capacity(256),
            pong_rtts: Vec::with_capacity(256),
        }
    }

    fn into_summary(mut self, sec_unix: u64, active_hosts: u16, scene_id: u16) -> SecondSummary {
        let pct = |v: &mut Vec<u32>, q: f64| -> u32 {
            if v.is_empty() {
                return 0;
            }
            v.sort_unstable();
            let idx = ((v.len() as f64) * q).floor() as usize;
            v[idx.min(v.len() - 1)]
        };
        SecondSummary {
            sec_unix,
            verified_count: self.verified,
            failed_count: self.failed,
            p50_start_to_pong_us: pct(&mut self.latencies, 0.5),
            p99_start_to_pong_us: pct(&mut self.latencies, 0.99),
            p50_pong_rtt_us: pct(&mut self.pong_rtts, 0.5),
            beat_err_p50_us: 0,
            beat_err_p99_us: 0,
            digest_fnv64: self.digest.finish(),
            active_hosts,
            scene_id,
        }
    }
}

/// 20 Hz aggregator: drains completed verified `VmRecord`s into `FSTR` v1 `TICK` frames and
/// emits strictly-ordered 1 Hz `SECOND_SUMMARY` frames AFTER every tick carrying records for
/// that second, keyed by each record's exact `t_pong_us / 1_000_000`.
async fn run_aggregator(engine: Arc<SharedEngine>, mut rx: mpsc::Receiver<CompletedVm>) {
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut buckets: BTreeMap<u64, SecBucket> = BTreeMap::new();
    let mut last_emitted_sec: u64 = (unix_us_now() / 1_000_000).saturating_sub(2);
    // Keep a bucket open for 200 ms past the second boundary (and while any teardown guard
    // for that second is active) so records whose teardown straddles a second boundary land
    // in their true `t_pong_us` second before its summary is emitted.
    const SUMMARY_GRACE_US: u64 = 200_000;

    loop {
        tick.tick().await;
        let base_us = unix_us_now();
        let mut batch: Vec<VmRecord> = Vec::new();
        let mut rx_drained = true;
        while let Ok(done) = rx.try_recv() {
            let mut rec = done.rec;
            rec.t_start_du = (done.t_start_us as i64 - base_us as i64)
                .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            batch.push(rec);
            if batch.len() >= 256 {
                rx_drained = false;
                break;
            }
        }

        {
            let mut board = engine.board.lock().unwrap();
            let mut audit = engine.audit_by_sec.lock().unwrap();
            for rec in &batch {
                let start_to_pong_us = u64::from(rec.d_ready_10us) * 10
                    + u64::from(rec.d_ping_10us) * 10
                    + u64::from(rec.d_pong_us);
                let t_pong_us =
                    (base_us as i64 + i64::from(rec.t_start_du) + start_to_pong_us as i64).max(0)
                        as u64;
                let rec_sec = t_pong_us / 1_000_000;
                let bucket = buckets.entry(rec_sec).or_insert_with(SecBucket::new);
                if (rec.flags & REC_FLAG_VERIFIED_MAC) != 0 && (rec.flags & REC_FLAG_FAILED) == 0 {
                    bucket.verified += 1;
                    bucket.digest.update_record(rec);
                    bucket.latencies.push(start_to_pong_us as u32);
                    bucket.pong_rtts.push(u32::from(rec.d_pong_us));
                    if (rec.tile as usize) < BOARD_TILES {
                        let o = (rec.tile as usize) * 4;
                        board[o] = rec.r;
                        board[o + 1] = rec.g;
                        board[o + 2] = rec.b;
                        board[o + 3] = rec.glyph;
                    }
                    let audit_bucket = audit.entry(rec_sec).or_default();
                    audit_bucket.push(*rec);
                    while audit.len() > 15 {
                        if let Some(oldest) = audit.keys().next().copied() {
                            audit.remove(&oldest);
                        }
                    }
                } else {
                    bucket.failed += 1;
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
            // Emit summaries in strict ascending second order, stopping at any second still
            // held by an active teardown guard.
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
/// modes, and driving stateful `RESTORE -> GET -> SET -> SNAPSHOT --stop` lineages in Remember mode.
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
                queued_color: None,
            }))
        })
        .collect();

    loop {
        tick.tick().await;
        let mode = engine.current_mode();
        frac_accum += rate;
        let count = (frac_accum / 20).max(1);
        frac_accum %= 20;

        match mode {
            StartsMode::Ping => {
                for _ in 0..count {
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
                    let store_idx = store_rr;
                    store_rr = store_rr.wrapping_add(1);
                    let cfg_c = Arc::clone(&cfg);
                    let engine_c = Arc::clone(&engine);
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        let (done, guard) = execute_real_vm_cycle(
                            &engine_c, &cfg_c, store_idx, target, vm_seq, nonce, false,
                        )
                        .await;
                        let _ = tx_c.send(done).await;
                        drop(guard);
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
                        show_pending.push_back(t);
                    }
                }
                let dispatch = show_pending.len().min(count as usize);
                for _ in 0..dispatch {
                    let Some(target) = show_pending.pop_front() else {
                        break;
                    };
                    let vm_seq = engine.vm_seq.fetch_add(1, Ordering::Relaxed);
                    let nonce = engine.next_nonce();
                    let store_idx = store_rr;
                    store_rr = store_rr.wrapping_add(1);
                    let cfg_c = Arc::clone(&cfg);
                    let engine_c = Arc::clone(&engine);
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        let (done, guard) = execute_real_vm_cycle(
                            &engine_c, &cfg_c, store_idx, target, vm_seq, nonce, armed,
                        )
                        .await;
                        let _ = tx_c.send(done).await;
                        drop(guard);
                    });
                }
            }
            StartsMode::Remember => {
                let persist_disk = engine.ram_disk.load(Ordering::Relaxed);
                // Route any viewer-injected color directly to the targeted Remember lineage.
                {
                    let mut q = engine.injected_tiles.lock().unwrap();
                    while let Some(inj) = q.pop_front() {
                        let target_idx = (0..REMEMBER_COUNT)
                            .find(|&i| remember_tile_index(i) == inj.tile)
                            .unwrap_or(store_rr % REMEMBER_COUNT);
                        if let Ok(mut lin) = remember_lineages[target_idx].try_lock() {
                            lin.queued_color = Some((inj.r, inj.g, inj.b));
                        }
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
                        let (done, guard) = execute_remember_step(
                            &engine_c,
                            &cfg_c,
                            permit,
                            lin_guard,
                            vm_seq,
                            nonce_get,
                            nonce_set,
                            persist_disk,
                        )
                        .await;
                        let _ = tx_c.send(done).await;
                        drop(guard);
                    });
                }
            }
        }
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
    queued_color: Option<(u8, u8, u8)>,
}

/// Execute one serialized stateful `RESTORE -> GET(verify old state) -> SET(new color) ->
/// SNAPSHOT --stop` generation for a single Remember lineage.
#[allow(clippy::too_many_arguments)]
async fn execute_remember_step(
    engine: &Arc<SharedEngine>,
    cfg: &WorkerConfig,
    _permit: tokio::sync::OwnedSemaphorePermit,
    mut lin: tokio::sync::OwnedMutexGuard<RememberLineage>,
    vm_seq: u32,
    nonce_get: u64,
    nonce_set: u64,
    persist_disk: bool,
) -> (CompletedVm, Option<TeardownGuard>) {
    let t0 = Instant::now();
    let t_start_us = unix_us_now();
    let tile = lin.tile;
    let lin_idx = lin.idx;
    let next_gen = lin.gen + 1;
    let (next_r, next_g, next_b) = lin
        .queued_color
        .take()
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

    // Non-KVM direct Unix socket path for local/CI tests.
    if let Some(sim_sock) = &cfg.sim_unix_sock {
        let t_ping = Instant::now();
        let set_req = GuestReq::set(
            nonce_set,
            0,
            next_color_rgb,
            next_glyph,
            u64::from(vm_seq),
            persist_disk,
        );
        let set_res = unix_guest_rpc(sim_sock, set_req, Duration::from_millis(cfg.lease_ms)).await;
        let get_res = unix_guest_rpc(
            sim_sock,
            GuestReq::get(nonce_get, persist_disk),
            Duration::from_millis(cfg.lease_ms),
        )
        .await;
        let t_pong = Instant::now();
        return match (set_res, get_res) {
            (Ok(sr), Ok(gr))
                if sr.op == REPLY_STATE
                    && gr.op == REPLY_STATE
                    && gr.verify_mac(&cfg.guest_key, nonce_get) =>
            {
                let mut flags = REC_FLAG_VERIFIED_MAC | REC_FLAG_REMEMBER_GET_OK;
                let disk_ok = (gr.flags & REPLY_FLAG_DISK_VERIFIED) != 0;
                if disk_ok {
                    flags |= REC_FLAG_DISK_VERIFIED;
                }
                lin.gen = gr.gen;
                lin.r = next_r;
                lin.g = next_g;
                lin.b = next_b;
                lin.prev_pid = lin.last_pid;
                lin.last_pid = 10_000 + vm_seq;
                lin.chain = expected_next_chain;
                engine.upsert_lineage_and_broadcast(LineageSummary {
                    tile,
                    r: next_r,
                    g: next_g,
                    b: next_b,
                    phase: 2,
                    flags: 1 | if disk_ok { 2 } else { 0 },
                    gen: lin.gen,
                    last_pid: lin.last_pid,
                    prev_pid: lin.prev_pid,
                    snapshot_us: 10,
                    chain_prefix: gr.chain_prefix,
                });
                let ready_us = t_ping.duration_since(t0).as_micros() as u64;
                let pong_us = t_pong.duration_since(t_ping).as_micros() as u64;
                let pong_sec = (t_start_us + (ready_us / 10) * 10 + pong_us) / 1_000_000;
                let guard = engine.begin_teardown(pong_sec);
                (
                    CompletedVm {
                        t_start_us,
                        rec: VmRecord {
                            tile,
                            r: next_r,
                            g: next_g,
                            b: next_b,
                            glyph: next_glyph,
                            host_idx: (lin_idx % cfg.stores.len()) as u8,
                            flags,
                            vm_seq,
                            gen: gr.gen,
                            t_start_du: 0,
                            d_ready_10us: (ready_us / 10).min(u16::MAX as u64) as u16,
                            d_ping_10us: 0,
                            d_pong_us: pong_us.min(u16::MAX as u64) as u16,
                            d_gone_10us: 1,
                            mac_tag: gr.mac_tag(),
                            nonce_lo: nonce_get as u32,
                        },
                    },
                    Some(guard),
                )
            }
            _ => (
                CompletedVm {
                    t_start_us,
                    rec: failed_record(target, vm_seq, 0, nonce_get),
                },
                None,
            ),
        };
    }

    // Real Firecracker stateful loop: RESTORE -> GET(verify old) -> SET(new) -> SNAPSHOT --stop.
    let Ok(vsock_tmp) = tempfile::tempdir() else {
        return (
            CompletedVm {
                t_start_us,
                rec: failed_record(target, vm_seq, 0, nonce_get),
            },
            None,
        );
    };
    let vsock_sock = vsock_tmp.path().join("vsock.sock");
    let vm_name = format!("starts-lin-{lin_idx:02}-g{next_gen}-{vm_seq}");
    let lin_tag = format!("{}-lin-{lin_idx:02}", lin.base_tag);

    let mut child = match Command::new(&cfg.fcvm_bin)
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
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            warn!(%e, snapshot = %lin.snapshot_tag, "remember: failed to spawn fcvm snapshot run");
            return (
                CompletedVm {
                    t_start_us,
                    rec: failed_record(target, vm_seq, 0, nonce_get),
                },
                None,
            );
        }
    };
    let child_pid = child.id().unwrap_or(0);
    let lease_deadline = t0 + Duration::from_millis(cfg.lease_ms.max(10_000));

    let check_disk = lin.gen > 0 && lin.disk_persisted;
    let prev_color_rgb = ((u32::from(lin.r)) << 16) | ((u32::from(lin.g)) << 8) | u32::from(lin.b);
    let prev_chain_prefix: [u8; 8] = lin.chain[..8].try_into().unwrap();

    // 1. Poll vsock.sock and execute GET (verify old RAM + optional disk) then SET (advance gen).
    let mut rpc_result: Option<(GuestReply, GuestReply, Instant, Instant)> = None;
    while Instant::now() < lease_deadline {
        if vsock_sock.exists() {
            let attempt = tokio::time::timeout(Duration::from_millis(500), async {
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
                Ok(Ok((gr, sr, t_ping, t_set_done))) => {
                    rpc_result = Some((gr, sr, t_ping, t_set_done));
                    break;
                }
                Ok(Err(e)) => {
                    // Retry while guest vsock is still coming up after restore; abort on real state mismatch.
                    let msg = e.to_string();
                    if msg.contains("continuity mismatch") || msg.contains("verification failed") {
                        warn!(lin_idx, %msg, "remember state check failed");
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        } else {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    let Some((get_reply, set_reply, t_ping, t_set_done)) = rpc_result else {
        if child_pid != 0 {
            unsafe {
                libc::kill(child_pid as libc::pid_t, libc::SIGTERM);
            }
        }
        if tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        return (
            CompletedVm {
                t_start_us,
                rec: failed_record(target, vm_seq, 0, nonce_get),
            },
            None,
        );
    };

    let ready_us = t_ping.duration_since(t0).as_micros() as u64;
    let pong_us = t_set_done.duration_since(t_ping).as_micros() as u64;
    let pong_sec = (t_start_us + (ready_us / 10) * 10 + pong_us) / 1_000_000;
    let guard = engine.begin_teardown(pong_sec);

    // 2. Snapshot the mutated VM with `--stop --await-restore 15` so its updated RAM + disk
    // become the next generation's checkpoint and the VM exits cleanly.
    let mut snap_cmd = Command::new(&cfg.fcvm_bin);
    snap_cmd
        .args([
            "snapshot",
            "create",
            "--pid",
            &child_pid.to_string(),
            "--tag",
            &lin_tag,
            "--stop",
            "--await-restore",
            "15",
        ])
        .env("FCVM_DATA_DIR", &cfg.remember_store)
        .stdin(std::process::Stdio::null());
    if let Some(mem_dir) = &cfg.remember_memory_dir {
        snap_cmd.arg("--memory-dir").arg(mem_dir);
    }
    let snap_out = tokio::time::timeout(Duration::from_secs(30), snap_cmd.output()).await;
    let snap_ok = match snap_out {
        Ok(Ok(out)) if out.status.success() => true,
        Ok(Ok(out)) => {
            warn!(
                lin_idx,
                status = %out.status,
                stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                "remember: fcvm snapshot create --stop failed"
            );
            false
        }
        Ok(Err(e)) => {
            warn!(lin_idx, %e, "remember: failed to run fcvm snapshot create");
            false
        }
        Err(_) => {
            warn!(lin_idx, "remember: fcvm snapshot create timed out");
            false
        }
    };

    if !snap_ok && child_pid != 0 {
        unsafe {
            libc::kill(child_pid as libc::pid_t, libc::SIGTERM);
        }
    }
    if tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    let t_gone = Instant::now();
    let snap_us = t_gone.duration_since(t_set_done).as_micros() as u64;

    if !snap_ok {
        return (
            CompletedVm {
                t_start_us,
                rec: failed_record(target, vm_seq, 0, nonce_set),
            },
            Some(guard),
        );
    }

    // Advance lineage state only after RESTORE + GET + SET + SNAPSHOT --stop all succeeded.
    let disk_ok = (check_disk && (get_reply.flags & REPLY_FLAG_DISK_VERIFIED) != 0)
        || (!check_disk && persist_disk && (set_reply.flags & REPLY_FLAG_DISK_PERSISTED) != 0);
    lin.prev_pid = lin.last_pid;
    lin.last_pid = child_pid;
    lin.gen = next_gen;
    lin.r = next_r;
    lin.g = next_g;
    lin.b = next_b;
    lin.chain = expected_next_chain;
    lin.snapshot_tag = lin_tag;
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
        snapshot_us: snap_us.min(u32::MAX as u64) as u32,
        chain_prefix: set_reply.chain_prefix,
    });

    let mut flags = REC_FLAG_VERIFIED_MAC | REC_FLAG_REMEMBER_GET_OK;
    if disk_ok {
        flags |= REC_FLAG_DISK_VERIFIED;
    }
    (
        CompletedVm {
            t_start_us,
            rec: VmRecord {
                tile,
                r: next_r,
                g: next_g,
                b: next_b,
                glyph: next_glyph,
                host_idx: cfg.stores.len().saturating_sub(1) as u8,
                flags,
                vm_seq,
                gen: next_gen,
                t_start_du: 0,
                d_ready_10us: (ready_us / 10).min(u16::MAX as u64) as u16,
                d_ping_10us: 0,
                d_pong_us: pong_us.min(u16::MAX as u64) as u16,
                d_gone_10us: (snap_us / 10).min(u16::MAX as u64) as u16,
                mac_tag: set_reply.mac_tag(),
                nonce_lo: nonce_set as u32,
            },
        },
        Some(guard),
    )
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
                        engine.mark_keyframe_dirty();
                    }
                }
            }
            Some("scene") => {
                if let Some(id) = val.get("scene_id").and_then(|v| v.as_u64()) {
                    engine.scene_id.store(id as u16, Ordering::Relaxed);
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
    use fleet_starts::GuestState;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn real_guest_rpc_and_binary_stream_produce_verified_digest() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("guest.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        // Spawn an in-process GuestState server speaking the exact 64-byte binary protocol.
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
        let cfg = Arc::new(WorkerConfig {
            fcvm_bin: PathBuf::from("fcvm"),
            snapshot: None,
            stores: vec![(dir.path().to_path_buf(), Arc::new(Semaphore::new(8)))],
            remember_store: dir.path().to_path_buf(),
            remember_sem: Arc::new(Semaphore::new(4)),
            remember_memory_dir: None,
            sim_unix_sock: Some(sock),
            lease_ms: 2000,
            guest_key: DEFAULT_GUEST_KEY,
        });

        let (rec_tx, rec_rx) = mpsc::channel(256);
        let agg = tokio::spawn(run_aggregator(Arc::clone(&engine), rec_rx));
        let mut sub = engine.tx.subscribe();

        // Run 20 real guest-verified PING -> PONG cycles and feed into aggregator.
        for i in 0..20u16 {
            let (done, guard) = execute_real_vm_cycle(
                &engine,
                &cfg,
                0,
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
            drop(guard);
        }

        // Expect a decoded FSTR v1 TICK frame carrying verified records.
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

        // Wait until we are 80ms past a whole-second boundary (so aggregator has already ticked
        // in S+1), then feed a record whose t_pong_us belongs to S.950 (teardown crossed boundary).
        loop {
            let sub_us = unix_us_now() % 1_000_000;
            if (75_000..150_000).contains(&sub_us) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let now_us = unix_us_now();
        let prev_sec = (now_us / 1_000_000) - 1;
        // Put t_pong_us at prev_sec.950000s (50ms before the boundary).
        let target_pong_us = prev_sec * 1_000_000 + 950_000;
        let late_rec = CompletedVm {
            t_start_us: target_pong_us - 500,
            rec: VmRecord {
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
                d_ready_10us: 25,
                d_ping_10us: 0,
                d_pong_us: 250,
                d_gone_10us: 100,
                mac_tag: 0xdead_beef,
                nonce_lo: 0x1234_5678,
            },
        };
        rec_tx.send(late_rec).await.unwrap();

        // Collect frames for ~1.4s and verify every SecondSummary matches the client-side
        // FNV-64 bucket computed by `t_pong_us / 1_000_000`.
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
                        let start_to_pong = u64::from(r.d_ready_10us) * 10
                            + u64::from(r.d_ping_10us) * 10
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
                        assert_eq!(
                            s.verified_count, *cnt,
                            "count mismatch for sec {}: summary={}, client={}",
                            s.sec_unix, s.verified_count, *cnt
                        );
                        assert_eq!(
                            s.digest_fnv64,
                            d.finish(),
                            "digest mismatch for sec {}",
                            s.sec_unix
                        );
                        if s.sec_unix == prev_sec && *cnt == 1 {
                            saw_late_rec_in_summary = true;
                        }
                    } else if s.verified_count > 0 {
                        panic!(
                            "summary for sec {} reported {} records, but client saw 0 in that second (bucketed into wrong second!)",
                            s.sec_unix, s.verified_count
                        );
                    }
                }
                _ => {}
            }
        }
        assert!(
            saw_late_rec_in_summary,
            "expected prev_sec ({prev_sec}) summary to carry the late record"
        );
        agg.abort();
    }
}
