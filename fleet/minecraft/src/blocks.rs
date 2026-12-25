//! The blocks of each column, for the page's 3D view: from the top block down to a little below
//! the ground, as runs of equal blocks. A view socket gets them when its first message asks for
//! them (`"blocks": true`), so a map read for its top blocks alone stays as small as it was.
//! While no such socket is open nothing here is held or read: [`Blocks`] is then a count of zero.
//!
//! A column's runs go down to where nothing more of it can be seen: its [`COVER`] first full
//! blocks in a row, or further, to where the lowest of the eight columns round it stops, so that
//! a cliff, a doorway in a tower and the room behind it are all there. The page takes the lowest
//! block for everything under it.

use crate::map::{Cell, Region};
use crate::palette::{self, MATERIALS};
use azalea::BlockPos;
use azalea::block::BlockState;
use azalea::core::position::{ChunkBlockPos, ChunkPos};
use azalea::world::{Chunk, World};
use base64::Engine;
use std::collections::HashMap;
use std::sync::OnceLock;

/// What the page draws apart from the 48 materials, beside them in the hello's `blocks`: a fence
/// or a door is not a cube, and two kinds of tree stand side by side.
pub const EXTRA: [&str; 15] = [
    "birch_log",
    "spruce_log",
    "birch_leaves",
    "spruce_leaves",
    "birch_planks",
    "spruce_planks",
    "stone_bricks",
    "bookshelf",
    "workbench",
    "furnace",
    "chest",
    "fence",
    "door",
    "pane",
    "torch",
];

/// Air's code in a run; a block's is its place in [`names`] plus one.
const AIR: u8 = 0;

/// The names the codes stand for, code 1 first.
pub fn names() -> Vec<&'static str> {
    MATERIALS.iter().chain(&EXTRA).copied().collect()
}

/// Full blocks in a row, from the top, that end what is seen of a column: a roof two thick still
/// has its room under it.
const COVER: i32 = 3;
/// A column's runs reach this far down at most, and are this many at most.
const MAX_DEPTH: i32 = 96;
const MAX_RUNS: usize = 24;
/// The largest map of runs that is sent, in bytes before base64, for each column of the region.
/// A world over it is sent without, and the page draws it from its top blocks.
const MAX_BYTES_A_COLUMN: usize = 8;
/// A change of more columns than one in this many of the region goes out as a whole map.
const DELTA_SHARE: usize = 8;
/// Every map read, one row in this many is read again whatever the server said of it.
const REFRESH: usize = 64;

/// The code of the block named `name` (its registry name, without the namespace).
fn code_of(name: &str) -> u8 {
    if name == "air" || name.ends_with("_air") || name == "light" || name == "barrier" {
        return AIR;
    }
    let extra = |n: &str| (MATERIALS.len() + EXTRA.iter().position(|e| *e == n).unwrap()) as u8 + 1;
    let has = |s: &str| name.contains(s);
    let wood = |oak: u8, birch: &str, spruce: &str| {
        if has("birch") {
            extra(birch)
        } else if has("spruce") || has("dark_oak") {
            extra(spruce)
        } else {
            oak
        }
    };
    let as_is = |m: &str| palette::index(m) + 1;
    match name {
        "bookshelf" | "chiseled_bookshelf" => return extra("bookshelf"),
        "crafting_table" | "cartography_table" | "smithing_table" | "fletching_table" | "loom"
        | "barrel" | "composter" => return extra("workbench"),
        "furnace" | "smoker" | "blast_furnace" => return extra("furnace"),
        "chest" | "trapped_chest" | "ender_chest" => return extra("chest"),
        "iron_bars" => return extra("pane"),
        _ => {}
    }
    if name.ends_with("torch") || has("lantern") && name != "sea_lantern" {
        return extra("torch");
    }
    if name.ends_with("_fence") || name.ends_with("_fence_gate") {
        return extra("fence");
    }
    if name.ends_with("_door") {
        return extra("door");
    }
    if name.ends_with("glass_pane") {
        return extra("pane");
    }
    if name.ends_with("stone_bricks") || name.starts_with("stone_brick") {
        return extra("stone_bricks");
    }
    if name.ends_with("_leaves") {
        return wood(as_is("leaves"), "birch_leaves", "spruce_leaves");
    }
    // Stairs, slabs and the like are blocks of what they are made of.
    let base = [
        "_stairs",
        "_slab",
        "_wall",
        "_trapdoor",
        "_pressure_plate",
        "_button",
    ]
    .iter()
    .find_map(|s| name.strip_suffix(s));
    const WOODS: [&str; 9] = [
        "oak", "dark_oak", "pale_oak", "birch", "spruce", "jungle", "acacia", "mangrove", "cherry",
    ];
    if name.ends_with("_planks") || base.is_some_and(|b| WOODS.contains(&b)) {
        return wood(as_is("planks"), "birch_planks", "spruce_planks");
    }
    if name.ends_with("_log") || name.ends_with("_wood") {
        return wood(as_is("wood"), "birch_log", "spruce_log");
    }
    if let Some(dye) = name.strip_suffix("_bed") {
        return palette::material(&format!("{dye}_wool")) + 1;
    }
    palette::material(base.unwrap_or(name)) + 1
}

