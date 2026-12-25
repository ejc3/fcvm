//! The tile's bots (azalea): they join the server, walk about the dry land of the map's region
//! (`plan`) and build a village on it, each build with a little wool of its bot's colour
//! (`village`), and the first of them is the one a viewer drives when they take the tile over.
//! Their shared view of the world is what the map is read from.

use crate::blocks;
use crate::builder::{Builder, Doing, Eyes, Plans, Step, WALK_MS, walk_over};
use crate::drive::{self, Action, Aim, Key, Outcome, Watch};
use crate::map::{self, Cell, Grid, Region};
use crate::palette;
use crate::plan::{self, Off};
use crate::tile::{Player, Tile, unix_ms};
use crate::village::{self, Block, Face, Op, Rect, Work};
use azalea::block::BlockState;
use azalea::core::direction::Direction;
use azalea::inventory::ItemStack;
use azalea::pathfinder::goals::XZGoal;
use azalea::pathfinder::{PathfinderClientExt, PathfinderOpts};
use azalea::prelude::*;
use azalea::protocol::address::ResolvedAddr;
use azalea::protocol::packets::game::s_interact::InteractionHand;
use azalea::protocol::packets::game::s_use_item_on::{BlockHit, ServerboundUseItemOn};
use azalea::protocol::packets::game::{ClientboundGamePacket, ServerboundSetCreativeModeSlot};
use azalea::registry::builtin::ItemKind;
use azalea::swarm::prelude::*;
use azalea::{BlockPos, WalkDirection};
use rand::{Rng, SeedableRng};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// The wool each bot's builds are marked with, by bot number.
pub const COLORS: [&str; 8] = [
    "red", "blue", "yellow", "lime", "magenta", "orange", "cyan", "purple",
];

#[derive(Clone, Component, Default)]
pub struct BotState {
    tile: Option<Arc<Tile>>,
    n: usize,
}

pub fn name(tile: &Tile, n: usize) -> String {
    format!("{}{}", tile.cfg.bot_prefix, n + 1)
}

/// Join every bot; returns when the swarm stops.
pub async fn run(tile: Arc<Tile>) {
    if tile.cfg.bots == 0 {
        // Nothing to join; the tile still serves its health (the density bench's servers).
        std::future::pending::<()>().await;
    }
    let mut b = SwarmBuilder::new().set_handler(handle);
    for n in 0..tile.cfg.bots {
        b = b.add_account_with_state(
            Account::offline(&name(&tile, n)),
            BotState {
                tile: Some(tile.clone()),
                n,
            },
        );
    }
    let b = b
        .join_delay(Duration::from_millis(100))
        .reconnect_after(Duration::from_millis(100));
    let server = tile.cfg.server.as_str();
    match known(server) {
        Some(addr) => b.start(&addr).await,
        None => b.start(server).await,
    };
}

/// The address to join when `server` is an IP and a port, which needs no DNS.
///
/// Azalea asks DNS for the SRV record of any server on port 25565, one given as an IP too, before
/// it reads the IP. With a DNS server that never answers, the bots joined 30 s after the server
/// listened (76 s in one VM); with the address resolved here they join in 0.1 s.
fn known(server: &str) -> Option<ResolvedAddr> {
    let socket: SocketAddr = server.parse().ok()?;
    Some(ResolvedAddr {
        server: socket.into(),
        socket,
    })
}

async fn handle(bot: Client, event: Event, state: BotState) -> anyhow::Result<()> {
    let Some(tile) = state.tile else {
        return Ok(());
    };
    match event {
        Event::Init => {
            tile.bots.lock()[state.n] = Some(bot.clone());
        }
        // Every join, the first and each one after a restore retired the connection.
        Event::Login => {
            tile.bots.lock()[state.n] = Some(bot.clone());
            if state.n == 0 {
                tile.sessions.fetch_add(1, Ordering::Relaxed);
                tile.chunks.store(0, Ordering::Relaxed);
                tile.times.lock().first_chunk = None;
                tile.tps.lock().clear();
            }
        }
        Event::Spawn => give_wool(&bot, state.n),
        Event::Packet(p) if state.n == 0 => match &*p {
            ClientboundGamePacket::SetTime(t) => {
                tile.tps.lock().sample(tile.mono_ms(), t.game_time)
            }
            ClientboundGamePacket::LevelChunkWithLight(_)
                if tile.chunks.fetch_add(1, Ordering::Relaxed) == 0 =>
            {
                tile.times.lock().first_chunk = Some(unix_ms());
            }
            p => {
                for (pos, state) in server_blocks(p) {
                    tile.drive.lock().server_said(pos, state);
                    tile.blocks.lock().touch(pos);
                }
            }
        },
        // The server tells each bot only of the blocks near it.
        Event::Packet(p) => {
            for (pos, _) in server_blocks(&p) {
                tile.blocks.lock().touch(pos);
            }
        }
        Event::Disconnect(_) if state.n == 0 => {
            tile.drive.lock().keys.clear();
        }
        _ => {}
    }
    Ok(())
}

/// A stack of the bot's wool in its first hotbar slot (the servers run in creative mode).
fn give_wool(bot: &Client, n: usize) {
    give(bot, Block::Wool(n));
}

/// A stack of `block`'s item in the first hotbar slot, held.
fn give(bot: &Client, block: Block) {
    bot.write_packet(ServerboundSetCreativeModeSlot {
        slot_num: 36,
        item_stack: ItemStack::new(item_of(block), 64),
    });
    bot.set_selected_hotbar_slot(0);
}

fn item_of(block: Block) -> ItemKind {
    match block {
        Block::Cobblestone => ItemKind::Cobblestone,
        Block::Stone => ItemKind::Stone,
        Block::OakLog => ItemKind::OakLog,
        Block::SpruceLog => ItemKind::SpruceLog,
        Block::OakPlanks => ItemKind::OakPlanks,
        Block::SprucePlanks => ItemKind::SprucePlanks,
        Block::Bricks => ItemKind::Bricks,
        Block::Glass => ItemKind::Glass,
        Block::OakFence => ItemKind::OakFence,
        Block::BlueIce => ItemKind::BlueIce,
        Block::Gravel => ItemKind::Gravel,
        Block::DirtPath => ItemKind::DirtPath,
        Block::Farmland => ItemKind::Farmland,
        Block::Wheat => ItemKind::WheatSeeds,
        Block::Grass => ItemKind::GrassBlock,
        Block::Dirt => ItemKind::Dirt,
        Block::Sand => ItemKind::Sand,
        Block::Snow => ItemKind::SnowBlock,
        Block::SnowLayer => ItemKind::Snow,
        Block::Moss => ItemKind::MossBlock,
        Block::Podzol => ItemKind::Podzol,
        Block::Wool(n) => match COLORS[n % COLORS.len()] {
            "red" => ItemKind::RedWool,
            "blue" => ItemKind::BlueWool,
            "yellow" => ItemKind::YellowWool,
            "lime" => ItemKind::LimeWool,
            "magenta" => ItemKind::MagentaWool,
            "orange" => ItemKind::OrangeWool,
            "cyan" => ItemKind::CyanWool,
            _ => ItemKind::PurpleWool,
        },
    }
}

/// What a bot that nobody drives is doing.
#[derive(Debug, Clone)]
enum Pilot {
    /// Walking to a column, with the job to start there.
    Walk {
        x: i32,
        z: i32,
        until: u64,
        doing: Option<Doing>,
    },
    /// In the water or on a tree's crown: straight for a dry column (up, and forward) until it
    /// is over land or the time runs out.
    Leave { x: i32, z: i32, until: u64 },
    /// Building: the job's ops, one at a time (`builder`).
    Build(Builder),
    /// Standing until `until`. `near`: the next build or walk is close by (a bot just restored
    /// or forked builds at once, so a copy and its source differ within seconds).
    Idle { until: u64, near: bool },
}

impl Pilot {
    /// The job it was on, to be taken up again.
    fn doing(&self) -> Option<Doing> {
        match self {
            Pilot::Walk { doing, .. } => doing.clone(),
            Pilot::Build(b) => Some(b.doing.clone()),
            _ => None,
        }
    }
}

/// How far a walk goes: across the map, or a few columns for a bot that has just been reseeded.
const WALK_REACH: i32 = 28;
const NEAR_REACH: i32 = 6;
/// What the bots' choices are reseeded on: a new session (the bots joined again) or a new scene
/// (the agent posted this tile's own name and generation, as it does to a fork's copy).
fn reseed_key(tile: &Tile) -> (u64, u64, String) {
    let scene = tile.scene.read();
    (
        tile.sessions.load(Ordering::Relaxed),
        scene.generation,
        scene.tile.clone(),
    )
}

