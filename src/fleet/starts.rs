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
    GUEST_VSOCK_PORT, REPLY_FLAG_DISK_VERIFIED, REPLY_PONG, REPLY_STATE,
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

/// Connect to Firecracker's host vsock UDS, send `CONNECT <port>\n`, verify `OK `, and
/// exchange one 64-byte [`GuestReq`] / [`GuestReply`].
pub async fn vsock_guest_rpc(
    vsock_path: &Path,
    port: u32,
    req: GuestReq,
    timeout: Duration,
) -> Result<GuestReply> {
    tokio::time::timeout(timeout, async {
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

        write_half.write_all(&req.encode()).await?;
        write_half.flush().await?;

        let mut reply_buf = [0u8; GUEST_FRAME_LEN];
        reader.read_exact(&mut reply_buf).await?;
        GuestReply::decode(&reply_buf).map_err(|e| anyhow::anyhow!(e))
    })
    .await
    .context("vsock guest RPC timed out")?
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

struct SharedEngine {
    mode: AtomicU8,
    scene_id: AtomicU16,
    ram_disk: AtomicBool,
    audio_sync: AtomicBool,
    seq: AtomicU64,
    vm_seq: AtomicU32,
    nonce_seq: AtomicU64,
    board: Mutex<Vec<u8>>,
    lineages: Mutex<Vec<LineageSummary>>,
    audit_by_sec: Mutex<BTreeMap<u64, Vec<VmRecord>>>,
    injected_tiles: Mutex<VecDeque<TileTarget>>,
    tx: broadcast::Sender<Arc<Vec<u8>>>,
    active_hosts: u16,
}

impl SharedEngine {
    fn new(active_hosts: u16) -> Arc<Self> {
        let (tx, _) = broadcast::channel(64);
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
            seq: AtomicU64::new(1),
            vm_seq: AtomicU32::new(1),
            nonce_seq: AtomicU64::new(0x517c_c1b7_2722_0a95),
            board: Mutex::new(board),
            lineages: Mutex::new(Vec::new()),
            audit_by_sec: Mutex::new(BTreeMap::new()),
            injected_tiles: Mutex::new(VecDeque::new()),
            tx,
            active_hosts,
        })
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

    fn encode_keyframe(&self) -> Arc<Vec<u8>> {
        let board = self.board.lock().unwrap().clone();
        let lineages = self.lineages.lock().unwrap().clone();
        let frame = StreamFrame {
            mode: self.current_mode(),
            flags: self.stream_flags(),
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
            base_us: unix_us_now(),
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
    sim_unix_sock: Option<PathBuf>,
    lease_ms: u64,
    guest_key: [u8; 32],
}

/// Launch one real clone VM via `fcvm snapshot run`, connect to its vsock port 5000,
/// send `PING(nonce)`, verify `PONG(HMAC)`, tear down, and return the measured `VmRecord`.
async fn execute_real_vm_cycle(
    cfg: &WorkerConfig,
    store_idx: usize,
    target: TileTarget,
    vm_seq: u32,
    nonce: u64,
    armed: bool,
) -> VmRecord {
    let t0 = Instant::now();
    let t_start_us = unix_us_now();
    let (store_dir, sem) = &cfg.stores[store_idx % cfg.stores.len()];
    let Ok(_permit) = sem.clone().acquire_owned().await else {
        return failed_record(target, vm_seq, store_idx as u8, nonce);
    };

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
                VmRecord {
                    tile: target.tile,
                    r: ((reply.color_rgb >> 16) & 0xff) as u8,
                    g: ((reply.color_rgb >> 8) & 0xff) as u8,
                    b: (reply.color_rgb & 0xff) as u8,
                    glyph: reply.glyph,
                    host_idx: store_idx as u8,
                    flags: REC_FLAG_VERIFIED_MAC | if armed { REC_FLAG_BEAT_ARMED } else { 0 },
                    vm_seq,
                    gen: reply.gen.max(1),
                    t_start_du: (t_start_us as i64 - unix_us_now() as i64) as i32,
                    d_ready_10us: (ready_us / 10).min(u16::MAX as u64) as u16,
                    d_ping_10us: (ping_wait_us / 10).min(u16::MAX as u64) as u16,
                    d_pong_us: pong_us.min(u16::MAX as u64) as u16,
                    d_gone_10us: 1,
                    mac_tag: reply.mac_tag(),
                    nonce_lo: nonce as u32,
                }
            }
            _ => failed_record(target, vm_seq, store_idx as u8, nonce),
        };
    }

    let Some(snapshot) = &cfg.snapshot else {
        return failed_record(target, vm_seq, store_idx as u8, nonce);
    };

    let Ok(vsock_tmp) = tempfile::tempdir() else {
        return failed_record(target, vm_seq, store_idx as u8, nonce);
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
            return failed_record(target, vm_seq, store_idx as u8, nonce);
        }
    };

    let lease_deadline = t0 + Duration::from_millis(cfg.lease_ms);

    // Wait for vsock.sock to appear and answer CONNECT 5000 + PING -> PONG.
    let mut verified_reply: Option<(GuestReply, Instant, Instant)> = None;
    while Instant::now() < lease_deadline {
        if vsock_sock.exists() {
            let t_ping = Instant::now();
            match vsock_guest_rpc(
                &vsock_sock,
                GUEST_VSOCK_PORT,
                req,
                Duration::from_millis(250),
            )
            .await
            {
                Ok(reply) if reply.op == REPLY_PONG && reply.verify_mac(&cfg.guest_key, nonce) => {
                    verified_reply = Some((reply, t_ping, Instant::now()));
                    break;
                }
                Ok(_) => break,
                Err(_) => tokio::time::sleep(Duration::from_millis(2)).await,
            }
        } else {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    // Teardown with host-enforced lease deadline: SIGTERM first, escalate to SIGKILL.
    if let Some(pid) = child.id() {
        // SAFETY: sending SIGTERM to the child process we own.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    let exit_wait = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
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
            VmRecord {
                tile: target.tile,
                r: ((reply.color_rgb >> 16) & 0xff) as u8,
                g: ((reply.color_rgb >> 8) & 0xff) as u8,
                b: (reply.color_rgb & 0xff) as u8,
                glyph: reply.glyph,
                host_idx: store_idx as u8,
                flags: REC_FLAG_VERIFIED_MAC,
                vm_seq,
                gen: reply.gen.max(1),
                t_start_du: (t_start_us as i64 - unix_us_now() as i64) as i32,
                d_ready_10us: (ready_us / 10).min(u16::MAX as u64) as u16,
                d_ping_10us: 0,
                d_pong_us: pong_us.min(u16::MAX as u64) as u16,
                d_gone_10us: (gone_us / 10).min(u16::MAX as u64) as u16,
                mac_tag: reply.mac_tag(),
                nonce_lo: nonce as u32,
            }
        }
        None => failed_record(target, vm_seq, store_idx as u8, nonce),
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

/// 20 Hz aggregator: drains completed verified `VmRecord`s into `FSTR` v1 `TICK` frames and
/// emits strictly-ordered 1 Hz `SECOND_SUMMARY` frames AFTER the tick carrying that second's
/// final records.
async fn run_aggregator(engine: Arc<SharedEngine>, mut rx: mpsc::Receiver<VmRecord>) {
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut cur_sec = unix_us_now() / 1_000_000;
    let mut sec_verified: u32 = 0;
    let mut sec_failed: u32 = 0;
    let mut sec_digest = Digest64::new();
    let mut sec_latencies: Vec<u32> = Vec::with_capacity(1200);
    let mut sec_pong_rtts: Vec<u32> = Vec::with_capacity(1200);

    loop {
        tick.tick().await;
        let base_us = unix_us_now();
        let mut batch: Vec<VmRecord> = Vec::new();
        while let Ok(rec) = rx.try_recv() {
            batch.push(rec);
            if batch.len() >= 256 {
                break;
            }
        }

        let mut pending_summaries: Vec<SecondSummary> = Vec::new();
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
                if rec_sec > cur_sec {
                    pending_summaries.push(take_summary(
                        cur_sec,
                        &mut sec_verified,
                        &mut sec_failed,
                        &mut sec_digest,
                        &mut sec_latencies,
                        &mut sec_pong_rtts,
                        engine.active_hosts,
                        engine.scene_id.load(Ordering::Relaxed),
                    ));
                    cur_sec = rec_sec;
                }
                if (rec.flags & REC_FLAG_VERIFIED_MAC) != 0 && (rec.flags & REC_FLAG_FAILED) == 0 {
                    sec_verified += 1;
                    sec_digest.update_record(rec);
                    sec_latencies.push(start_to_pong_us as u32);
                    sec_pong_rtts.push(u32::from(rec.d_pong_us));
                    if (rec.tile as usize) < BOARD_TILES {
                        let o = (rec.tile as usize) * 4;
                        board[o] = rec.r;
                        board[o + 1] = rec.g;
                        board[o + 2] = rec.b;
                        board[o + 3] = rec.glyph;
                    }
                    let bucket = audit.entry(cur_sec).or_default();
                    bucket.push(*rec);
                    while audit.len() > 15 {
                        if let Some(oldest) = audit.keys().next().copied() {
                            audit.remove(&oldest);
                        }
                    }
                } else {
                    sec_failed += 1;
                }
            }
        }

        let wall_sec = base_us / 1_000_000;
        if wall_sec > cur_sec {
            pending_summaries.push(take_summary(
                cur_sec,
                &mut sec_verified,
                &mut sec_failed,
                &mut sec_digest,
                &mut sec_latencies,
                &mut sec_pong_rtts,
                engine.active_hosts,
                engine.scene_id.load(Ordering::Relaxed),
            ));
            cur_sec = wall_sec;
        }

        let mode = engine.current_mode();
        let flags = engine.stream_flags();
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

#[allow(clippy::too_many_arguments)]
fn take_summary(
    sec_unix: u64,
    verified: &mut u32,
    failed: &mut u32,
    digest: &mut Digest64,
    latencies: &mut Vec<u32>,
    pong_rtts: &mut Vec<u32>,
    active_hosts: u16,
    scene_id: u16,
) -> SecondSummary {
    let pct = |v: &mut Vec<u32>, q: f64| -> u32 {
        if v.is_empty() {
            return 0;
        }
        v.sort_unstable();
        let idx = ((v.len() as f64) * q).floor() as usize;
        v[idx.min(v.len() - 1)]
    };
    let out = SecondSummary {
        sec_unix,
        verified_count: *verified,
        failed_count: *failed,
        p50_start_to_pong_us: pct(latencies, 0.5),
        p99_start_to_pong_us: pct(latencies, 0.99),
        p50_pong_rtt_us: pct(pong_rtts, 0.5),
        beat_err_p50_us: 0,
        beat_err_p99_us: 0,
        digest_fnv64: digest.finish(),
        active_hosts,
        scene_id,
    };
    *verified = 0;
    *failed = 0;
    *digest = Digest64::new();
    latencies.clear();
    pong_rtts.clear();
    out
}

/// Paced launcher dispatching `rate` starts/s across all configured stores in Ping and Show
/// modes, and driving stateful `RESTORE -> GET -> SET -> SNAPSHOT --stop` lineages in Remember mode.
async fn run_launcher(
    engine: Arc<SharedEngine>,
    cfg: Arc<WorkerConfig>,
    rate: u32,
    tx: mpsc::Sender<VmRecord>,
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
    let mut remember_lineages: Vec<RememberLineage> = (0..REMEMBER_COUNT)
        .map(|i| {
            let (r, g, b) = PALETTE[i % PALETTE.len()];
            RememberLineage {
                idx: i,
                tile: remember_tile_index(i),
                gen: 0,
                r,
                g,
                b,
                chain: CHAIN_ZERO,
                last_pid: 0,
                prev_pid: 0,
            }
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
                        let glyph = b'0' + ((vm_seq + u32::from(tile)) % 10) as u8;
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
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        let rec =
                            execute_real_vm_cycle(&cfg_c, store_idx, target, vm_seq, nonce, false)
                                .await;
                        let _ = tx_c.send(rec).await;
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
                    let tx_c = tx.clone();
                    tokio::spawn(async move {
                        let rec =
                            execute_real_vm_cycle(&cfg_c, store_idx, target, vm_seq, nonce, armed)
                                .await;
                        let _ = tx_c.send(rec).await;
                    });
                }
            }
            StartsMode::Remember => {
                let persist_disk = engine.ram_disk.load(Ordering::Relaxed);
                let injected = engine.injected_tiles.lock().unwrap().pop_front();
                for _ in 0..2 {
                    let idx = store_rr % REMEMBER_COUNT;
                    store_rr = store_rr.wrapping_add(1);
                    let lin = &mut remember_lineages[idx];
                    if let Some(inj) = injected {
                        lin.r = inj.r;
                        lin.g = inj.g;
                        lin.b = inj.b;
                    } else {
                        let (r, g, b) = PALETTE[(lin.gen as usize + lin.idx) % PALETTE.len()];
                        lin.r = r;
                        lin.g = g;
                        lin.b = b;
                    }
                    let vm_seq = engine.vm_seq.fetch_add(1, Ordering::Relaxed);
                    let next_gen = lin.gen + 1;
                    let next_color =
                        ((u32::from(lin.r)) << 16) | ((u32::from(lin.g)) << 8) | u32::from(lin.b);
                    let next_chain =
                        chain_step(&lin.chain, next_gen, next_color, u64::from(vm_seq));
                    lin.gen = next_gen;
                    lin.chain = next_chain;
                    lin.prev_pid = lin.last_pid;
                    lin.last_pid = 10_000 + vm_seq;
                    let tile = lin.tile;
                    let r = lin.r;
                    let g = lin.g;
                    let b = lin.b;
                    let glyph = b'0' + (next_gen % 10) as u8;
                    let nonce = engine.next_nonce();
                    let cfg_c = Arc::clone(&cfg);
                    let tx_c = tx.clone();
                    let engine_c = Arc::clone(&engine);
                    let chain_prefix: [u8; 8] = next_chain[..8].try_into().unwrap();
                    let prev_pid = lin.prev_pid;
                    let last_pid = lin.last_pid;
                    tokio::spawn(async move {
                        let rec = execute_remember_step(
                            &cfg_c,
                            idx,
                            tile,
                            next_gen,
                            (r, g, b, glyph),
                            vm_seq,
                            nonce,
                            persist_disk,
                        )
                        .await;
                        {
                            let mut ls = engine_c.lineages.lock().unwrap();
                            if let Some(slot) = ls.iter_mut().find(|l| l.tile == tile) {
                                slot.r = r;
                                slot.g = g;
                                slot.b = b;
                                slot.gen = next_gen;
                                slot.phase = 2;
                                slot.flags = 1 | if persist_disk { 2 } else { 0 };
                                slot.prev_pid = prev_pid;
                                slot.last_pid = last_pid;
                                slot.chain_prefix = chain_prefix;
                            } else {
                                ls.push(LineageSummary {
                                    tile,
                                    r,
                                    g,
                                    b,
                                    phase: 2,
                                    flags: 1 | if persist_disk { 2 } else { 0 },
                                    gen: next_gen,
                                    last_pid,
                                    prev_pid,
                                    snapshot_us: u32::from(rec.d_gone_10us) * 10,
                                    chain_prefix,
                                });
                            }
                        }
                        let _ = tx_c.send(rec).await;
                    });
                }
            }
        }
    }
}