/// Each block state's code. Built once, by the first socket that asks for blocks.
fn codes() -> &'static [u8] {
    static CODES: OnceLock<Vec<u8>> = OnceLock::new();
    CODES.get_or_init(|| {
        let mut last = ("", AIR);
        (0..=BlockState::MAX_STATE)
            .map(|id| {
                let state = BlockState::try_from(id).unwrap_or(BlockState::AIR);
                let kind: azalea::registry::builtin::BlockKind = state.into();
                let name = kind.to_str();
                let name = name.strip_prefix("minecraft:").unwrap_or(name);
                // a block's states stand beside each other
                if name != last.0 {
                    last = (name, code_of(name));
                }
                last.1
            })
            .collect()
    })
}

/// Whether nothing is seen past a block of each code: it fills its place and has no holes.
fn full(code: u8) -> bool {
    static FULL: OnceLock<[bool; 256]> = OnceLock::new();
    FULL.get_or_init(|| {
        let mut full = [false; 256];
        for (i, name) in names().into_iter().enumerate() {
            full[i + 1] = !matches!(
                name,
                "unknown"
                    | "water"
                    | "leaves"
                    | "plant"
                    | "flower"
                    | "crop"
                    | "glass"
                    | "birch_leaves"
                    | "spruce_leaves"
                    | "fence"
                    | "door"
                    | "pane"
                    | "torch"
            );
        }
        full
    })[code as usize]
}

/// The world's blocks by code, a column at a time.
struct Reader<'a> {
    world: &'a World,
    codes: &'static [u8],
    min_y: i32,
}

impl<'a> Reader<'a> {
    fn new(world: &'a World) -> Self {
        Reader {
            world,
            codes: codes(),
            min_y: world.chunks.min_y(),
        }
    }

    /// `f` of the column at block (x, z), given the code of its block at each y; `None` when its
    /// chunk is not loaded.
    fn column<T>(
        &self,
        x: i32,
        z: i32,
        f: impl FnOnce(&dyn Fn(i32) -> Option<u8>) -> T,
    ) -> Option<T> {
        let cp = ChunkPos::new(x.div_euclid(16), z.div_euclid(16));
        let chunk = self.world.chunks.get(&cp)?;
        let chunk: &Chunk = &chunk.read();
        let (lx, lz) = (x.rem_euclid(16) as u8, z.rem_euclid(16) as u8);
        Some(f(&|y| {
            if y < self.min_y {
                return None;
            }
            let s = chunk.get_block_state(&ChunkBlockPos::new(lx, y, lz), self.min_y)?;
            Some(self.codes[s.id() as usize])
        }))
    }
}

/// How far down a column is seen by itself: the lowest of its first [`COVER`] full blocks in a
/// row from `top` down.
fn surface(at: &dyn Fn(i32) -> Option<u8>, top: i32) -> i32 {
    let mut solid = 0;
    let mut y = top;
    while let Some(c) = at(y) {
        solid = if full(c) { solid + 1 } else { 0 };
        if solid == COVER || top - y + 1 >= MAX_DEPTH {
            return y;
        }
        y -= 1;
    }
    y + 1
}

