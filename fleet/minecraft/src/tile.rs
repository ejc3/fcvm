//! What a tile's parts share: the scene the agent set, the take-over, the bots' handles, the map
//! and the status the page is sent, and the times the agent reads from `/health`.

use crate::blocks::{self, Blocks, Changed};
use crate::drive::Drive;
use crate::map::{self, Grid, Region};
use crate::tps::Tps;
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use tokio::sync::broadcast;

pub fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct Cfg {
    /// Bots to run in this tile (`MCTILE_BOTS`).
    pub bots: usize,
    /// The Minecraft server's address the bots join.
    pub server: String,
    /// The map's side in blocks (`MCTILE_REGION`).
    pub region_side: u32,
    /// Bot names start with this.
    pub bot_prefix: String,
}

/// What the agent sets with `POST /scene`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Scene {
    pub tile: String,
    pub generation: u64,
    #[serde(skip)]
    pub admit_keys: Vec<[u8; 32]>,
    /// The viewer who holds the tile, and until when (unix ms).
    pub driver: Option<String>,
    pub driver_until: Option<u64>,
    pub set: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Player {
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw: f32,
    pub bot: bool,
    pub driven: bool,
}

/// The times `/health` reports, unix ms on the guest's clock.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Times {
    pub start: u64,
    pub server_listening: Option<u64>,
    /// The first bot's first chunk of the current session (its latest join).
    pub first_chunk: Option<u64>,
    pub bots_spawned: Option<u64>,
    pub map_ready: Option<u64>,
}

/// A message to the view sockets.
#[derive(Debug, Clone)]
pub enum Told {
    Every(Arc<str>),
    /// Columns that changed: `tops` with the ground under them, or with their blocks (`runs`) to
    /// a socket whose last map had blocks.
    Change {
        tops: Option<Arc<str>>,
        runs: Option<Arc<str>>,
    },
    /// The world again: `map` to every socket that asked for blocks, with them when `runs`, and
    /// `tops` to the others.
    Map {
        tops: Option<Arc<str>>,
        map: Arc<str>,
        runs: bool,
    },
}

impl Told {
    /// What a socket is sent. `asked`: for blocks; `holds`: its last map had them.
    pub fn to(&self, asked: bool, holds: &mut bool) -> Option<&Arc<str>> {
        match self {
            Told::Every(text) => Some(text),
            Told::Change { runs, .. } if *holds => runs.as_ref(),
            Told::Map { map, runs, .. } if asked => {
                *holds = *runs;
                Some(map)
            }
            Told::Change { tops, .. } | Told::Map { tops, .. } => tops.as_ref(),
        }
    }
}

fn json(v: &serde_json::Value) -> Arc<str> {
    Arc::from(v.to_string())
}

/// The `map` message with every column's blocks, and whether it has them: a world too large to
/// send as runs goes out as an older page has it.
fn whole(
    g: &Grid,
    world: &azalea::world::World,
    blocks: &mut Blocks,
    seq: u64,
) -> (serde_json::Value, bool) {
    let known = |i: usize| blocks::known(g.cells[i], g.ground[i]);
    match blocks.whole(world, g.region, |i| g.top(i), known) {
        Some(runs) => (g.blocks_message(seq, &runs), true),
        None => (g.map_message(seq), false),
    }
}

pub struct Tile {
    pub cfg: Cfg,
    pub started: Instant,
    pub scene: RwLock<Scene>,
    pub drive: Mutex<Drive>,
    /// The bots' clients, by bot number; `None` until it joined.
    pub bots: Mutex<Vec<Option<azalea::Client>>>,
    pub region: RwLock<Option<Region>>,
    pub grid: RwLock<Option<Grid>>,
    /// The world the map was last read from.
    pub world: RwLock<Option<Arc<RwLock<azalea::world::World>>>>,
    /// The columns' blocks, while a socket that asked for them is open. Taken last, after `world`
    /// and `grid`.
    pub blocks: Mutex<Blocks>,
    pub players: RwLock<Vec<Player>>,
    pub tps: Mutex<Tps>,
    pub times: Mutex<Times>,
    /// How many times the first bot joined: a restored tile's bots join again.
    pub sessions: AtomicU64,
    /// Chunks the first bot has received in its current session.
    pub chunks: AtomicU64,
    pub viewers: AtomicU64,
    /// The view messages every socket is sent (deltas and status), as JSON text.
    pub tx: broadcast::Sender<Told>,
    pub map_seq: AtomicU64,
    /// The last drive whose effect a status message showed: (seq, unix ms).
    pub drive_seen: Mutex<Option<(u64, u64)>>,
    pub error: Mutex<Option<String>>,
    /// The most common top blocks in the map, for `/health`.
    pub top_blocks: Mutex<Vec<(&'static str, u32)>>,
}

impl Tile {
    pub fn new(cfg: Cfg) -> Arc<Tile> {
        let (tx, _) = broadcast::channel(256);
        Arc::new(Tile {
            bots: Mutex::new(vec![None; cfg.bots]),
            cfg,
            started: Instant::now(),
            scene: RwLock::new(Scene {
                tile: "mc".into(),
                ..Default::default()
            }),
            drive: Mutex::new(Drive::default()),
            region: RwLock::new(None),
            grid: RwLock::new(None),
            world: RwLock::new(None),
            blocks: Mutex::new(Blocks::default()),
            players: RwLock::new(Vec::new()),
            tps: Mutex::new(Tps::default()),
            times: Mutex::new(Times {
                start: unix_ms(),
                ..Default::default()
            }),
            sessions: AtomicU64::new(0),
            chunks: AtomicU64::new(0),
            viewers: AtomicU64::new(0),
            tx,
            map_seq: AtomicU64::new(0),
            drive_seen: Mutex::new(None),
            error: Mutex::new(None),
            top_blocks: Mutex::new(Vec::new()),
        })
    }