fn seed(tile: &Tile) -> u64 {
    // A restored tile runs the same program from the same memory as its source; the scene's
    // name and generation and the guest's random pool make each copy choose its own way.
    let s = tile.scene.read();
    let mut b = [0u8; 8];
    let _ = getrandom::fill(&mut b);
    u64::from_le_bytes(b)
        ^ s.generation.rotate_left(17)
        ^ s.tile
            .bytes()
            .fold(0u64, |h, c| h.wrapping_mul(31).wrapping_add(c as u64))
        ^ unix_ms()
}

/// The control loop: the driven bot follows the take-over, the others their pilots, and the map
/// and status go to the page. Runs until the process ends.
pub async fn control(tile: Arc<Tile>) {
    let mut pilots: Vec<Pilot> = vec![
        Pilot::Idle {
            until: 0,
            near: true
        };
        tile.cfg.bots
    ];
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed(&tile));
    let mut plans = Plans::new(tile.cfg.bots);
    // Choices are reseeded on each new session and each new scene: a restore keeps the bots
    // connected (their loopback connections survive it), so the scene the agent posts to the
    // copy, with its own name and generation, is what tells a fork from its source.
    let mut session = (0, 0, String::new());
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut n_tick: u64 = 0;
    loop {
        tick.tick().await;
        n_tick += 1;
        let now = unix_ms();
        let s = reseed_key(&tile);
        if s != session {
            session = s;
            rng = rand::rngs::StdRng::seed_from_u64(seed(&tile));
            plans.reseeded();
            pilots.iter_mut().enumerate().for_each(|(n, p)| {
                plans.put_down(n, p.doing());
                *p = Pilot::Idle {
                    until: now + 300,
                    near: true,
                }
            });
        }
        let bots: Vec<Option<Client>> = tile.bots.lock().clone();
        let Some(first) = bots.iter().flatten().find(|c| c.logged_in()).cloned() else {
            continue;
        };
        if tile.times.lock().bots_spawned.is_none() {
            let own: Vec<_> = bots.iter().map(|b| b.as_ref().map(|b| b.entity)).collect();
            let spawned = all_spawned(&first.ecs.read(), &own);
            if spawned {
                tile.times.lock().bots_spawned = Some(unix_ms());
            }
        }
        let region = {
            let mut r = tile.region.write();
            if r.is_none()
                && let Ok(p) = first.position()
            {
                *r = Some(Region::around(
                    p.x.floor() as i32,
                    p.z.floor() as i32,
                    tile.cfg.region_side,
                ));
            }
            *r
        };
        let Some(region) = region else { continue };
        for (n, bot) in bots.iter().enumerate() {
            let Some(bot) = bot.as_ref().filter(|b| b.logged_in()) else {
                continue;
            };
            let driven = n == 0 && tile.drive.lock().driver.is_some();
            if driven {
                drive_bot(&tile, bot, now);
                reach_tick(&tile, bot, now);
                plans.put_down(n, pilots[n].doing());
                pilots[n] = Pilot::Idle {
                    until: now + 2_000,
                    near: false,
                };
            } else {
                let pilot = &mut pilots[n];
                fly(&tile, bot, n, pilot, &mut plans, region, &mut rng, now);
            }
        }
        if n_tick.is_multiple_of(2) {
            map_tick(&tile, &first, region, n_tick / 2);
        }
        status_tick(&tile, &bots, now);
    }
}

/// Whether every bot stands in a loaded chunk. Read from the clients and not from their `Spawn`
/// events: each comes once, and with one of them lost or early the tile was never ready.
fn all_spawned(
    ecs: &azalea::ecs::world::World,
    own: &[Option<azalea::ecs::entity::Entity>],
) -> bool {
    own.iter()
        .all(|b| b.is_some_and(|b| ecs.get::<azalea::entity::InLoadedChunk>(b).is_some()))
}

fn drive_bot(tile: &Tile, bot: &Client, now: u64) {
    let (driver, keys, yaw, pitch, action) = {
        let mut d = tile.drive.lock();
        let a = d.next_action(now);
        // An action is aimed as the viewer looked when they sent it.
        let (yaw, pitch) = a.map_or((d.yaw, d.pitch), |a| a.2);
        (d.driver.clone(), d.held(now).to_vec(), yaw, pitch, a)
    };
    let _ = bot.set_direction(yaw, pitch);
    let (f, s) = drive::axes(&keys);
    let dir = match (f, s) {
        (1, 0) => WalkDirection::Forward,
        (-1, 0) => WalkDirection::Backward,
        (0, 1) => WalkDirection::Right,
        (0, -1) => WalkDirection::Left,
        (1, 1) => WalkDirection::ForwardRight,
        (1, -1) => WalkDirection::ForwardLeft,
        (-1, 1) => WalkDirection::BackwardRight,
        (-1, -1) => WalkDirection::BackwardLeft,
        _ => WalkDirection::None,
    };
    bot.stop_pathfinding();
    if keys.contains(&Key::Sprint) && f == 1 {
        bot.sprint(match s {
            1 => azalea::SprintDirection::ForwardRight,
            -1 => azalea::SprintDirection::ForwardLeft,
            _ => azalea::SprintDirection::Forward,
        });
    } else {
        bot.walk(dir);
    }
    let _ = bot.set_jumping(keys.contains(&Key::Jump));
    let Some((seq, action, _)) = action else {
        return;
    };
    let aims = aim(tile, bot, action).unwrap_or_default();
    let Some(first) = aims.first().map(|a| a.pos) else {
        tile.send(&drive::action_message(seq, action, Outcome::OutOfReach));
        return;
    };
    // Watched before it is sent, so no answer comes unseen.
    {
        let mut d = tile.drive.lock();
        if d.driver == driver {
            d.watch(Watch {
                seq,
                action,
                until: now + drive::ACTION_WAIT_MS,
                aims,
            });
        }
    }
    match action {
        Action::Place => {
            // It may hold what it last built with.
            give_wool(bot, 0);
            bot.start_use_item();
        }
        Action::Dig => bot.start_mining(first),
    }
}

/// The blocks an action by the bot may change, from where it looks now (the client's own hit
/// result is a tick old, from before this message turned the bot). `None` with none in reach.
fn aim(tile: &Tile, bot: &Client, action: Action) -> Option<Vec<Aim>> {
    let eye = bot.eye_position().ok()?;
    let look = bot.direction().ok()?;
    let range = bot.attributes().ok()?.block_interaction_range.calculate();
    let world = bot.world().ok()?;
    let world = world.read();
    let grid = tile.grid.read();
    Some(
        targets(&world, eye, look, range, action)
            .into_iter()
            .map(|pos| Aim {
                pos,
                was: world.get_block_state(pos),
                shown: grid.as_ref().and_then(|g| g.at(pos.x, pos.z)),
                said: None,
            })
            .collect(),
    )
}

/// The block looked at, and for a place the one beside it that the new block goes in.
fn targets(
    world: &azalea::world::World,
    eye: azalea::Vec3,
    look: azalea::entity::LookDirection,
    range: f64,
    action: Action,
) -> Vec<BlockPos> {
    let hit = azalea::interact::pick::pick_block(look, eye, &world.chunks, range);
    match action {
        _ if hit.miss => vec![],
        Action::Dig => vec![hit.block_pos],
        Action::Place => vec![
            hit.block_pos,
            hit.block_pos.offset_with_direction(hit.direction),
        ],
    }
}

/// How far from the driven bot, in blocks each way, its own changes can be.
const DRIVE_REACH: i32 = 6;

/// Read the columns round (x, z) again from the world, their ground too, and put the changed ones
/// in the map: returns those, top blocks and grounds, as a `delta` message carries them.
fn reread(
    world: &azalea::world::World,
    g: &mut Grid,
    x: i32,
    z: i32,
) -> (Vec<[u32; 3]>, Vec<[u32; 3]>) {
    let (mut cells, mut grounds) = (vec![], vec![]);
    for (dz, dx) in
        (-DRIVE_REACH..=DRIVE_REACH).flat_map(|a| (-DRIVE_REACH..=DRIVE_REACH).map(move |b| (a, b)))
    {
        if let Some(i) = g.index(x + dx, z + dz)
            && let Some((top, ground, ..)) = column(world, x + dx, z + dz, None)
        {
            let entry = |c: Cell| [i as u32, c.material as u32, c.height as u32];
            if g.cells[i] != top {
                g.cells[i] = top;
                cells.push(entry(top));
            }
            if g.ground[i] != ground {
                g.ground[i] = ground;
                grounds.push(entry(ground));
            }
        }
    }
    (cells, grounds)
}