/// The runs from `top` down to `floor`: a code and a length each. They end with a block, not air.
fn runs(at: &dyn Fn(i32) -> Option<u8>, top: i32, floor: i32) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(8);
    for y in (floor.max(top - MAX_DEPTH + 1)..=top).rev() {
        let Some(c) = at(y) else { break };
        let n = out.len();
        if n > 0 && out[n - 2] == c {
            out[n - 1] += 1;
        } else if n == MAX_RUNS * 2 {
            break;
        } else {
            out.extend([c, 1]);
        }
    }
    while out.len() >= 2 && out[out.len() - 2] == AIR {
        out.truncate(out.len() - 2);
    }
    out
}

/// A column's runs as far as the map knows them, for one whose chunk is not loaded: its top block
/// (all of the way down where it is water), and its ground.
pub fn known(top: Cell, ground: Cell) -> Vec<u8> {
    if top == Cell::default() {
        return vec![];
    }
    let code = |c: Cell| c.material + 1;
    let mut out = vec![code(top), 1];
    let gap = top.height.saturating_sub(ground.height).saturating_sub(1);
    if top == ground {
        out[1] = COVER as u8;
        return out;
    }
    if top.material == palette::index("water") {
        out[1] += gap;
    } else if gap > 0 {
        out.extend([AIR, gap]);
    }
    out.extend([code(ground), COVER as u8]);
    out
}