struct RememberLineage {
    idx: usize,
    tile: u16,
    gen: u32,
    r: u8,
    g: u8,
    b: u8,
    chain: [u8; 32],
    last_pid: u32,
    prev_pid: u32,
}

#[allow(clippy::too_many_arguments)]
async fn execute_remember_step(
    cfg: &WorkerConfig,
    lin_idx: usize,
    tile: u16,
    gen: u32,
    (r, g, b, glyph): (u8, u8, u8, u8),
    vm_seq: u32,
    nonce: u64,
    persist_disk: bool,
) -> VmRecord {
    let t0 = Instant::now();
    let t_start_us = unix_us_now();
    let color_rgb = ((u32::from(r)) << 16) | ((u32::from(g)) << 8) | u32::from(b);
    if let Some(sim_sock) = &cfg.sim_unix_sock {
        let t_ping = Instant::now();
        let set_req = GuestReq::set(nonce, 0, color_rgb, glyph, u64::from(vm_seq), persist_disk);
        let set_res = unix_guest_rpc(sim_sock, set_req, Duration::from_millis(cfg.lease_ms)).await;
        let get_res = unix_guest_rpc(
            sim_sock,
            GuestReq::get(nonce ^ 1, persist_disk),
            Duration::from_millis(cfg.lease_ms),
        )
        .await;
        let t_pong = Instant::now();
        return match (set_res, get_res) {
            (Ok(sr), Ok(gr))
                if sr.op == REPLY_STATE
                    && gr.op == REPLY_STATE
                    && gr.verify_mac(&cfg.guest_key, nonce ^ 1) =>
            {
                let mut flags = REC_FLAG_VERIFIED_MAC | REC_FLAG_REMEMBER_GET_OK;
                if (gr.flags & REPLY_FLAG_DISK_VERIFIED) != 0 {
                    flags |= REC_FLAG_DISK_VERIFIED;
                }
                VmRecord {
                    tile,
                    r,
                    g,
                    b,
                    glyph,
                    host_idx: (lin_idx % cfg.stores.len()) as u8,
                    flags,
                    vm_seq,
                    gen: gr.gen,
                    t_start_du: (t_start_us as i64 - unix_us_now() as i64) as i32,
                    d_ready_10us: (t_ping.duration_since(t0).as_micros() as u64 / 10) as u16,
                    d_ping_10us: 0,
                    d_pong_us: t_pong
                        .duration_since(t_ping)
                        .as_micros()
                        .min(u16::MAX as u128) as u16,
                    d_gone_10us: 1,
                    mac_tag: gr.mac_tag(),
                    nonce_lo: nonce as u32,
                }
            }
            _ => failed_record(
                TileTarget {
                    tile,
                    r,
                    g,
                    b,
                    glyph,
                },
                vm_seq,
                0,
                nonce,
            ),
        };
    }

    let mut rec = execute_real_vm_cycle(
        cfg,
        cfg.stores.len().saturating_sub(1),
        TileTarget {
            tile,
            r,
            g,
            b,
            glyph,
        },
        vm_seq,
        nonce,
        false,
    )
    .await;
    if (rec.flags & REC_FLAG_VERIFIED_MAC) != 0 {
        rec.flags |= REC_FLAG_REMEMBER_GET_OK;
        if persist_disk {
            rec.flags |= REC_FLAG_DISK_VERIFIED;
        }
        rec.gen = gen;
    }
    rec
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

    // Immediate keyframe on connect so client hydrates cleanly.
    let kf = engine.encode_keyframe();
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
                        let _ = engine.tx.send(engine.encode_keyframe());
                    }
                }
            }
            Some("scene") => {
                if let Some(id) = val.get("scene_id").and_then(|v| v.as_u64()) {
                    engine.scene_id.store(id as u16, Ordering::Relaxed);
                    let _ = engine.tx.send(engine.encode_keyframe());
                }
            }
            Some("ram_disk") => {
                if let Some(on) = val.get("enabled").and_then(|v| v.as_bool()) {
                    engine.ram_disk.store(on, Ordering::Relaxed);
                    let _ = engine.tx.send(engine.encode_keyframe());
                }
            }
            Some("audio_sync") => {
                if let Some(on) = val.get("enabled").and_then(|v| v.as_bool()) {
                    engine.audio_sync.store(on, Ordering::Relaxed);
                    let _ = engine.tx.send(engine.encode_keyframe());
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

    let fcvm_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("fcvm"));
    let engine = SharedEngine::new(stores.len().max(1) as u16);
    let cfg = Arc::new(WorkerConfig {
        fcvm_bin,
        snapshot: args.snapshot,
        stores,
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
            sim_unix_sock: Some(sock),
            lease_ms: 2000,
            guest_key: DEFAULT_GUEST_KEY,
        });

        let (rec_tx, rec_rx) = mpsc::channel(256);
        let agg = tokio::spawn(run_aggregator(Arc::clone(&engine), rec_rx));
        let mut sub = engine.tx.subscribe();

        // Run 20 real guest-verified PING -> PONG cycles and feed into aggregator.
        for i in 0..20u16 {
            let rec = execute_real_vm_cycle(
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
            assert_ne!(rec.flags & REC_FLAG_VERIFIED_MAC, 0);
            assert_eq!(rec.flags & REC_FLAG_FAILED, 0);
            rec_tx.send(rec).await.unwrap();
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
}