/// Every tick while a viewer drives: the columns the bot can reach go to the page as soon as they
/// change, under leaves and water too, and then what each action did.
fn reach_tick(tile: &Tile, bot: &Client, now: u64) {
    let (Some((x, z)), Ok(world)) = (column_of(bot), bot.world()) else {
        return;
    };
    let world = world.read();
    let mut cur = tile.grid.write();
    let Some(g) = cur.as_mut() else { return };
    if tile.drive.lock().driving(now) {
        let (cells, ground) = reread(&world, g, x, z);
        let mut runs = tile.blocks.lock();
        let moved = cells.iter().map(|c| c[0] as usize);
        let changed = runs.changes(&world, moved, None, |i| g.top(i));
        if !cells.is_empty() || !ground.is_empty() || !changed.is_empty() {
            let seq = tile.map_seq.fetch_add(1, Ordering::Relaxed) + 1;
            tile.send_change(&cells, &ground, runs.watched().then_some(&changed), seq);
        }
    }
    let told = tile
        .drive
        .lock()
        .settle(now, |p| world.get_block_state(p), |p| g.at(p.x, p.z));
    for (seq, action, o) in told {
        tile.send(&drive::action_message(seq, action, o));
    }
}

/// The blocks a packet gives the server's state of.
fn server_blocks(p: &ClientboundGamePacket) -> Vec<(BlockPos, BlockState)> {
    match p {
        ClientboundGamePacket::BlockUpdate(p) => vec![(p.pos, p.block_state)],
        ClientboundGamePacket::SectionBlocksUpdate(p) => p
            .states
            .iter()
            .map(|s| (p.section_pos + s.pos, s.state))
            .collect(),
        _ => vec![],
    }
}

/// How far under a column's top block its ground is looked for: a canopy stands this far over
/// the forest floor at most, and deeper water than this is drawn this deep.
const GROUND_DEPTH: i32 = 48;

/// A column from the world the bots share: its top block (the highest that is not air) and its
/// ground (the highest that is not leaves, a plant or water: `palette::is_cover`) as the map
/// holds them, with the top block's name and y. `prev` is what the map held for the column:
/// while its top block is the same, its ground is taken from there and not read again.
fn column(
    world: &azalea::world::World,
    x: i32,
    z: i32,
    prev: Option<(Cell, Cell)>,
) -> Option<(Cell, Cell, &'static str, i32)> {
    use azalea::core::heightmap_kind::HeightmapKind;
    use azalea::core::position::{ChunkBlockPos, ChunkPos};
    let cp = ChunkPos::new(x.div_euclid(16), z.div_euclid(16));
    let chunk = world.chunks.get(&cp)?;
    let chunk = chunk.read();
    let (lx, lz) = (x.rem_euclid(16) as u8, z.rem_euclid(16) as u8);
    let min_y = world.chunks.min_y();
    let hm = chunk
        .heightmaps
        .get(&HeightmapKind::WorldSurface)
        .or_else(|| chunk.heightmaps.get(&HeightmapKind::MotionBlocking))?;
    let mut y = hm.get_first_available(lx, lz) - 1;
    let (name, material) = loop {
        if y < min_y {
            return None;
        }
        let s = chunk.get_block_state(&ChunkBlockPos::new(lx, y, lz), min_y)?;
        if !s.is_air() {
            let name = block_name(s);
            break (name, palette::material(name));
        }
        y -= 1;
    };
    let top = Cell::new(material, y);
    if !covers(name, material) {
        return Some((top, top, name, y));
    }
    if let Some((was, ground)) = prev
        && was == top
    {
        return Some((top, ground, name, y));
    }
    // Under leaves, a plant or water: down to the first block that is none of them. A column
    // covered all the way down has the lowest block read as its ground.
    let mut ground = top;
    let mut below = y - 1;
    while below >= min_y && below >= y - GROUND_DEPTH {
        let Some(s) = chunk.get_block_state(&ChunkBlockPos::new(lx, below, lz), min_y) else {
            break;
        };
        if !s.is_air() {
            let name = block_name(s);
            let m = palette::material(name);
            ground = Cell::new(m, below);
            if !covers(name, m) {
                break;
            }
        }
        below -= 1;
    }
    Some((top, ground, name, y))
}

/// Whether a column's ground is under this block: what `palette::is_cover` says, and a layer of
/// snow (a block of it is ground; the two share a material).
fn covers(name: &str, material: u8) -> bool {
    palette::is_cover(material) || name == "minecraft:snow"
}

fn block_name(s: azalea::block::BlockState) -> &'static str {
    let k: azalea::registry::builtin::BlockKind = s.into();
    k.to_str()
}

/// The column a position is in.
fn column_at(p: azalea::Vec3) -> (i32, i32) {
    (p.x.floor() as i32, p.z.floor() as i32)
}

/// The column a bot stands in.
fn column_of(bot: &Client) -> Option<(i32, i32)> {
    bot.position().ok().map(column_at)
}

/// Whether a position is less than `by` off the middle of column (x, z), along x and along z.
fn within(p: azalea::Vec3, x: i32, z: i32, by: f64) -> bool {
    (p.x - x as f64 - 0.5).abs() < by && (p.z - z as f64 - 0.5).abs() < by
}

/// A bot that found no dry column in reach looks again this long after.
const MISS_WAIT_MS: u64 = 1_000;

/// What a bot does after it found no dry column in reach: nothing, for [`MISS_WAIT_MS`].
fn after_miss(now: u64, near: bool) -> Pilot {
    Pilot::Idle {
        until: now + MISS_WAIT_MS,
        near,
    }
}

/// What a bot with nothing in hand does next.
enum Next {
    /// Straight for the nearest land, off the water or a tree.
    Straight((i32, i32)),
    /// A job (`Plans::next_job`).
    Job(Doing),
    /// By the pathfinder, if there is anywhere to go.
    Walk(Option<(i32, i32)>),
}

#[allow(clippy::too_many_arguments)]
fn fly(
    tile: &Tile,
    bot: &Client,
    n: usize,
    p: &mut Pilot,
    plans: &mut Plans,
    region: Region,
    rng: &mut impl Rng,
    now: u64,
) {
    match p.clone() {
        Pilot::Idle { until, near: short } if now >= until => {
            let Some((x, z)) = column_of(bot) else { return };
            let feet = bot.position().map_or(i32::MIN, |q| q.y.round() as i32);
            // Chosen under the map's lock, and done after it: nothing asks the bot under a lock.
            let next = {
                let grid = tile.grid.read();
                let Some(grid) = grid.as_ref() else { return };
                // A bot in the water or on a tree's crown leaves it before anything else: straight
                // for the nearest land, or by the pathfinder (one gets it out where the other is
                // stuck; the pathfinder seldom finds a way down a tree). The land is looked for
                // once.
                if let Some(off) = plan::off_land(grid, x, z, feet) {
                    let straight = if off == Off::Crown { 7 } else { 4 };
                    match plan::nearest_land(grid, x, z, 64) {
                        Some(to) if rng.random_ratio(straight, 8) => Next::Straight(to),
                        shore => Next::Walk(shore),
                    }
                } else {
                    let reach = region.w.max(region.h) as i32;
                    match plans.next_job(grid, (x, z), n, rng.random(), short, reach, now) {
                        Some(doing) => Next::Job(doing),
                        None => {
                            let reach = if short { NEAR_REACH } else { WALK_REACH };
                            let picks: Vec<(i32, i32)> = (0..24)
                                .map(|_| {
                                    (
                                        rng.random_range(-reach..=reach),
                                        rng.random_range(-reach..=reach),
                                    )
                                })
                                .filter(|(dx, dz)| !plans.village.covers(x + dx, z + dz))
                                .collect();
                            Next::Walk(plan::walk_target(grid, x, z, reach, &picks))
                        }
                    }
                }
            };
            let target = match next {
                Next::Straight((x, z)) => {
                    bot.stop_pathfinding();
                    *p = Pilot::Leave {
                        x,
                        z,
                        until: now + 8_000,
                    };
                    return;
                }
                Next::Job(doing) => {
                    *p = start(bot, doing, (x, z), now);
                    return;
                }
                Next::Walk(to) => to,
            };
            match target {
                Some((tx, tz)) if (tx, tz) != (x, z) => {
                    goto(bot, tx, tz);
                    *p = Pilot::Walk {
                        x: tx,
                        z: tz,
                        until: now + WALK_MS,
                        doing: None,
                    };
                }
                Some(_) => *p = after_miss(now, false),
                // Nothing dry in reach (the map still loading, a region of water, a driven bot
                // far outside the map): look again in a while, not at the next tick.
                None => *p = after_miss(now, short),
            }
        }
        Pilot::Idle { .. } => {}
        Pilot::Leave { x, z, until } => {
            let Some((bx, bz)) = column_of(bot) else {
                return;
            };
            let dry = tile
                .grid
                .read()
                .as_ref()
                .is_some_and(|g| plan::land(g, bx, bz).is_some());
            if dry || now >= until {
                bot.walk(WalkDirection::None);
                let _ = bot.set_jumping(false);
                *p = Pilot::Idle {
                    until: now,
                    near: true,
                };
                return;
            }
            // Head for the land at eye level; holding jump in water is swimming up.
            let eye = bot.position().map_or(64, |q| q.y.floor() as i32 + 1);
            bot.look_at(BlockPos::new(x, eye, z).center());
            bot.walk(WalkDirection::Forward);
            let _ = bot.set_jumping(true);
        }
        Pilot::Walk { x, z, until, doing } => {
            if !walk_over(
                bot.position().is_ok_and(|p| within(p, x, z, 2.0)),
                bot.is_goto_target_reached(),
                now,
                until,
            ) {
                return;
            }
            bot.stop_pathfinding();
            let dry = column_of(bot).is_some_and(|(bx, bz)| {
                tile.grid
                    .read()
                    .as_ref()
                    .is_some_and(|g| plan::land(g, bx, bz).is_some())
            });
            *p = match doing {
                Some(doing) if dry => Pilot::Build(Builder::new(doing, now + 300)),
                // The walk ended in the water or on a tree: go on to dry ground at once.
                doing => {
                    plans.put_down(n, doing);
                    Pilot::Idle {
                        until: now + if dry { 500 } else { 0 },
                        near: false,
                    }
                }
            };
        }
        Pilot::Build(mut b) => {
            let Ok(world) = bot.world() else { return };
            // Before the world is locked: the client's tick holds the ECS, which these read, while
            // it waits to write the world.
            let at = bot.position().ok();
            let path_done = bot.is_goto_target_reached();
            let step = {
                let world = world.read();
                let sight = Sight {
                    at,
                    path_done,
                    world: &world,
                };
                b.step(now, &sight)
            };
            let rect = b.doing.job.rect;
            *p = Pilot::Build(b);
            if let Some(at) = changes(&step) {
                tile.blocks.lock().touch(at);
            }
            match step {
                Step::Wait => {}
                Step::Halt => halt(bot),
                Step::Straight(to) => walk_round(tile, bot, rect, to),
                Step::Path((x, z)) => {
                    halt(bot);
                    goto(bot, x, z);
                }
                Step::Place(op) => act(bot, op),
                Step::Break(at) => {
                    let at = BlockPos::new(at.0, at.1, at.2);
                    bot.look_at(at.center());
                    bot.start_mining(at);
                }
                step @ (Step::Finish(plot) | Step::GiveUp(plot)) => {
                    halt(bot);
                    if matches!(step, Step::GiveUp(_)) {
                        plans.village.given_up(plot);
                    } else {
                        plans.village.finished(plot);
                    }
                    *p = Pilot::Idle {
                        until: now + rng.random_range(500..2_500),
                        near: false,
                    };
                }
            }
        }
    }
}