    pub fn mono_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// `v` to every view socket.
    pub fn send(&self, v: &serde_json::Value) {
        let _ = self.tx.send(Told::Every(json(v)));
    }

    /// The columns that changed, to every view socket: their top blocks and the ground, or
    /// `blocks`, when anyone holds them.
    pub fn send_change(
        &self,
        cells: &[[u32; 3]],
        ground: &[[u32; 3]],
        blocks: Option<&Changed>,
        seq: u64,
    ) {
        let tops = map::delta_message(cells, ground, seq).as_ref().map(json);
        let runs = blocks.and_then(|b| map::blocks_delta(cells, b, seq));
        let runs = runs.as_ref().map(json);
        if tops.is_some() || runs.is_some() {
            let _ = self.tx.send(Told::Change { tops, runs });
        }
    }

    /// The whole of `g` to the sockets that asked for blocks, and `tops` to the others.
    pub fn send_map(
        &self,
        tops: Option<&serde_json::Value>,
        g: &Grid,
        world: &azalea::world::World,
        blocks: &mut Blocks,
        seq: u64,
    ) {
        let (map, runs) = whole(g, world, blocks, seq);
        let _ = self.tx.send(Told::Map {
            tops: tops.map(json),
            map: json(&map),
            runs,
        });
    }

    /// The `map` message of the world as it is, with every column's blocks when `blocks`, and
    /// whether it has them; `None` before the first map.
    pub fn map_message(&self, blocks: bool) -> Option<(serde_json::Value, bool)> {
        let world = self.world.read().clone().filter(|_| blocks);
        let world = world.as_ref().map(|w| w.read());
        let grid = self.grid.read();
        let g = grid.as_ref()?;
        let seq = self.map_seq.load(Ordering::Relaxed);
        Some(match world {
            Some(w) => whole(g, &w, &mut self.blocks.lock(), seq),
            None => (g.map_message(seq), false),
        })
    }

    /// Ready once the server listens, every bot has spawned and the map holds every column.
    pub fn ready(&self) -> bool {
        let t = self.times.lock();
        t.server_listening.is_some()
            && t.map_ready.is_some()
            && (self.cfg.bots == 0 || t.bots_spawned.is_some())
    }

    pub fn health(&self) -> serde_json::Value {
        let scene = self.scene.read().clone();
        let online = self
            .bots
            .lock()
            .iter()
            .filter(|b| b.as_ref().is_some_and(|c| c.logged_in()))
            .count();
        let grid = self.grid.read();
        serde_json::json!({
            "ready": self.ready(),
            "tile": scene.tile,
            "generation": scene.generation,
            "scene": scene.set,
            "tps": self.tps.lock().tps(),
            // A rate whose last game time is old says nothing about the server now.
            "tps_age_ms": self.tps.lock().age(self.mono_ms()),
            "bots": {"wanted": self.cfg.bots, "online": online},
            "players": self.players.read().len(),
            "sessions": self.sessions.load(Ordering::Relaxed),
            "chunks": self.chunks.load(Ordering::Relaxed),
            "map": grid.as_ref().map(|g| serde_json::json!({"known": g.known, "cells": g.cells.len()})),
            "viewers": self.viewers.load(Ordering::Relaxed),
            "times_unix_ms": self.times.lock().clone(),
            "error": self.error.lock().clone(),
            "top_blocks": self.top_blocks.lock().clone(),
        })
    }
}
