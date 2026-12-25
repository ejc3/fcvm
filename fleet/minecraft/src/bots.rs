//! The tile's bots (azalea): they join the server, walk about the dry land of the map's region
//! and build walls, the outlines of houses and towers of their own colour (`plan`), and the
//! first of them is the one a viewer drives when they take the tile over. Their shared view of
//! the world is what the map is read from.

use crate::blocks;
use crate::drive::{self, Action, Aim, Key, Outcome, Watch};
use crate::map::{self, Cell, Grid, Region};
use crate::palette;
use crate::plan::{self, Shape, Step};
use crate::tile::{Player, Tile, unix_ms};
use azalea::block::BlockState;
use azalea::pathfinder::PathfinderClientExt;
use azalea::pathfinder::goals::XZGoal;
use azalea::prelude::*;
use azalea::protocol::address::ResolvedAddr;
use azalea::protocol::packets::game::ClientboundGamePacket;
use azalea::swarm::prelude::*;
use azalea::{BlockPos, WalkDirection};
use rand::{Rng, SeedableRng};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// The wool each bot builds with, by bot number.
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
        Event::Spawn => {
            give_wool(&bot, state.n);
            let mut t = tile.times.lock();
            let spawned = tile
                .bots
                .lock()
                .iter()
                .flatten()
                .filter(|c| c.logged_in())
                .count();
            if spawned >= tile.cfg.bots && t.bots_spawned.is_none() {
                t.bots_spawned = Some(unix_ms());
            }
        }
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
        Event::Disconnect(_) if state.n == 0 => {
            tile.drive.lock().keys.clear();
        }
        _ => {}
    }
    Ok(())
}

/// A stack of the bot's wool in its first hotbar slot (the servers run in creative mode).
fn give_wool(bot: &Client, n: usize) {
    use azalea::inventory::ItemStack;
    use azalea::protocol::packets::game::ServerboundSetCreativeModeSlot;
    use azalea::registry::builtin::ItemKind;
    let item = match COLORS[n % COLORS.len()] {
        "red" => ItemKind::RedWool,
        "blue" => ItemKind::BlueWool,
        "yellow" => ItemKind::YellowWool,
        "lime" => ItemKind::LimeWool,
        "magenta" => ItemKind::MagentaWool,
        "orange" => ItemKind::OrangeWool,
        "cyan" => ItemKind::CyanWool,
        _ => ItemKind::PurpleWool,
    };
    bot.write_packet(ServerboundSetCreativeModeSlot {
        slot_num: 36,
        item_stack: ItemStack::new(item, 64),
    });
    bot.set_selected_hotbar_slot(0);
}

/// What a bot that nobody drives is doing.
#[derive(Debug, Clone)]
enum Pilot {
    /// Walking to a column.
    Walk { x: i32, z: i32, until: u64 },
    /// In the water: swimming straight for a dry column (up, and forward) until it stands on
    /// land or the time runs out.
    Swim { x: i32, z: i32, until: u64 },
    /// Building: the columns left to raise, the one it is on, and its progress there.
    Build {
        steps: Vec<Step>,
        at: usize,
        /// Walking to the column's standing place until this time; 0 when not yet sent there.
        walk_until: u64,
        /// Blocks tried on this column.
        tries: u32,
        next: u64,
    },
    /// Standing until `until`. `near`: the next walk is a short one (a bot just restored or
    /// forked builds at once, so a copy and its source differ within seconds).
    Idle { until: u64, near: bool },
}

/// How far a walk goes: across the map, or a few columns for a bot that has just been reseeded.
const WALK_REACH: i32 = 28;
const NEAR_REACH: i32 = 6;
/// A bot places a block on a column no further than this from its eyes (the server refuses a
/// block out of reach).
const REACH: f64 = 4.0;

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
            pilots.iter_mut().for_each(|p| {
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
                pilots[n] = Pilot::Idle {
                    until: now + 2_000,
                    near: false,
                };
            } else {
                fly(&tile, bot, &mut pilots[n], region, &mut rng, now);
            }
        }
        if n_tick.is_multiple_of(2) {
            map_tick(&tile, &first, region, n_tick / 2);
        }
        status_tick(&tile, &bots, now);
    }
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
        Action::Place => bot.start_use_item(),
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
        let moved = cells.iter().map(|c| c[0] as usize);
        let blocks = tile
            .blocks
            .lock()
            .changes(&world, moved, None, |i| g.top(i));
        let shown = !cells.is_empty() || !ground.is_empty();
        if shown || !blocks.is_empty() {
            let seq = tile.map_seq.fetch_add(1, Ordering::Relaxed) + 1;
            let d = map::delta_message(&cells, &ground, seq);
            let b = (!blocks.is_empty()).then(|| map::with_blocks(d.clone(), &blocks));
            tile.tell(shown.then_some(&d), b.as_ref());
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
    if !palette::is_cover(material) {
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
            let m = palette::material(block_name(s));
            ground = Cell::new(m, below);
            if !palette::is_cover(m) {
                break;
            }
        }
        below -= 1;
    }
    Some((top, ground, name, y))
}