fn hash(runs: &[u8]) -> u64 {
    runs.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// A `delta`'s columns: each its index, then its runs.
pub type Changed = Vec<(u32, Vec<u8>)>;

/// What was last sent of the region's columns: enough to tell which of them changed.
struct Watch {
    region: Region,
    /// Each column's `surface`; `i32::MAX` for one that is not loaded.
    floors: Vec<i32>,
    /// The runs each column was last sent with; `None` when the sockets hold different ones.
    sent: Vec<Option<u64>>,
    /// Columns the server gave a block of, and how many more map reads look at them: the packet
    /// is heard before the client's world has the block.
    touched: HashMap<u32, u8>,
    /// As `touched`, for every column: what the server said before anyone listened.
    fresh: u8,
}

impl Watch {
    fn index(&self, x: i32, z: i32) -> Option<usize> {
        let (i, j) = (x - self.region.x0, z - self.region.z0);
        let (w, h) = (self.region.w as i32, self.region.h as i32);
        (i >= 0 && j >= 0 && i < w && j < h).then(|| (j * w + i) as usize)
    }

    fn place(&self, i: usize) -> (i32, i32) {
        let w = self.region.w as usize;
        (
            self.region.x0 + (i % w) as i32,
            self.region.z0 + (i / w) as i32,
        )
    }

    /// The columns round `i` and `i` itself.
    fn round(&self, i: usize) -> impl Iterator<Item = usize> + use<> {
        let (w, h) = (self.region.w as i32, self.region.h as i32);
        let (x, z) = (i as i32 % w, i as i32 / w);
        (-1..=1)
            .flat_map(move |dz| (-1..=1).map(move |dx| (x + dx, z + dz)))
            .filter(move |&(x, z)| x >= 0 && z >= 0 && x < w && z < h)
            .map(move |(x, z)| (z * w + x) as usize)
    }

    /// Column `i`'s runs, from the top block the map has for it (`top`, as `y`); `None` when its
    /// chunk is not loaded.
    fn runs(&self, r: &Reader, i: usize, top: Option<i32>) -> Option<Vec<u8>> {
        let (top, (x, z)) = (top?, self.place(i));
        let floor = self.round(i).map(|j| self.floors[j]).min().unwrap_or(top);
        r.column(x, z, |at| runs(at, top, floor.min(self.floors[i])))
    }

    fn floor(&self, r: &Reader, i: usize, top: Option<i32>) -> Option<i32> {
        let (top, (x, z)) = (top?, self.place(i));
        r.column(x, z, |at| surface(at, top))
    }
}

/// The runs of a region, kept only while a socket that asked for them is open.
#[derive(Default)]
pub struct Blocks {
    viewers: usize,
    watch: Option<Watch>,
}

impl Blocks {
    pub fn join(&mut self) {
        self.viewers += 1;
    }

    pub fn leave(&mut self) {
        self.viewers -= 1;
        if self.viewers == 0 {
            self.watch = None;
        }
    }

    /// Whether a socket that asked for blocks is open.
    pub fn wanted(&self) -> bool {
        self.viewers > 0
    }

    /// Whether a socket holds blocks, so that their changes are to be sent.
    pub fn watched(&self) -> bool {
        self.watch.is_some()
    }

    /// The server gave the state of the block at `pos`: its column is read again.
    pub fn touch(&mut self, pos: BlockPos) {
        if let Some(w) = &mut self.watch
            && let Some(i) = w.index(pos.x, pos.z)
        {
            w.touched.insert(i as u32, 2);
        }
    }

    /// Every column's runs, for a socket that has just joined or fell behind, as a `map` carries
    /// them; `None` for a world too large to send. `top` is the y of a column's top block, `None`
    /// for one not read yet, and `known` the runs of one whose chunk is not loaded.
    pub fn whole(
        &mut self,
        world: &World,
        region: Region,
        top: impl Fn(usize) -> Option<i32>,
        known: impl Fn(usize) -> Vec<u8>,
    ) -> Option<String> {
        let r = Reader::new(world);
        let mut w = Watch {
            region,
            floors: vec![i32::MAX; region.len()],
            sent: vec![None; region.len()],
            touched: HashMap::new(),
            fresh: 2,
        };
        w.floors = (0..region.len())
            .map(|i| w.floor(&r, i, top(i)).unwrap_or(i32::MAX))
            .collect();
        let all: Vec<Vec<u8>> = (0..region.len())
            .map(|i| w.runs(&r, i, top(i)).unwrap_or_else(|| known(i)))
            .collect();
        match &mut self.watch {
            // The sockets already open count from what they were sent, not from this one's map.
            // Where the two differ the column goes to them all at the next read, though it be
            // as it was sent before.
            Some(kept) if kept.region == region => {
                for (i, c) in all.iter().enumerate() {
                    if kept.sent[i] != Some(hash(c)) {
                        kept.sent[i] = None;
                        kept.touched.insert(i as u32, 2);
                    }
                }
            }
            _ if self.viewers > 0 => {
                w.sent = all.iter().map(|c| Some(hash(c))).collect();
                self.watch = Some(w);
            }
            _ => {}
        }
        encode(&all)
    }

    /// The columns whose runs changed since they were last sent. Read again are `moved` (their
    /// top blocks changed), those the server gave a block of, and with `tick`, on a map read, a
    /// row in [`REFRESH`]. A column whose chunk is not loaded stays as it was sent.
    pub fn changes(
        &mut self,
        world: &World,
        moved: impl IntoIterator<Item = usize>,
        tick: Option<u64>,
        top: impl Fn(usize) -> Option<i32>,
    ) -> Changed {
        let Some(w) = &mut self.watch else {
            return vec![];
        };
        let mut look: std::collections::BTreeSet<usize> = moved.into_iter().collect();
        look.extend(w.touched.keys().map(|&i| i as usize));
        if let Some(t) = tick {
            if w.fresh > 0 {
                w.fresh -= 1;
                look.extend(0..w.region.len());
            }
            w.touched.retain(|_, left| {
                *left -= 1;
                *left > 0
            });
            let side = w.region.w as usize;
            for z in (0..w.region.h as usize).filter(|z| z % REFRESH == t as usize % REFRESH) {
                look.extend(z * side..(z + 1) * side);
            }
        }
        if look.is_empty() {
            return vec![];
        }
        let r = Reader::new(world);
        let mut again = look.clone();
        for &i in &look {
            if let Some(floor) = w.floor(&r, i, top(i))
                && floor != w.floors[i]
            {
                w.floors[i] = floor;
                again.extend(w.round(i));
            }
        }
        let mut out = vec![];
        for i in again {
            let Some(runs) = w.runs(&r, i, top(i)) else {
                continue;
            };
            let h = Some(hash(&runs));
            if h != w.sent[i] {
                w.sent[i] = h;
                out.push((i as u32, runs));
            }
        }
        out
    }
}

/// Whether so many columns of `region` changed that a whole map says it in less.
pub fn is_most(changed: &Changed, region: Region) -> bool {
    changed.len() > region.len() / DELTA_SHARE
}

/// `delta.blocks`: `[index, code, length, code, length, ...]` a column.
pub fn delta(changed: &Changed) -> serde_json::Value {
    changed
        .iter()
        .map(|(i, runs)| {
            std::iter::once(*i)
                .chain(runs.iter().map(|&b| b as u32))
                .collect::<Vec<u32>>()
        })
        .collect::<Vec<_>>()
        .into()
}

fn put(out: &mut Vec<u8>, mut n: usize) {
    while n >= 128 {
        out.push(n as u8 & 127 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

/// `map.blocks`, before base64: how many different columns there are, then each of them (how many
/// runs, then a code and a length each), the commonest first, then for every column of the region
/// which one it is. The counts and the places are little-endian base 128.
fn encode(columns: &[Vec<u8>]) -> Option<String> {
    let mut seen: HashMap<&[u8], usize> = HashMap::new();
    for c in columns {
        *seen.entry(c).or_default() += 1;
    }
    let mut table: Vec<(&[u8], usize)> = seen.iter().map(|(c, n)| (*c, *n)).collect();
    table.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let mut out = Vec::with_capacity(columns.len() * 2);
    put(&mut out, table.len());
    for (i, (c, _)) in table.iter().enumerate() {
        out.push((c.len() / 2) as u8);
        out.extend_from_slice(c);
        seen.insert(c, i);
    }
    for c in columns {
        put(&mut out, seen[c.as_slice()]);
    }
    (out.len() <= columns.len() * MAX_BYTES_A_COLUMN)
        .then(|| base64::engine::general_purpose::STANDARD.encode(out))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use azalea::core::heightmap_kind::HeightmapKind;
    use azalea::registry::builtin::BlockKind;
    use azalea::world::heightmap::Heightmap;
    use parking_lot::RwLock;
    use std::sync::Arc;

    pub const REGION: Region = Region {
        x0: 0,
        z0: 0,
        w: 16,
        h: 16,
    };

    /// One chunk of stone from y 0 to 64 (the world keeps chunks weakly: hold it).
    pub fn stone() -> (World, Arc<RwLock<Chunk>>) {
        let mut chunk = Chunk {
            sections: vec![Default::default(); 16].into(),
            heightmaps: Default::default(),
        };
        let kind = HeightmapKind::WorldSurface;
        chunk
            .heightmaps
            .insert(kind, Heightmap::new(kind, 256, 0, vec![0; 37].into()));
        let mut world = World::default();
        world.chunks = azalea::world::ChunkStorage::new(256, 0);
        let chunk = world.chunks.upsert(ChunkPos::new(0, 0), chunk);
        for i in 0..256 {
            for y in 0..=64 {
                put_block(&world, i % 16, y, i / 16, BlockKind::Stone);
            }
        }
        (world, chunk)
    }

    fn put_block(world: &World, x: i32, y: i32, z: i32, kind: BlockKind) {
        world.set_block_state(BlockPos::new(x, y, z), kind.into());
    }

    /// The y of a column's top block, as the map has it.
    fn top(world: &World) -> impl Fn(usize) -> Option<i32> {
        |i| {
            let (x, z) = (i as i32 % 16, i as i32 / 16);
            (0..256).rev().find(|&y| {
                world
                    .get_block_state(BlockPos::new(x, y, z))
                    .is_some_and(|s| !s.is_air())
            })
        }
    }

    /// The runs of each of the `columns` columns in a `map`'s `blocks`.
    pub fn decode(blocks: &str, columns: usize) -> Vec<Vec<u8>> {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(blocks)
            .unwrap();
        let mut at = 0;
        let mut n = || {
            let (mut n, mut shift) = (0usize, 0);
            loop {
                let b = raw[at];
                at += 1;
                n |= ((b & 127) as usize) << shift;
                shift += 7;
                if b < 128 {
                    return n;
                }
            }
        };
        let table: Vec<Vec<u8>> = (0..n())
            .map(|_| (0..n() * 2).map(|_| n() as u8).collect())
            .collect();
        let columns: Vec<usize> = (0..columns).map(|_| n()).collect();
        assert_eq!(at, raw.len(), "nothing left over");
        columns.into_iter().map(|c| table[c].clone()).collect()
    }

    /// Column (x, z) of a `map`'s `blocks`, as names and lengths.
    fn read(blocks: &str, x: usize, z: usize) -> Vec<(String, u8)> {
        said(&decode(blocks, REGION.len())[z * 16 + x])
    }

    fn said(runs: &[u8]) -> Vec<(String, u8)> {
        let name = |c: u8| {
            if c == 0 {
                "air"
            } else {
                names()[c as usize - 1]
            }
        };
        runs.chunks(2)
            .map(|r| (name(r[0]).to_string(), r[1]))
            .collect()
    }

    fn list(want: &[(&str, u8)]) -> Vec<(String, u8)> {
        want.iter().map(|(n, k)| (n.to_string(), *k)).collect()
    }

    #[test]
    fn every_block_state_has_a_code_and_only_what_is_not_seen_is_air() {
        let n = names();
        assert!(n.len() < 128, "a code is one byte of the encoding");
        assert_eq!(
            n.iter().collect::<std::collections::HashSet<_>>().len(),
            n.len()
        );
        let unseen = ["air", "cave_air", "void_air", "light", "barrier"];
        for (id, code) in codes().iter().enumerate() {
            let kind: BlockKind = BlockState::try_from(id as u16).unwrap().into();
            let name = kind.to_str();
            let name = name.strip_prefix("minecraft:").unwrap_or(name);
            assert!(*code as usize <= n.len(), "{name}");
            assert_eq!(*code == AIR, unseen.contains(&name), "{name}");
        }
        for (block, want) in [
            ("oak_log", "wood"),
            ("birch_log", "birch_log"),
            ("stripped_spruce_wood", "spruce_log"),
            ("dark_oak_leaves", "spruce_leaves"),
            ("oak_stairs", "planks"),
            ("spruce_slab", "spruce_planks"),
            ("cobblestone_wall", "cobblestone"),
            ("oak_fence_gate", "fence"),
            ("mossy_stone_bricks", "stone_bricks"),
            ("wall_torch", "torch"),
            ("sea_lantern", "glow"),
            ("red_bed", "red"),
            ("glass_pane", "pane"),
            ("iron_door", "door"),
            ("wheat", "crop"),
        ] {
            assert_eq!(n[code_of(block) as usize - 1], want, "{block}");
        }
    }

    #[test]
    fn a_house_is_sent_with_the_room_under_its_roof_and_the_ground_only_as_deep_as_it_shows() {
        let (world, _hold) = stone();
        // a wall with a door in it at (4, 4), a room at (5, 4), a roof one thick over both
        for y in 65..=67 {
            put_block(&world, 4, y, 4, BlockKind::OakPlanks);
        }
        put_block(&world, 4, 65, 4, BlockKind::OakDoor);
        put_block(&world, 4, 66, 4, BlockKind::OakDoor);
        put_block(&world, 5, 65, 4, BlockKind::CraftingTable);
        for x in 4..=5 {
            put_block(&world, x, 68, 4, BlockKind::Bricks);
        }
        let mut b = Blocks::default();
        b.join();
        let all = b.whole(&world, REGION, top(&world), |_| vec![]).unwrap();
        let wall = [("brick", 1), ("planks", 1), ("door", 2), ("stone", 3)];
        assert_eq!(read(&all, 4, 4), list(&wall));
        let room = [("brick", 1), ("air", 2), ("workbench", 1), ("stone", 3)];
        assert_eq!(read(&all, 5, 4), list(&room));
        assert_eq!(read(&all, 12, 12), list(&[("stone", 3)]));
        // a tower's own first blocks hide the rest of it, but its foot is seen from beside it
        for y in 65..=80 {
            put_block(&world, 10, y, 10, BlockKind::RedWool);
        }
        let all = b.whole(&world, REGION, top(&world), |_| vec![]).unwrap();
        assert_eq!(read(&all, 10, 10), list(&[("red", 16), ("stone", 3)]));
    }

    #[test]
    fn a_column_of_many_layers_is_cut_and_a_world_too_large_is_not_sent() {
        let (world, _hold) = stone();
        for y in 65..=200 {
            let kind = if y % 2 == 0 {
                BlockKind::Glass
            } else {
                BlockKind::Torch
            };
            put_block(&world, 3, y, 3, kind);
        }
        let mut b = Blocks::default();
        let all = b.whole(&world, REGION, top(&world), |_| vec![]).unwrap();
        assert_eq!(read(&all, 3, 3).len(), MAX_RUNS);
        for y in 65..=200 {
            put_block(&world, 3, y, 3, BlockKind::Glass);
        }
        let all = b.whole(&world, REGION, top(&world), |_| vec![]).unwrap();
        assert_eq!(read(&all, 3, 3), list(&[("glass", MAX_DEPTH as u8)]));
        // every column different, and long
        let odd: Vec<Vec<u8>> = (0..=255u8)
            .map(|i| vec![1, i, 2, 3, 4, 5, 6, 7, 8, 9])
            .collect();
        assert_eq!(encode(&odd), None);
        assert!(encode(&vec![vec![1, 1]; 256]).unwrap().len() < 400);
    }

    /// A block dug where the ground is the same all the way down: the column reads as it did
    /// before once the map has its new top, but a socket that joined between the two was sent it
    /// with the hole at its top.
    #[test]
    fn a_socket_that_joins_between_a_dig_and_the_next_read_is_sent_the_column_again() {
        let (world, _hold) = stone();
        let mut b = Blocks::default();
        b.join();
        let old = b.whole(&world, REGION, top(&world), |_| vec![]).unwrap();
        for _ in 0..2 {
            assert!(b.changes(&world, [], Some(63), top(&world)).is_empty());
        }
        let before = |_| Some(64);
        put_block(&world, 8, 64, 8, BlockKind::Air);
        b.join();
        let new = b.whole(&world, REGION, before, |_| vec![]).unwrap();
        assert_eq!(read(&old, 8, 8), list(&[("stone", 3)]));
        assert_eq!(read(&new, 8, 8), list(&[("air", 1), ("stone", 3)]));
        // the next read: the map has the column's new top
        let mut pages = [old, new].map(|m| decode(&m, REGION.len()));
        for (i, runs) in b.changes(&world, [8 * 16 + 8], Some(63), top(&world)) {
            for page in &mut pages {
                page[i as usize] = runs.clone();
            }
        }
        let after = Blocks::default().whole(&world, REGION, top(&world), |_| vec![]);
        let after = decode(&after.unwrap(), REGION.len());
        for (page, who) in pages.iter().zip(["watched before", "joined between"]) {
            assert_eq!(page[8 * 16 + 8], after[8 * 16 + 8], "{who}");
            assert!(*page == after, "{who}");
        }
        assert!(b.changes(&world, [], Some(63), top(&world)).is_empty());
    }

    #[test]
    fn a_change_under_a_roof_is_sent_once_to_whoever_watches_and_costs_nothing_when_nobody_does() {
        let (world, _hold) = stone();
        for i in 0..256 {
            put_block(&world, i % 16, 68, i / 16, BlockKind::Bricks);
        }
        let mut b = Blocks::default();
        b.touch(BlockPos::new(2, 65, 2));
        assert!(b.changes(&world, [], Some(5), top(&world)).is_empty());
        assert!(b.watch.is_none());
        b.join();
        b.whole(&world, REGION, top(&world), |_| vec![]).unwrap();
        // what was said before anyone listened is looked for on the first two reads
        put_block(&world, 9, 65, 9, BlockKind::Furnace);
        let c = b.changes(&world, [], Some(5), top(&world));
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].0, 9 * 16 + 9);
        assert_eq!(
            said(&c[0].1),
            list(&[("brick", 1), ("air", 2), ("furnace", 1), ("stone", 3)])
        );
        assert!(
            b.changes(&world, [], Some(5), top(&world)).is_empty(),
            "once"
        );
        // then a block the server gave is looked at, though the top of its column is the same
        put_block(&world, 2, 65, 2, BlockKind::Chest);
        assert!(
            b.changes(&world, [], Some(5), top(&world)).is_empty(),
            "not said by the server yet"
        );
        b.touch(BlockPos::new(2, 65, 2));
        b.touch(BlockPos::new(-1, 65, 2));
        let c = b.changes(&world, [], Some(5), top(&world));
        assert_eq!(c.iter().map(|c| c.0).collect::<Vec<_>>(), [2 * 16 + 2]);
        assert_eq!(delta(&c)[0][0], 34);
        // a hole dug beside a column shows more of it
        for y in 58..=68 {
            put_block(&world, 7, y, 7, BlockKind::Air);
        }
        let c = b.changes(&world, [7 * 16 + 7], Some(5), top(&world));
        assert_eq!(c.len(), 9);
        assert!(!is_most(&c, REGION) && is_most(&vec![(0, vec![]); 33], REGION));
        // a row is read again in its turn, whatever was said
        put_block(&world, 1, 65, 3, BlockKind::Chest);
        assert!(b.changes(&world, [], Some(2), top(&world)).is_empty());
        assert_eq!(
            b.changes(&world, [], Some(REFRESH as u64 + 3), top(&world))
                .len(),
            1
        );
        b.leave();
        assert!(b.watch.is_none());
    }
}