/// The block a step changes. Its column is read again though the server says nothing of it: the
/// client takes a block it digs out of its own world at once.
fn changes(step: &Step) -> Option<BlockPos> {
    let (x, y, z) = match step {
        Step::Place(op) => op.at,
        Step::Break(at) => *at,
        Step::Wait
        | Step::Halt
        | Step::Straight(_)
        | Step::Path(_)
        | Step::Finish(_)
        | Step::GiveUp(_) => return None,
    };
    Some(BlockPos::new(x, y, z))
}

/// The bot's view of the world, for `builder`. It holds no `Client`: the world is locked while
/// this is used, and a client may not be asked anything then.
struct Sight<'a> {
    at: Option<azalea::Vec3>,
    path_done: bool,
    world: &'a azalea::world::World,
}

impl Eyes for Sight<'_> {
    fn there(&self, at: (i32, i32, i32)) -> Option<Option<&str>> {
        block_at(self.world, at)
    }

    fn stands_at(&self, (x, z): (i32, i32)) -> bool {
        self.at.is_some_and(|at| within(at, x, z, 0.35))
    }

    fn columns_off(&self, (x, z): (i32, i32)) -> i32 {
        self.at
            .map(column_at)
            .map_or(i32::MAX, |(bx, bz)| (bx - x).abs().max((bz - z).abs()))
    }

    fn path_done(&self) -> bool {
        self.path_done
    }
}

fn halt(bot: &Client) {
    bot.stop_pathfinding();
    bot.walk(WalkDirection::None);
    let _ = bot.set_jumping(false);
}

fn walk_round(tile: &Tile, bot: &Client, rect: Rect, to: (i32, i32)) {
    bot.stop_pathfinding();
    let Some(from) = column_of(bot) else { return };
    let (x, z) = village::route(rect, from, to);
    step_toward(tile, bot, x, z);
}

/// Start on a job from column `from`: walk there first when its first block is further off than
/// a few steps.
fn start(bot: &Client, doing: Doing, from: (i32, i32), now: u64) -> Pilot {
    match doing.job.ops.get(doing.at) {
        Some(&Op { stand: (x, z), .. }) if (x - from.0).abs().max((z - from.1).abs()) > 3 => {
            goto(bot, x, z);
            Pilot::Walk {
                x,
                z,
                until: now + WALK_MS,
                doing: Some(doing),
            }
        }
        _ => Pilot::Build(Builder::new(doing, now + 300)),
    }
}

/// Ask the pathfinder for column (x, z). It breaks nothing on the way: in creative mode a path
/// through a wall would take the wall.
fn goto(bot: &Client, x: i32, z: i32) {
    bot.start_goto_with_opts(XZGoal { x, z }, PathfinderOpts::new().allow_mining(false));
}

/// Walk straight at column (x, z), jumping when it stands higher than the bot.
fn step_toward(tile: &Tile, bot: &Client, x: i32, z: i32) {
    let Ok(q) = bot.position() else { return };
    let feet = q.y.floor() as i32;
    let up = tile
        .grid
        .read()
        .as_ref()
        .is_some_and(|g| plan::land(g, x, z).is_some_and(|y| y + 1 > feet));
    bot.look_at(BlockPos::new(x, feet + 1, z).center());
    bot.walk(WalkDirection::Forward);
    let _ = bot.set_jumping(up);
}

/// The block at `at`: `Some(None)` for air, `None` where the chunk is not loaded.
fn block_at(world: &azalea::world::World, at: (i32, i32, i32)) -> Option<Option<&'static str>> {
    let s = world.get_block_state(BlockPos::new(at.0, at.1, at.2))?;
    Some((!s.is_air()).then(|| name_there(s)))
}

/// A block's name as a job spells it (`village::Block::name`).
fn name_there(s: azalea::block::BlockState) -> &'static str {
    let name = block_name(s);
    name.strip_prefix("minecraft:").unwrap_or(name)
}

/// Break the op's block, or place its block against the face the op names. The server checks
/// that the block clicked is in reach, not that it can be seen, so the click is sent as it is.
fn act(bot: &Client, op: Op) {
    bot.look_at(BlockPos::new(op.at.0, op.at.1, op.at.2).center());
    let Work::Place { block, face } = op.work else {
        return;
    };
    let Some((x, y, z)) = op.support() else {
        return;
    };
    give(bot, block);
    let support = BlockPos::new(x, y, z);
    let (dx, dy, dz) = face.offset();
    let mut location = support.center();
    location.x += f64::from(dx) * 0.5;
    location.y += f64::from(dy) * 0.5;
    location.z += f64::from(dz) * 0.5;
    bot.write_packet(ServerboundUseItemOn {
        hand: InteractionHand::MainHand,
        block_hit: BlockHit {
            block_pos: support,
            direction: match face {
                Face::Up => Direction::Up,
                Face::North => Direction::North,
                Face::South => Direction::South,
                Face::West => Direction::West,
                Face::East => Direction::East,
            },
            location,
            inside: false,
            world_border: false,
        },
        // Below any sequence the client's own prediction counts from.
        seq: 0,
    });
}

/// Every this many map reads, a row's ground is read again from the world whatever its top
/// blocks are: a block placed under a canopy or a lake changes the ground and not the top.
const GROUND_REFRESH: u64 = 16;

fn map_tick(tile: &Tile, bot: &Client, region: Region, tick: u64) {
    if let Ok(world) = bot.world() {
        read_world(tile, &world, region, tick);
    }
}