/// The y of a column's highest non-air block.
fn top_y(world: &azalea::world::World, x: i32, z: i32) -> Option<i32> {
    column(world, x, z, None).map(|c| c.3)
}

fn block_name(s: azalea::block::BlockState) -> &'static str {
    let k: azalea::registry::builtin::BlockKind = s.into();
    k.to_str()
}

/// A build carried on from its column `at`, not before `next`.
fn build_from(steps: &[Step], at: usize, next: u64) -> Pilot {
    Pilot::Build {
        steps: steps.to_vec(),
        at,
        walk_until: 0,
        tries: 0,
        next,
    }
}

/// The column a bot stands in.
fn column_of(bot: &Client) -> Option<(i32, i32)> {
    let p = bot.position().ok()?;
    Some((p.x.floor() as i32, p.z.floor() as i32))
}

fn near(bot: &Client, x: i32, z: i32, within: f64) -> bool {
    bot.position().is_ok_and(|q| {
        (q.x - x as f64 - 0.5).abs() < within && (q.z - z as f64 - 0.5).abs() < within
    })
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

fn fly(tile: &Tile, bot: &Client, p: &mut Pilot, region: Region, rng: &mut impl Rng, now: u64) {
    let _ = region;
    match p.clone() {
        Pilot::Idle { until, near: short } if now >= until => {
            let Some((x, z)) = column_of(bot) else { return };
            let grid = tile.grid.read();
            let Some(grid) = grid.as_ref() else { return };
            // A bot in the water leaves it before anything else: half the time it swims
            // straight for the nearest shore, half the time the pathfinder takes it there (one
            // gets it out where the other is stuck). The shore is looked for once.
            let wet = plan::in_water(grid, x, z);
            let shore = if wet {
                plan::nearest_land(grid, x, z, 64)
            } else {
                None
            };
            if let Some((tx, tz)) = shore
                && rng.random::<bool>()
            {
                bot.stop_pathfinding();
                *p = Pilot::Swim {
                    x: tx,
                    z: tz,
                    until: now + 8_000,
                };
                return;
            }
            let target = if wet {
                shore
            } else {
                let reach = if short { NEAR_REACH } else { WALK_REACH };
                let picks: Vec<(i32, i32)> = (0..24)
                    .map(|_| {
                        (
                            rng.random_range(-reach..=reach),
                            rng.random_range(-reach..=reach),
                        )
                    })
                    .collect();
                plan::walk_target(grid, x, z, reach, &picks)
            };
            match target {
                Some((tx, tz)) if (tx, tz) != (x, z) => {
                    bot.start_goto(XZGoal { x: tx, z: tz });
                    *p = Pilot::Walk {
                        x: tx,
                        z: tz,
                        until: now + 25_000,
                    };
                }
                // Already there: build where it stands.
                Some(_) => *p = Pilot::Walk { x, z, until: now },
                // Nothing dry in reach (the map still loading, a region of water, a driven bot
                // far outside the map): look again in a while, not at the next tick.
                None => *p = after_miss(now, short),
            }
        }
        Pilot::Idle { .. } => {}
        Pilot::Swim { x, z, until } => {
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
            // Head for the shore at eye level; holding jump in water is swimming up.
            let eye = bot.position().map_or(64, |q| q.y.floor() as i32 + 1);
            bot.look_at(BlockPos::new(x, eye, z).center());
            bot.walk(WalkDirection::Forward);
            let _ = bot.set_jumping(true);
        }
        Pilot::Walk { x, z, until } => {
            if !(near(bot, x, z, 2.0) || now >= until || bot.is_goto_target_reached()) {
                return;
            }
            bot.stop_pathfinding();
            let Some((bx, bz)) = column_of(bot) else {
                return;
            };
            let grid = tile.grid.read();
            let Some(grid) = grid.as_ref() else { return };
            if plan::land(grid, bx, bz).is_none() {
                // The walk ended in the water or on a tree: go on to dry ground at once.
                *p = Pilot::Idle {
                    until: now,
                    near: false,
                };
                return;
            }
            // Mostly walls and houses; the first shape that has a column to raise here.
            let dir = rng.random_range(0..4usize);
            let first = match rng.random_range(0..10u32) {
                0..=3 => Shape::Wall,
                4..=7 => Shape::House,
                _ => Shape::Tower,
            };
            let steps = [first, Shape::Wall, Shape::Tower]
                .into_iter()
                .map(|shape| {
                    let (len, rise) = match shape {
                        Shape::Wall => (rng.random_range(4..=7), 2),
                        Shape::House => (rng.random_range(4..=5), 2),
                        Shape::Tower => (1, plan::MAX_RISE),
                    };
                    plan::plan(shape, grid, bx, bz, dir, len, rise)
                })
                .find(|s| !s.is_empty());
            *p = match steps {
                Some(steps) => Pilot::Build {
                    steps,
                    at: 0,
                    walk_until: 0,
                    tries: 0,
                    next: now + 300,
                },
                None => Pilot::Idle {
                    until: now + 500,
                    near: false,
                },
            };
        }
        Pilot::Build {
            steps,
            at,
            walk_until,
            tries,
            next,
        } => {
            let Some(step) = steps.get(at).copied() else {
                *p = Pilot::Idle {
                    until: now + rng.random_range(500..2_500),
                    near: false,
                };
                return;
            };
            // Walk to the column's standing place first: straight there, a step or two over
            // level ground. The pathfinder is for the long walk: a search for every column
            // (and a block every 350 ms) took 7% more CPU at 256 servers, and the search shares
            // the guest's one CPU with the server.
            if !near(bot, step.stand.0, step.stand.1, 0.4) {
                if walk_until != 0 && now >= walk_until {
                    // It could not get there: leave this column out.
                    bot.walk(WalkDirection::None);
                    let _ = bot.set_jumping(false);
                    *p = build_from(&steps, at + 1, now);
                    return;
                }
                let Ok(q) = bot.position() else { return };
                let feet = q.y.floor() as i32;
                // Jump when the place is higher than where it stands.
                let up = tile.grid.read().as_ref().is_some_and(|g| {
                    plan::land(g, step.stand.0, step.stand.1).is_some_and(|y| y + 1 > feet)
                });
                bot.look_at(BlockPos::new(step.stand.0, feet + 1, step.stand.1).center());
                bot.walk(WalkDirection::Forward);
                let _ = bot.set_jumping(up);
                if walk_until == 0 {
                    *p = Pilot::Build {
                        steps,
                        at,
                        walk_until: now + 4_000,
                        tries,
                        next,
                    };
                }
                return;
            }
            if walk_until != 0 {
                bot.walk(WalkDirection::None);
                let _ = bot.set_jumping(false);
            }
            if now < next {
                return;
            }
            let Ok(world) = bot.world() else { return };
            let Some(y) = top_y(&world.read(), step.x, step.z) else {
                *p = build_from(&steps, at + 1, now);
                return;
            };
            // Raised to its height, or more blocks tried than it needs: the next column.
            if y >= step.top || tries > (plan::MAX_RISE as u32) + 2 {
                *p = build_from(&steps, at + 1, now + 300);
                return;
            }
            let block = BlockPos::new(step.x, y, step.z);
            let in_reach = bot
                .eye_position()
                .is_ok_and(|e| e.distance_to(block.center()) <= REACH);
            if in_reach {
                // Facing the column and looking far over it, so that the bot is not looking at
                // the block: the click is then on the block's top face, and the new block goes
                // on top of it (looking at its side would put the block beside it).
                bot.look_at(BlockPos::new(step.x, y + 40, step.z).center());
                bot.block_interact(block);
            }
            *p = Pilot::Build {
                steps,
                at,
                walk_until: 0,
                tries: tries + 1,
                next: now + 600,
            };
        }
    }
}

/// Every this many map reads, a row's ground is read again from the world whatever its top
/// blocks are: a block placed under a canopy or a lake changes the ground and not the top.
const GROUND_REFRESH: u64 = 16;

fn map_tick(tile: &Tile, bot: &Client, region: Region, tick: u64) {
    let Ok(shared) = bot.world() else { return };
    let world = shared.read();
    let mut g = Grid::new(region);
    let mut names: std::collections::BTreeMap<&'static str, u32> = Default::default();
    // What the map held: a column whose top block has not changed keeps its ground.
    let prev = tile.grid.read().clone().filter(|p| p.region == region);
    for j in 0..region.h as i32 {
        let fresh = j as u64 % GROUND_REFRESH == tick % GROUND_REFRESH;
        for i in 0..region.w as i32 {
            let at = (j * region.w as i32 + i) as usize;
            let was = prev
                .as_ref()
                .filter(|_| !fresh)
                .map(|p| (p.cells[at], p.ground[at]));
            if let Some((top, ground, name, _)) = column(&world, region.x0 + i, region.z0 + j, was)
            {
                *names.entry(name).or_default() += 1;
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
        .is_some_and(|w| Arc::ptr_eq(w, &shared))
    {
        *tile.world.write() = Some(shared.clone());
    }
    let mut top_blocks: Vec<(&'static str, u32)> = names.into_iter().collect();
    top_blocks.sort_by_key(|b| std::cmp::Reverse(b.1));
    top_blocks.truncate(16);
    *tile.top_blocks.lock() = top_blocks;
    let mut cur = tile.grid.write();
    let seq = tile.map_seq.fetch_add(1, Ordering::Relaxed) + 1;
    match cur.as_ref() {
        Some(old) if old.region == g.region => {
            let delta = old.delta_message(&g, seq);
            let moved = delta.iter().flat_map(|_| old.moved(&g));
            // Under the grid's lock: a socket that joins now reads this map or the one before,
            // and the changes from it.
            let mut runs = tile.blocks.lock();
            let changed = runs.changes(&world, moved, Some(tick), |i| g.top(i));
            let blocks = if blocks::is_most(&changed, region) {
                // a world too large to send as runs goes out as an older page has it
                let whole = runs.whole(&world, region, |i| g.top(i));
                Some(whole.map_or_else(|| g.map_message(seq), |b| g.blocks_message(seq, &b)))
            } else {
                (!changed.is_empty()).then(|| {
                    let d = delta.clone();
                    let d = d.unwrap_or_else(|| map::delta_message(&[], &[], seq));
                    map::with_blocks(d, &changed)
                })
            };
            if delta.is_some() || blocks.is_some() {
                tile.tell(delta.as_ref(), blocks.as_ref());
            }
        }
        _ => tile.send(&g.map_message(seq)),
    }
    drop(world);
    if g.known == g.cells.len() && tile.times.lock().map_ready.is_none() {
        tile.times.lock().map_ready = Some(unix_ms());
    }
    *cur = Some(g);
}

fn status_tick(tile: &Tile, bots: &[Option<Client>], now: u64) {
    let names: Vec<String> = (0..tile.cfg.bots).map(|n| name(tile, n)).collect();
    let mut players = Vec::new();
    if let Some(Some(b)) = bots
        .iter()
        .find(|b| b.as_ref().is_some_and(|c| c.logged_in()))
    {
        use azalea::ecs::prelude::With;
        use azalea::entity::{LookDirection, Position, metadata::Player as PlayerMarker};
        if let Ok(list) = b.tab_list() {
            let mut ecs = b.ecs.write();
            let mut q = ecs.query_filtered::<(&azalea::entity::EntityUuid, &Position, &LookDirection), With<PlayerMarker>>();
            let mut seen = std::collections::HashSet::new();
            for (uuid, pos, look) in q.iter(&ecs) {
                if !seen.insert(**uuid) {
                    continue;
                }
                let Some(info) = list.get(&**uuid) else {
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
                    yaw: look.y_rot(),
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
        let mut g = Grid::new(region);
        for i in 0..256 {
            let (top, ground, ..) = column(world, i % 16, i / 16, None).unwrap();
            g.cells[i as usize] = top;
            g.ground[i as usize] = ground;
        }
        g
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