/// Read the map from the bots' world, and send what changed since the last read.
pub fn read_world(
    tile: &Tile,
    shared: &Arc<parking_lot::RwLock<azalea::world::World>>,
    region: Region,
    tick: u64,
) {
    let world = shared.read();
    let mut g = Grid::new(region);
    let mut names: std::collections::BTreeMap<&'static str, u32> = Default::default();
    // What the map held: a column whose top block has not changed keeps its ground, and one whose
    // chunk the bots have all walked away from keeps what was last read of it.
    let prev = tile.grid.read().clone().filter(|p| p.region == region);
    for j in 0..region.h as i32 {
        let fresh = j as u64 % GROUND_REFRESH == tick % GROUND_REFRESH;
        for i in 0..region.w as i32 {
            let at = (j * region.w as i32 + i) as usize;
            let was = prev.as_ref().map(|p| (p.cells[at], p.ground[at]));
            let same = was.filter(|_| !fresh);
            let read = column(&world, region.x0 + i, region.z0 + j, same);
            if let Some((_, _, name, _)) = read {
                *names.entry(name).or_default() += 1;
            }
            let read = read.map(|(top, ground, ..)| (top, ground));
            if let Some((top, ground)) = read.or(was.filter(|w| w.0 != Cell::default())) {
                g.cells[at] = top;
                g.ground[at] = ground;
                g.known += 1;
            }
        }
    }
    if !tile
        .world
        .read()
        .as_ref()
        .is_some_and(|w| Arc::ptr_eq(w, shared))
    {
        *tile.world.write() = Some(shared.clone());
    }
    let mut top_blocks: Vec<(&'static str, u32)> = names.into_iter().collect();
    top_blocks.sort_by_key(|b| std::cmp::Reverse(b.1));
    top_blocks.truncate(16);
    *tile.top_blocks.lock() = top_blocks;
    let mut cur = tile.grid.write();
    let seq = tile.map_seq.fetch_add(1, Ordering::Relaxed) + 1;
    // Under the grid's lock and the blocks': a socket that joins now reads this map or the one
    // before, and the changes from it.
    let mut runs = tile.blocks.lock();
    match cur.as_ref() {
        Some(old) if old.region == g.region => {
            let (cells, ground) = (old.delta(&g), old.ground_delta(&g));
            let moved = cells.iter().map(|c| c[0] as usize);
            let changed = runs.changes(&world, moved, Some(tick), |i| g.top(i));
            if blocks::is_most(&changed, region) {
                let tops = map::delta_message(&cells, &ground, seq);
                tile.send_map(tops.as_ref(), &g, &world, &mut runs, seq);
            } else {
                let changed = runs.watched().then_some(&changed);
                tile.send_change(&cells, &ground, changed, seq);
            }
        }
        // The first map, or another region's.
        _ if runs.wanted() => {
            tile.send_map(Some(&g.map_message(seq)), &g, &world, &mut runs, seq);
        }
        _ => tile.send(&g.map_message(seq)),
    }
    drop(runs);
    drop(world);
    if g.known == g.cells.len() && tile.times.lock().map_ready.is_none() {
        tile.times.lock().map_ready = Some(unix_ms());
    }
    *cur = Some(g);
}

/// Where every player is and which way it looks, once for each. A client keeps an entity of its
/// own for itself, and one more for it may come from what the server told another bot's client,
/// which holds a place that is not kept up: the client's own (`own`) is the one that counts.
fn places(
    ecs: &mut azalea::ecs::world::World,
    own: &[azalea::ecs::entity::Entity],
) -> Vec<(azalea::entity::EntityUuid, azalea::Vec3, f32)> {
    use azalea::ecs::prelude::{Entity, With};
    use azalea::entity::{EntityUuid, LookDirection, Position, metadata::Player as PlayerMarker};
    let mut q = ecs
        .query_filtered::<(Entity, &EntityUuid, &Position, &LookDirection), With<PlayerMarker>>();
    let mut all: Vec<_> = q
        .iter(ecs)
        .map(|(entity, uuid, at, look)| (!own.contains(&entity), *uuid, **at, look.y_rot()))
        .collect();
    all.sort_by_key(|p| p.0);
    let mut seen = std::collections::HashSet::new();
    all.retain(|p| seen.insert(*p.1));
    all.into_iter().map(|p| (p.1, p.2, p.3)).collect()
}

fn status_tick(tile: &Tile, bots: &[Option<Client>], now: u64) {
    let names: Vec<String> = (0..tile.cfg.bots).map(|n| name(tile, n)).collect();
    let mut players = Vec::new();
    if let Some(Some(b)) = bots
        .iter()
        .find(|b| b.as_ref().is_some_and(|c| c.logged_in()))
    {
        if let Ok(list) = b.tab_list() {
            let own: Vec<_> = bots.iter().flatten().map(|b| b.entity).collect();
            let at = places(&mut b.ecs.write(), &own);
            for (uuid, pos, yaw) in at {
                let Some(info) = list.get(&*uuid) else {
                    continue;
                };
                let name = info.profile.name.clone();
                let bot = names.contains(&name);
                players.push(Player {
                    driven: bot && name == names[0] && tile.drive.lock().driver.is_some(),
                    bot,
                    name,
                    x: pos.x,
                    y: pos.y,
                    z: pos.z,
                    yaw,
                });
            }
        }
    }
    players.sort_by(|a, b| a.name.cmp(&b.name));
    // The take-over's first visible change: the driven bot moved since the drive arrived.
    let drive = {
        let d = tile.drive.lock();
        (d.driver.is_some() && d.seq > 0).then_some((d.seq, d.received_at))
    };
    if let Some((seq, at)) = drive {
        let old = tile.players.read().iter().find(|p| p.driven).cloned();
        let new = players.iter().find(|p| p.driven);
        if let (Some(o), Some(n)) = (old, new) {
            let moved = (o.x - n.x).abs() > 0.01
                || (o.z - n.z).abs() > 0.01
                || (o.y - n.y).abs() > 0.01
                || (o.yaw - n.yaw).abs() > 0.5;
            let mut seen = tile.drive_seen.lock();
            if moved && seen.is_none_or(|(s, _)| s != seq) && now >= at {
                *seen = Some((seq, now));
            }
        }
    }
    *tile.players.write() = players.clone();
    let tps = tile.tps.lock().tps();
    let seen = *tile.drive_seen.lock();
    tile.send(&serde_json::json!({
        "type": "status", "t": now, "tps": tps, "players": players,
        "drive": seen.map(|(seq, at)| serde_json::json!({"seq": seq, "moved_at": at})),
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use azalea::protocol::packets::game::c_block_update::ClientboundBlockUpdate;
    use azalea::protocol::packets::game::c_section_blocks_update::{
        BlockStateWithPosition, ClientboundSectionBlocksUpdate,
    };
    use azalea::registry::builtin::BlockKind;

    /// The tile's own server is joined without a DNS query: azalea sends one for port 25565 when
    /// it is given the address as text.
    #[test]
    fn a_placed_block_is_known_by_the_name_its_job_asked_for() {
        use azalea::registry::builtin::BlockKind;
        for (kind, block) in [
            (BlockKind::Cobblestone, Block::Cobblestone),
            (BlockKind::Stone, Block::Stone),
            (BlockKind::OakLog, Block::OakLog),
            (BlockKind::SpruceLog, Block::SpruceLog),
            (BlockKind::OakPlanks, Block::OakPlanks),
            (BlockKind::SprucePlanks, Block::SprucePlanks),
            (BlockKind::Bricks, Block::Bricks),
            (BlockKind::Glass, Block::Glass),
            (BlockKind::OakFence, Block::OakFence),
            (BlockKind::BlueIce, Block::BlueIce),
            (BlockKind::Gravel, Block::Gravel),
            (BlockKind::DirtPath, Block::DirtPath),
            (BlockKind::Farmland, Block::Farmland),
            (BlockKind::Wheat, Block::Wheat),
            (BlockKind::GrassBlock, Block::Grass),
            (BlockKind::Dirt, Block::Dirt),
            (BlockKind::Sand, Block::Sand),
            (BlockKind::SnowBlock, Block::Snow),
            (BlockKind::Snow, Block::SnowLayer),
            (BlockKind::MossBlock, Block::Moss),
            (BlockKind::Podzol, Block::Podzol),
            (BlockKind::RedWool, Block::Wool(0)),
            (BlockKind::BlueWool, Block::Wool(1)),
            (BlockKind::PurpleWool, Block::Wool(7)),
        ] {
            assert_eq!(name_there(kind.into()), block.name());
        }
    }

    /// One real tile stayed not ready for good with its three bots at work: what counted them was
    /// an event each client sends once.
    #[test]
    fn the_bots_have_spawned_when_each_stands_in_a_loaded_chunk() {
        let mut ecs = azalea::ecs::world::World::new();
        let bots: Vec<_> = (0..3).map(|_| Some(ecs.spawn_empty().id())).collect();
        for b in &bots {
            assert!(!all_spawned(&ecs, &bots));
            ecs.entity_mut(b.unwrap())
                .insert(azalea::entity::InLoadedChunk);
        }
        assert!(all_spawned(&ecs, &bots));
        assert!(!all_spawned(&ecs, &[bots[0], None, bots[2]]), "not joined");
        // the control loop asks each tick until it is so, and nothing else decides it
        let src = include_str!("bots.rs");
        let code = src.split("mod tests {").next().unwrap();
        let set = "bots_spawned = Some(";
        assert_eq!(code.matches(set).count(), 1);
        assert!(code.find(set) > code.find("pub async fn control("));
    }

    /// The page drew a bot 30 blocks over the one that was building: the place of another
    /// client's entity for it, whichever of the two was made first.
    #[test]
    fn a_bot_is_where_its_own_client_has_it() {
        use azalea::entity::{EntityUuid, LookDirection, Position, metadata};
        let at = |x: f64, y: f64| Position::new(azalea::Vec3::new(x, y, 0.5));
        let (bot, visitor) = (1, 2);
        for own_first in [true, false] {
            let mut ecs = azalea::ecs::world::World::new();
            let mut spawn = |uuid: u128, p: Position| {
                ecs.spawn((
                    metadata::Player,
                    EntityUuid::new(format!("{uuid:032x}").parse().unwrap()),
                    p,
                    LookDirection::default(),
                ))
                .id()
            };
            let own = if own_first {
                let own = spawn(bot, at(4.0, 65.0));
                spawn(bot, at(0.0, 100.0));
                own
            } else {
                spawn(bot, at(0.0, 100.0));
                spawn(bot, at(4.0, 65.0))
            };
            spawn(visitor, at(9.0, 66.0));
            let mut got: Vec<_> = places(&mut ecs, &[own])
                .into_iter()
                .map(|(uuid, p, _)| (uuid.as_u128(), p.x, p.y))
                .collect();
            got.sort_by_key(|p| p.0);
            assert_eq!(got, [(bot, 4.0, 65.0), (visitor, 9.0, 66.0)], "{own_first}");
        }
    }

    #[test]
    fn a_server_given_as_an_ip_needs_no_dns() {
        let addr = known("127.0.0.1:25565").expect("an IP and a port");
        assert_eq!(addr.socket, SocketAddr::from(([127, 0, 0, 1], 25565)));
        assert_eq!(addr.server.to_string(), "127.0.0.1:25565");
        assert!(known("mc.example.com:25565").is_none());
    }

    /// A bot with nothing dry in reach (the map loading, a region of water, a driven bot far
    /// outside the map) looked again at the very next tick, and each look was a whole search.
    #[test]
    fn a_bot_that_finds_no_dry_column_waits_before_it_looks_again() {
        for near in [true, false] {
            match after_miss(5_000, near) {
                Pilot::Idle { until, near: n } => {
                    assert_eq!((until, n), (5_000 + MISS_WAIT_MS, near));
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(MISS_WAIT_MS >= 1_000);
        // and a tick's decision looks for the shore once, and leaves the miss to that wait
        let src = include_str!("bots.rs");
        let fly = &src[src.find("fn fly(").unwrap()..src.find("fn map_tick(").unwrap()];
        assert_eq!(
            fly.matches("plan::nearest_land(").count(),
            1,
            "one search a tick"
        );
        assert!(fly.contains("None => *p = after_miss(now, short),"));
    }

    /// A restore keeps the bots connected, so the session count stays; the copy's own scene is
    /// what changes the bots' choices, so a fork and its source do not walk the same paths.
    #[test]
    fn a_new_scene_reseeds_the_bots_as_a_new_session_does() {
        let tile = Tile::new(crate::tile::Cfg {
            bots: 0,
            server: "127.0.0.1:1".into(),
            region_side: 16,
            bot_prefix: "b".into(),
        });
        let k0 = reseed_key(&tile);
        assert_eq!(reseed_key(&tile), k0);
        {
            let mut s = tile.scene.write();
            s.tile = "mc-2".into();
            s.generation = 7;
        }
        let k1 = reseed_key(&tile);
        assert_ne!(k1, k0, "the copy's scene");
        tile.sessions.fetch_add(1, Ordering::Relaxed);
        assert_ne!(reseed_key(&tile), k1, "a new session");
    }

    /// One chunk of stone up to y 64, with leaves at y 70 over all of it; hold the chunk with it
    /// (the world keeps chunks weakly).
    fn grove() -> (
        azalea::world::World,
        Arc<parking_lot::RwLock<azalea::world::Chunk>>,
    ) {
        use azalea::core::heightmap_kind::HeightmapKind;
        use azalea::core::position::ChunkPos;
        let mut chunk = azalea::world::Chunk {
            sections: vec![Default::default(); 16].into(),
            heightmaps: Default::default(),
        };
        let hm = azalea::world::heightmap::Heightmap::new(
            HeightmapKind::WorldSurface,
            256,
            0,
            vec![0; 37].into(),
        );
        chunk.heightmaps.insert(HeightmapKind::WorldSurface, hm);
        let mut world = azalea::world::World::default();
        world.chunks = azalea::world::ChunkStorage::new(256, 0);
        let chunk = world.chunks.upsert(ChunkPos::new(0, 0), chunk);
        for x in 0..16 {
            for z in 0..16 {
                world.set_block_state(BlockPos::new(x, 64, z), BlockKind::Stone.into());
                world.set_block_state(BlockPos::new(x, 70, z), BlockKind::OakLeaves.into());
            }
        }
        (world, chunk)
    }

    fn whole_map(world: &azalea::world::World) -> Grid {
        let region = Region {
            x0: 0,
            z0: 0,
            w: 16,
            h: 16,
        };
        read_map(world, region)
    }

    /// A region with a corner at (0, 0).
    fn read_map(world: &azalea::world::World, region: Region) -> Grid {
        let mut g = Grid::new(region);
        let w = region.w as i32;
        for i in 0..region.len() as i32 {
            let (top, ground, ..) = column(world, i % w, i / w, None).unwrap();
            g.cells[i as usize] = top;
            g.ground[i as usize] = ground;
        }
        g
    }

    /// The bots walk away from a chunk and the client lets it go: the map keeps it as it was, for
    /// the sockets open and for one that joins, and says what changed there once it is back.
    #[test]
    fn a_chunk_the_bots_walked_away_from_stays_in_the_map_until_it_is_read_again() {
        use crate::blocks::tests::decode;
        let region = Region {
            x0: 0,
            z0: 0,
            w: 16,
            h: 16,
        };
        let tile = Tile::new(crate::tile::Cfg {
            bots: 0,
            server: "127.0.0.1:1".into(),
            region_side: 16,
            bot_prefix: "b".into(),
        });
        let mut rx = tile.tx.subscribe();
        let deep = || {
            let (world, chunk) = grove();
            for i in 0..256 {
                for y in 62..64 {
                    world
                        .set_block_state(BlockPos::new(i % 16, y, i / 16), BlockKind::Stone.into());
                }
            }
            (world, chunk)
        };
        let (world, chunk) = deep();
        // the same chunk again, for when the server sends it once more
        let (_, again) = deep();
        let saved = Arc::try_unwrap(again).ok().unwrap().into_inner();
        let shared = Arc::new(parking_lot::RwLock::new(world));
        read_world(&tile, &shared, region, 0);
        tile.blocks.lock().join();
        let runs = |map: &serde_json::Value| decode(map["blocks"].as_str().unwrap(), 256);
        let (map, _) = tile.map_message(true).unwrap();
        let held = runs(&map);
        let known = tile.grid.read().clone().unwrap();
        assert_eq!(known.known, 256);
        while rx.try_recv().is_ok() {}
        drop(chunk);
        // every row of the region is read for its blocks again in 64 reads
        for tick in 1..=64 {
            read_world(&tile, &shared, region, tick);
        }
        assert!(
            rx.try_recv().is_err(),
            "nothing changed, so nothing is sent"
        );
        assert_eq!(tile.grid.read().clone().unwrap(), known);
        // leaves, the air under them and the ground
        let (map, _) = tile.map_message(true).unwrap();
        assert!(runs(&map) == held);
        // it is back, with a block dug meanwhile
        let _back = shared
            .write()
            .chunks
            .upsert(azalea::core::position::ChunkPos::new(0, 0), saved);
        shared
            .read()
            .set_block_state(BlockPos::new(3, 70, 2), BlockKind::Air.into());
        read_world(&tile, &shared, region, 65);
        let crate::tile::Told::Change { tops, runs } = rx.try_recv().unwrap() else {
            panic!("a change");
        };
        for (told, field) in [(tops, "cells"), (runs, "blocks")] {
            let v: serde_json::Value = serde_json::from_str(&told.unwrap()).unwrap();
            assert_eq!(v[field].as_array().unwrap().len(), 1, "{v}");
            assert_eq!(v[field][0][0], 2 * 16 + 3);
        }
    }

    /// A bot's own view of the world, standing wherever it needs to.
    struct There<'a>(&'a azalea::world::World);

    impl Eyes for There<'_> {
        fn there(&self, at: (i32, i32, i32)) -> Option<Option<&str>> {
            block_at(self.0, at)
        }
        fn stands_at(&self, _: (i32, i32)) -> bool {
            true
        }
        fn columns_off(&self, _: (i32, i32)) -> i32 {
            0
        }
        fn path_done(&self) -> bool {
            true
        }
    }

    /// What a page holds from a map and the changes after it is what a map read afresh says,
    /// through builds, blocks broken for them and take-downs, with nothing said by the server and
    /// no column's new top given.
    #[test]
    fn every_block_a_job_places_or_breaks_is_sent_to_a_page_that_watches() {
        use crate::blocks::{Blocks, tests::decode};
        use azalea::core::heightmap_kind::HeightmapKind;
        use azalea::core::position::ChunkPos;
        const SIDE: i32 = 48;
        let mut world = azalea::world::World::default();
        world.chunks = azalea::world::ChunkStorage::new(256, 0);
        let kind = HeightmapKind::WorldSurface;
        let mut held = vec![];
        for i in 0..9 {
            let map = azalea::world::heightmap::Heightmap::new(kind, 256, 0, vec![0; 37].into());
            let mut chunk = azalea::world::Chunk {
                sections: vec![Default::default(); 16].into(),
                heightmaps: Default::default(),
            };
            chunk.heightmaps.insert(kind, map);
            held.push(world.chunks.upsert(ChunkPos::new(i % 3, i / 3), chunk));
        }
        let set = |x, y, z, k: BlockKind| {
            world.set_block_state(BlockPos::new(x, y, z), k.into());
        };
        for (x, z) in (0..SIDE).flat_map(|x| (0..SIDE).map(move |z| (x, z))) {
            for y in 60..70 {
                set(x, y, z, BlockKind::Dirt);
            }
            set(x, 70, z, BlockKind::GrassBlock);
            // flowers, broken where a block goes
            if (x * 7 + z * 3) % 11 == 0 {
                set(x, 71, z, BlockKind::Poppy);
            }
        }
        let region = Region {
            x0: 0,
            z0: 0,
            w: SIDE as u32,
            h: SIDE as u32,
        };
        let whole = |g: &Grid| {
            let all = Blocks::default().whole(&world, region, |i| g.top(i), |_| vec![]);
            decode(&all.unwrap(), region.len())
        };
        let mut grid = read_map(&world, region);
        let mut blocks = Blocks::default();
        blocks.join();
        let first = blocks
            .whole(&world, region, |i| grid.top(i), |_| vec![])
            .unwrap();
        let mut page = decode(&first, region.len());
        // the first reads look at every column, and this tick's at no row of the region
        for _ in 0..2 {
            assert!(
                blocks
                    .changes(&world, [], Some(63), |i| grid.top(i))
                    .is_empty()
            );
        }
        let mut plans = Plans::new(1);
        let (mut placed, mut broken, mut now) = (0, 0, 0);
        for seed in 0..24 {
            let Some(doing) = plans.next_job(&grid, (24, 24), 0, seed, false, SIDE, now) else {
                panic!("job {seed}: no room and nothing to take down");
            };
            let kind = doing.job.kind;
            let mut b = Builder::new(doing, now);
            loop {
                now += crate::builder::BLOCK_MS;
                let step = b.step(now, &There(&world));
                match &step {
                    Step::Place(Op {
                        at,
                        work: Work::Place { block, .. },
                        ..
                    }) => {
                        let name = format!("minecraft:{}", block.name());
                        set(at.0, at.1, at.2, name.parse().unwrap());
                        placed += 1;
                    }
                    Step::Break(at) => {
                        set(at.0, at.1, at.2, BlockKind::Air);
                        broken += 1;
                    }
                    Step::Finish(plot) => {
                        plans.village.finished(*plot);
                        break;
                    }
                    Step::Wait | Step::Halt => {}
                    other => panic!("{kind:?}: {other:?}"),
                }
                if let Some(at) = changes(&step) {
                    blocks.touch(at);
                }
                // the map itself is read whole, whatever is marked
                grid = read_map(&world, region);
                for (i, runs) in blocks.changes(&world, [], Some(63), |i| grid.top(i)) {
                    page[i as usize] = runs;
                }
                assert!(page == whole(&grid), "job {seed}, {kind:?}: {step:?}");
            }
        }
        assert!(placed > 300 && broken > 100, "{placed} {broken}");
        // the control loop marks what a step changes before it acts on it
        let src = include_str!("bots.rs");
        let turn = &src[src.find("Pilot::Build(mut b) =>").unwrap()..];
        let mark = turn.find("tile.blocks.lock().touch(at);").unwrap();
        assert!(mark < turn.find("Step::Place(op) => act(bot, op)").unwrap());
    }

    /// The client's tick holds the ECS while it waits to write the world, so a thread that reads
    /// the world and then asks the bot anything (its position is in the ECS) stops both for good.
    /// Nor is the bot asked under the map's lock, which others wait for.
    #[test]
    fn nothing_asks_the_bot_while_the_world_or_the_map_is_locked() {
        let files = [
            ("bots.rs", include_str!("bots.rs")),
            ("tile.rs", include_str!("tile.rs")),
            ("blocks.rs", include_str!("blocks.rs")),
        ];
        let asks = |code: &str| {
            code.split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| word == "bot")
        };
        let depth = |l: &str| l.len() - l.trim_start().len();
        // how many guards of the world, one of its chunks or the map each file takes
        let mut locked = [0; 3];
        for (f, (name, src)) in files.into_iter().enumerate() {
            let code: Vec<&str> = src
                .split("mod tests {")
                .next()
                .unwrap()
                .lines()
                .map(|l| l.split("//").next().unwrap().trim_end())
                .collect();
            for (n, line) in code.iter().enumerate() {
                if !line.contains(".read()") && !line.contains(".write()") {
                    continue;
                }
                // the statement round it, or the head of an `if`, a `match` or a loop
                let ends = |l: &str| l.is_empty() || l.ends_with([';', '{', '}']);
                let first = (0..n).rev().find(|&k| ends(code[k])).map_or(0, |k| k + 1);
                let last = (n..code.len()).find(|&k| ends(code[k])).unwrap();
                let whole: String = code[first..=last].concat().split_whitespace().collect();
                if !["world", "shared", "chunk", "grid"]
                    .iter()
                    .any(|w| whole.contains(w))
                {
                    continue;
                }
                locked[f] += 1;
                let guard = whole.find(".read()").or(whole.find(".write()")).unwrap();
                assert!(!asks(&whole[guard..]), "{name}:{}: {whole}", n + 1);
                // how long it is held: to the end of the block, for one bound to a name (also by
                // `.map(|w| w.read())`); for the head's block; else no further than the statement
                let bound = whole.starts_with("let")
                    && [".read();", ".write();", ".read());", ".write());"]
                        .iter()
                        .any(|e| whole.ends_with(e));
                let inside = depth(code[first]) + usize::from(whole.ends_with('{'));
                if bound || whole.ends_with('{') {
                    let held = code[last + 1..]
                        .iter()
                        .enumerate()
                        .take_while(|(_, l)| l.is_empty() || depth(l) >= inside);
                    for (k, l) in held {
                        assert!(!asks(l), "{name}:{}: {}", last + k + 2, l.trim());
                    }
                }
            }
        }
        let [bots, tile, blocks] = locked;
        assert!(bots >= 15 && tile >= 4 && blocks >= 1, "{locked:?}");
    }

    /// A viewer's drive with one action on the blocks `at`, sent at 0.
    fn driven(
        world: &azalea::world::World,
        map: &Grid,
        seq: u64,
        action: Action,
        at: &[BlockPos],
    ) -> drive::Drive {
        let mut d = drive::Drive::default();
        d.watching.push(Watch {
            seq,
            action,
            until: 1_000,
            aims: at
                .iter()
                .map(|&pos| Aim {
                    pos,
                    was: world.get_block_state(pos),
                    shown: map.at(pos.x, pos.z),
                    said: None,
                })
                .collect(),
        });
        d
    }

    fn told(
        d: &mut drive::Drive,
        world: &azalea::world::World,
        map: &Grid,
        now: u64,
    ) -> Vec<(u64, Outcome)> {
        d.settle(now, |p| world.get_block_state(p), |p| map.at(p.x, p.z))
            .into_iter()
            .map(|(seq, _, o)| (seq, o))
            .collect()
    }

    /// In creative mode the client breaks the block in its own world at once and puts it back
    /// when the server refuses (azalea's `BlockStatePredictionHandler`): only the server's own
    /// state for the block decides.
    #[test]
    fn a_dig_is_reported_broken_on_the_servers_word_not_the_clients_guess() {
        let (world, _chunk) = grove();
        let map = whole_map(&world);
        let pos = BlockPos::new(8, 70, 10);
        let leaves = world.get_block_state(pos).unwrap();
        let mut refused = driven(&world, &map, 1, Action::Dig, &[pos]);
        world.set_block_state(pos, BlockState::AIR);
        let mut map = map;
        reread(&world, &mut map, 8, 8);
        assert_eq!(told(&mut refused, &world, &map, 100), [], "a guess");
        let mut dug = refused.clone();

        // refused: the server says what the block still is, and the client puts it back
        refused.server_said(pos, leaves);
        assert_eq!(told(&mut refused, &world, &map, 200), []);
        world.set_block_state(pos, leaves);
        assert_eq!(
            told(&mut refused, &world, &map, 200),
            [(1, Outcome::Unchanged)],
            "without waiting out the second"
        );

        world.set_block_state(pos, BlockState::AIR);
        for (p, s) in server_blocks(&ClientboundGamePacket::BlockUpdate(
            ClientboundBlockUpdate {
                pos,
                block_state: BlockState::AIR,
            },
        )) {
            dug.server_said(p, s);
        }
        assert_eq!(told(&mut dug, &world, &map, 200), [(1, Outcome::Changed)]);
        // the packets reach it from the driven bot's handler
        let src = include_str!("bots.rs");
        let handler =
            &src[src.find("async fn handle(").unwrap()..src.find("fn give_wool(").unwrap()];
        assert!(handler.contains("in server_blocks(p)"));
    }

    #[test]
    fn a_sections_update_names_each_block_by_its_place_in_the_world() {
        let p = ClientboundGamePacket::SectionBlocksUpdate(ClientboundSectionBlocksUpdate {
            section_pos: azalea::core::position::ChunkSectionPos::new(-1, 4, 2),
            states: vec![BlockStateWithPosition {
                pos: azalea::core::position::ChunkSectionBlockPos::new(3, 1, 5),
                state: BlockState::AIR,
            }],
        });
        assert_eq!(
            server_blocks(&p),
            [(BlockPos::new(-13, 65, 37), BlockState::AIR)]
        );
    }

    /// Two presses on one block, one change: the second is not told it too.
    #[test]
    fn one_change_answers_one_of_two_actions_on_a_block() {
        let (world, _chunk) = grove();
        let map = whole_map(&world);
        let at = [BlockPos::new(8, 64, 10), BlockPos::new(8, 65, 10)];
        let mut d = driven(&world, &map, 1, Action::Place, &at);
        let second = driven(&world, &map, 2, Action::Place, &at)
            .watching
            .remove(0);
        d.watch(second);
        let wool = BlockKind::RedWool.into();
        world.set_block_state(at[1], wool);
        d.server_said(at[1], wool);
        let new = whole_map(&world);
        assert_eq!(told(&mut d, &world, &new, 100), [(1, Outcome::Changed)]);
        // the server names the same state again when it sends the tick's changes
        d.server_said(at[1], wool);
        assert_eq!(told(&mut d, &world, &new, 200), []);
        assert_eq!(told(&mut d, &world, &new, 1_001), [(2, Outcome::Unchanged)]);
    }

    /// A place into the hole of a dig the server then refuses: the block that comes back is no
    /// block placed.
    #[test]
    fn a_place_in_a_refused_digs_hole_is_not_reported_placed() {
        let (world, _chunk) = grove();
        let mut map = whole_map(&world);
        let pos = BlockPos::new(8, 70, 10);
        let leaves = world.get_block_state(pos).unwrap();
        let mut d = driven(&world, &map, 1, Action::Dig, &[pos]);
        world.set_block_state(pos, BlockState::AIR);
        reread(&world, &mut map, 8, 8);
        d.watch(
            driven(&world, &map, 2, Action::Place, &[pos])
                .watching
                .remove(0),
        );
        d.server_said(pos, leaves);
        world.set_block_state(pos, leaves);
        reread(&world, &mut map, 8, 8);
        assert_eq!(told(&mut d, &world, &map, 200), [(1, Outcome::Unchanged)]);
        assert_eq!(told(&mut d, &world, &map, 1_001), [(2, Outcome::Unchanged)]);
    }

    /// The refused dig is not told of the change the next one makes.
    #[test]
    fn a_refused_dig_and_the_accepted_one_after_it_keep_their_own_outcomes() {
        let (world, _chunk) = grove();
        let old = whole_map(&world);
        let pos = BlockPos::new(8, 70, 10);
        let leaves = world.get_block_state(pos).unwrap();
        let dig = |seq| driven(&world, &old, seq, Action::Dig, &[pos]);
        let mut d = dig(1);
        // refused, and pressed again before the refusal is told
        d.server_said(pos, leaves);
        d.watch(dig(2).watching.remove(0));
        assert_eq!(told(&mut d, &world, &old, 100), [(1, Outcome::Unchanged)]);
        d.server_said(pos, BlockState::AIR);
        world.set_block_state(pos, BlockState::AIR);
        let new = whole_map(&world);
        assert_eq!(told(&mut d, &world, &new, 200), [(2, Outcome::Changed)]);
    }

    /// The server names a placed block's state twice. The repeat can come after a dig of that
    /// block, whose hole the client already shows: it is no refusal.
    #[test]
    fn a_repeat_of_the_placed_state_does_not_refuse_the_dig_after_it() {
        let (world, _chunk) = grove();
        let map = whole_map(&world);
        let pos = BlockPos::new(8, 70, 10);
        let mut d = driven(&world, &map, 1, Action::Dig, &[pos]);
        let placed = world.get_block_state(pos).unwrap();
        world.set_block_state(pos, BlockState::AIR);
        d.server_said(pos, placed);
        assert_eq!(told(&mut d, &world, &map, 100), []);
        d.server_said(pos, BlockState::AIR);
        let new = whole_map(&world);
        assert_eq!(told(&mut d, &world, &new, 200), [(1, Outcome::Changed)]);
    }

    #[test]
    fn a_layer_of_snow_covers_the_ground_and_a_block_of_it_is_ground() {
        let (world, _chunk) = grove();
        for x in 0..16 {
            for z in 0..16 {
                world.set_block_state(BlockPos::new(x, 70, z), BlockState::AIR);
            }
        }
        world.set_block_state(BlockPos::new(1, 65, 1), BlockKind::Snow.into());
        world.set_block_state(BlockPos::new(2, 65, 2), BlockKind::SnowBlock.into());
        let ground = |x| column(&world, x, x, None).unwrap().1.height as i32 - 64;
        assert_eq!((ground(1), ground(2)), (64, 65));
    }

    /// A block placed under leaves leaves the column's top as it was, and the map kept its ground
    /// for up to 16 reads (3.2 s): the driven bot's own reach is read again every tick.
    #[test]
    fn a_block_placed_under_leaves_shows_at_the_next_tick_and_is_reported_placed() {
        let (world, _chunk) = grove();
        let old = whole_map(&world);
        let eye = azalea::Vec3::new(8.5, 66.62, 8.5);
        let look = azalea::entity::LookDirection::new(0.0, 45.0);
        let at = targets(&world, eye, look, 5.0, Action::Place);
        assert_eq!(at, [BlockPos::new(8, 64, 10), BlockPos::new(8, 65, 10)]);
        assert_eq!(
            targets(&world, eye, look, 5.0, Action::Dig),
            [BlockPos::new(8, 64, 10)]
        );
        let mut d = driven(&world, &old, 4, Action::Place, &at);
        let mut late = d.clone();
        assert_eq!(told(&mut d, &world, &old, 1_000), [], "still waiting");
        assert_eq!(
            told(&mut late, &world, &old, 1_001),
            [(4, Outcome::Unchanged)]
        );

        // The server's state arrives a moment before the client's world holds it.
        d.server_said(at[1], BlockKind::RedWool.into());
        assert_eq!(told(&mut d, &world, &old, 200), []);
        world.set_block_state(at[1], BlockKind::RedWool.into());
        let mut new = old.clone();
        let (cells, ground) = reread(&world, &mut new, 8, 8);
        assert!(cells.is_empty(), "the leaves stay");
        assert_eq!((ground.len(), ground[0][0]), (1, 10 * 16 + 8));
        assert_eq!(
            new,
            whole_map(&world),
            "the map holds what the page was sent"
        );
        let mut unseen = d.clone();
        assert_eq!(told(&mut d, &world, &new, 200), [(4, Outcome::Changed)]);
        assert!(d.watching.is_empty());
        // a change the map holds no trace of (a block in a cliff's side) is said to be hidden
        assert_eq!(told(&mut unseen, &world, &old, 200), [(4, Outcome::Hidden)]);
        // and nothing is in reach of a bot that looks at the sky
        let up = azalea::entity::LookDirection::new(0.0, -20.0);
        assert!(targets(&world, eye, up, 3.0, Action::Dig).is_empty());

        // the control loop does this every tick a viewer drives, not at the map's own pace
        let src = include_str!("bots.rs");
        let turn = &src[src.find("            if driven {").unwrap()..];
        let turn = &turn[..turn.find("} else {").unwrap()];
        assert!(turn.contains("reach_tick(&tile, bot, now);"));
        // and not after the borrow's end, when no new scene has come: what is watched is still told
        let reach = &src[src.find("fn reach_tick(").unwrap()..];
        let reach = &reach[..reach.find("\n}\n").unwrap()];
        assert!(reach.contains(
            "if tile.drive.lock().driving(now) {\n        let (cells, ground) = reread("
        ));
    }

    #[test]
    fn an_actions_outcome_is_sent_as_the_page_reads_it() {
        assert_eq!(
            drive::action_message(7, Action::Dig, Outcome::OutOfReach),
            serde_json::json!({"type": "action", "seq": 7, "action": "dig", "result": "out_of_reach"})
        );
    }
}
