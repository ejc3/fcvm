//! What the bots build: small complete builds in natural materials (a cottage, a watchtower, a
//! well, a fence line, a path, a farm plot), each with a little wool of its bot's colour. Pure:
//! the map's grid, where the bot stands, a seed and the bot's number in, block operations out,
//! one block at a time, each with the face it is placed against and where the bot stands to
//! place it. The [`Village`] remembers what stands where: builds keep apart, and once the
//! village is full the oldest one is taken down and built again.

use crate::bots::COLORS;
use crate::map::Grid;
use crate::palette;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Block {
    Cobblestone,
    Stone,
    OakLog,
    SpruceLog,
    OakPlanks,
    SprucePlanks,
    Bricks,
    Glass,
    OakFence,
    BlueIce,
    Gravel,
    DirtPath,
    Farmland,
    Wheat,
    Grass,
    Dirt,
    Sand,
    Snow,
    Moss,
    Podzol,
    /// By bot number.
    /// One layer of fallen snow.
    SnowLayer,
    Wool(usize),
}

impl Block {
    /// The block's registry name, as the world holds it.
    pub fn name(self) -> String {
        match self {
            Block::Cobblestone => "cobblestone",
            Block::Stone => "stone",
            Block::OakLog => "oak_log",
            Block::SpruceLog => "spruce_log",
            Block::OakPlanks => "oak_planks",
            Block::SprucePlanks => "spruce_planks",
            Block::Bricks => "bricks",
            Block::Glass => "glass",
            Block::OakFence => "oak_fence",
            Block::BlueIce => "blue_ice",
            Block::Gravel => "gravel",
            Block::DirtPath => "dirt_path",
            Block::Farmland => "farmland",
            Block::Wheat => "wheat",
            Block::Grass => "grass_block",
            Block::Dirt => "dirt",
            Block::Sand => "sand",
            Block::Snow => "snow_block",
            Block::SnowLayer => "snow",
            Block::Moss => "moss_block",
            Block::Podzol => "podzol",
            Block::Wool(n) => return format!("{}_wool", COLORS[n % COLORS.len()]),
        }
        .to_string()
    }
}

/// The face of a block that a new one is placed against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Face {
    Up,
    North,
    South,
    West,
    East,
}

impl Face {
    /// From the block clicked to the new one.
    pub fn offset(self) -> (i32, i32, i32) {
        match self {
            Face::Up => (0, 1, 0),
            Face::North => (0, 0, -1),
            Face::South => (0, 0, 1),
            Face::West => (-1, 0, 0),
            Face::East => (1, 0, 0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    Place {
        block: Block,
        face: Face,
    },
    /// Break the block there; `was` is what it is.
    /// Take the ground off where a block of the build takes its place.
    Strip {
        was: Block,
    },
    /// Take down a block a build put there; anything else there is left.
    Dig {
        was: Block,
    },
}

/// One block placed or broken: at `at` (x, y, z), from the column `stand`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Op {
    pub at: (i32, i32, i32),
    pub work: Work,
    pub stand: (i32, i32),
}

impl Op {
    /// The block a place clicks: the one behind the face.
    pub fn support(&self) -> Option<(i32, i32, i32)> {
        let Work::Place { face, .. } = self.work else {
            return None;
        };
        let (dx, dy, dz) = face.offset();
        Some((self.at.0 - dx, self.at.1 - dy, self.at.2 - dz))
    }
}

/// Columns `x0..=x1`, `z0..=z1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x0: i32,
    pub z0: i32,
    pub x1: i32,
    pub z1: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, z: i32) -> bool {
        x >= self.x0 && x <= self.x1 && z >= self.z0 && z <= self.z1
    }

    pub fn grown(&self, by: i32) -> Rect {
        Rect {
            x0: self.x0 - by,
            z0: self.z0 - by,
            x1: self.x1 + by,
            z1: self.z1 + by,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Cottage,
    Tower,
    Well,
    Fence,
    Path,
    Farm,
    Flag,
}

/// What one bot builds next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub plot: u32,
    pub kind: Kind,
    /// The footprint: the bot stands outside it.
    pub rect: Rect,
    /// The old build taken down first, then the new one.
    pub ops: Vec<Op>,
}

/// A block is placed from no further than this: eyes to the block's middle. The server allows
/// more (its interaction range and one).
pub const REACH: f64 = 4.5;
/// The most builds standing at once: past it the oldest is taken down and built again.
pub const MAX_PLOTS: usize = 24;
/// Clear columns between two builds.
pub const GAP: i32 = 2;

impl Op {
    /// Whether something else is where a placed block goes (a flower, mostly), to be broken
    /// before the block is placed.
    pub fn blocked_by(&self, there: Option<&str>) -> bool {
        match self.work {
            Work::Place { block, .. } => there.is_some_and(|name| name != block.name()),
            Work::Strip { .. } | Work::Dig { .. } => false,
        }
    }
}

impl Job {
    /// Whether op `i` needs nothing done, `there` being the block at its place (`None` for air):
    /// what it or a later op would put there is there; or it digs and the block is not the one
    /// put there; or it would break a block that is not the build's to break (a visitor's); or
    /// a later op places another block there.
    pub fn done(&self, i: usize, there: Option<&str>) -> bool {
        let op = &self.ops[i];
        let placed_later = || {
            self.ops[i + 1..]
                .iter()
                .any(|l| l.at == op.at && matches!(l.work, Work::Place { .. }))
        };
        if matches!(op.work, Work::Place { .. }) && placed_later() {
            return true;
        }
        let Some(name) = there else {
            return !matches!(op.work, Work::Place { .. });
        };
        let put = self.ops[i..].iter().any(|later| {
            later.at == op.at
                && matches!(later.work, Work::Place { block, .. } if block.name() == name)
        });
        put || match op.work {
            Work::Dig { was } => was.name() != name,
            Work::Strip { .. } | Work::Place { .. } => !self.may_clear(op.at, name),
        }
    }

    /// Whether the block `name` at `at` may be broken to make way: terrain and plants, as a
    /// site may hold, or a block this job's lot has there.
    fn may_clear(&self, at: (i32, i32, i32), name: &str) -> bool {
        let material = palette::material(name);
        TERRAIN.contains(&name)
            || name.ends_with("_ore")
            || !name.starts_with("potted_")
                && name != "flower_pot"
                && ["plant", "flower", "leaves", "water"]
                    .iter()
                    .any(|m| palette::index(m) == material)
            || self.ops.iter().any(|o| {
                o.at == at
                    && match o.work {
                        Work::Place { block, .. }
                        | Work::Dig { was: block }
                        | Work::Strip { was: block } => block.name() == name,
                    }
            })
    }
}

/// The column a bot at column `from` walks straight for on its way to `to`, a column of the ring
/// round `rect`: round the ring's corners the shorter way, so it never walks into the build.
pub fn route(rect: Rect, from: (i32, i32), to: (i32, i32)) -> (i32, i32) {
    let ring = rect.grown(1);
    if rect.contains(from.0, from.1) {
        return to;
    }
    // Outside the ring: onto its nearest column first.
    if !ring.contains(from.0, from.1) {
        return (
            from.0.clamp(ring.x0, ring.x1),
            from.1.clamp(ring.z0, ring.z1),
        );
    }
    let shares = |a: i32, b: i32, c: i32, d: i32| a == b && (a == c || a == d);
    if shares(from.0, to.0, ring.x0, ring.x1) || shares(from.1, to.1, ring.z0, ring.z1) {
        return to;
    }
    // How far round the ring a column of it is, from the corner (x0, z0) by way of (x1, z0).
    let (w, h) = (ring.x1 - ring.x0, ring.z1 - ring.z0);
    let round = |p: (i32, i32)| {
        if p.1 == ring.z0 {
            p.0 - ring.x0
        } else if p.0 == ring.x1 {
            w + p.1 - ring.z0
        } else if p.1 == ring.z1 {
            w + h + ring.x1 - p.0
        } else {
            2 * w + h + ring.z1 - p.1
        }
    };
    let whole = 2 * (w + h);
    let ahead = (round(to) - round(from)).rem_euclid(whole);
    let onward = ahead <= whole - ahead;
    [
        (ring.x0, ring.z0),
        (ring.x1, ring.z0),
        (ring.x1, ring.z1),
        (ring.x0, ring.z1),
    ]
    .into_iter()
    .filter(|&c| c != from)
    .min_by_key(|&c| {
        let d = round(c) - round(from);
        if onward { d } else { -d }.rem_euclid(whole)
    })
    .unwrap_or(to)
}

/// A search no wider than this is a bot just restored or forked: it takes a small build close
/// by and takes nothing down.
pub const NEAR: i32 = 8;
/// How far a bot just reseeded looks for room for something small of its own.
const OWN_REACH: i32 = 24;
/// Lots a village may hold over [`MAX_PLOTS`], taken by those builds.
pub const SPARE_PLOTS: usize = 6;
/// How far a site's middle is moved from where the bot stands, so builds do not fill one side.
const JITTER: i32 = 10;

/// SplitMix64: the choices of one plan follow from its seed.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        (z ^ (z >> 31)) % n
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u64) as usize]
    }
}

/// One block of a design: `u` across, `v` from the front back, `k` above the floor (0 is the
/// ground itself, which is dug out first when `replace`).
#[derive(Debug, Clone, Copy)]
struct Part {
    u: i32,
    v: i32,
    k: i32,
    block: Block,
    replace: bool,
}

struct Design {
    w: i32,
    d: i32,
    parts: Vec<Part>,
    /// Columns filled up to the floor where the ground under them is a block low.
    floored: Vec<(i32, i32)>,
    /// The footprint has to be level (a path and a farm lie in the ground).
    level: bool,
}

impl Design {
    fn new(w: i32, d: i32) -> Self {
        Design {
            w,
            d,
            parts: Vec::new(),
            floored: Vec::new(),
            level: false,
        }
    }

    fn put(&mut self, u: i32, v: i32, k: i32, block: Block) {
        if !self.floored.contains(&(u, v)) {
            self.floored.push((u, v));
        }
        self.parts.push(Part {
            u,
            v,
            k,
            block,
            replace: false,
        });
    }

    fn lay(&mut self, u: i32, v: i32, block: Block) {
        self.level = true;
        self.parts.push(Part {
            u,
            v,
            k: 0,
            block,
            replace: true,
        });
    }

    fn edge(&self, u: i32, v: i32) -> bool {
        u == 0 || v == 0 || u == self.w - 1 || v == self.d - 1
    }

    fn corner(&self, u: i32, v: i32) -> bool {
        (u == 0 || u == self.w - 1) && (v == 0 || v == self.d - 1)
    }

    fn cells(&self) -> impl Iterator<Item = (i32, i32)> + use<> {
        let (w, d) = (self.w, self.d);
        (0..d).flat_map(move |v| (0..w).map(move |u| (u, v)))
    }
}

/// A cottage: a cobblestone footing, plank walls between log corners, a door two high in the
/// front, a window in each other wall, a roof (stepped up in the middle, or flat) with its
/// bot's wool at two places, and a chimney.
fn cottage(rng: &mut Rng, bot: usize) -> Design {
    let mut b = Design::new(5, 4 + rng.below(2) as i32);
    let (wall, log) = rng.pick(&[
        (Block::OakPlanks, Block::SpruceLog),
        (Block::SprucePlanks, Block::OakLog),
    ]);
    let roof = rng.pick(&[
        Block::Bricks,
        Block::SpruceLog,
        Block::Cobblestone,
        Block::OakPlanks,
    ]);
    let pitched = rng.below(4) != 0;
    let door = (2, 0);
    let mid = b.d / 2;
    b.floored.push(door);
    for k in 1..=3 {
        for (u, v) in b.cells() {
            if !b.edge(u, v) || ((u, v) == door && k < 3) {
                continue;
            }
            let window =
                k == 2 && ((u != 2 && v == mid && (u == 0 || u == 4)) || (u == 2 && v != 0));
            let block = if b.corner(u, v) {
                log
            } else if window {
                Block::Glass
            } else if k == 1 {
                Block::Cobblestone
            } else {
                wall
            };
            b.put(u, v, k, block);
        }
    }
    for (u, v) in b.cells() {
        b.put(u, v, 4, roof);
    }
    if pitched {
        for (u, v) in b.cells() {
            if v > 0 && v < b.d - 1 {
                let trim = v == mid && (u == 0 || u == 4);
                b.put(u, v, 5, if trim { Block::Wool(bot) } else { roof });
            }
        }
    } else {
        b.put(0, 0, 5, Block::Wool(bot));
        b.put(4, 0, 5, Block::Wool(bot));
    }
    let chimney = (rng.pick(&[0, 4]), b.d - 1);
    b.put(chimney.0, chimney.1, 5, Block::Cobblestone);
    b.put(chimney.0, chimney.1, 6, Block::Cobblestone);
    b
}

/// A watchtower: four courses of stone between log posts with a door, a plank deck, stone at
/// its four corners and the wool in the middle.
fn tower(rng: &mut Rng, bot: usize) -> Design {
    let mut b = Design::new(3, 3);
    let wall = rng.pick(&[Block::Cobblestone, Block::Stone]);
    let log = rng.pick(&[Block::OakLog, Block::SpruceLog]);
    let deck = rng.pick(&[Block::OakPlanks, Block::SprucePlanks]);
    let door = (1, 0);
    b.floored.push(door);
    for k in 1..=4 {
        for (u, v) in b.cells() {
            if b.edge(u, v) && !((u, v) == door && k < 3) {
                b.put(u, v, k, if b.corner(u, v) { log } else { wall });
            }
        }
    }
    for (u, v) in b.cells() {
        b.put(u, v, 5, deck);
    }
    for (u, v) in [(0, 0), (2, 0), (0, 2), (2, 2)] {
        b.put(u, v, 6, wall);
    }
    b.put(1, 1, 6, Block::Wool(bot));
    b
}

/// A well: a ring of cobblestone round blue ice for its water, two posts and a little roof with
/// the wool on its ridge.
fn well(rng: &mut Rng, bot: usize) -> Design {
    let mut b = Design::new(3, 3);
    let roof = rng.pick(&[Block::OakPlanks, Block::SprucePlanks, Block::SpruceLog]);
    for (u, v) in b.cells() {
        let block = if (u, v) == (1, 1) {
            Block::BlueIce
        } else {
            Block::Cobblestone
        };
        b.put(u, v, 1, block);
    }
    for u in [0, 2] {
        b.put(u, 1, 2, Block::OakFence);
        b.put(u, 1, 3, Block::OakFence);
        b.put(u, 1, 4, roof);
    }
    b.put(1, 1, 4, Block::Wool(bot));
    b
}

/// A line of fence with a gate's gap, a log post at each end and the wool on one.
fn fence(rng: &mut Rng, bot: usize) -> Design {
    let mut b = Design::new(5 + rng.below(3) as i32, 1);
    let log = rng.pick(&[Block::OakLog, Block::SpruceLog]);
    for u in 0..b.w {
        if u == 0 || u == b.w - 1 {
            b.put(u, 0, 1, log);
            b.put(u, 0, 2, log);
        } else if u != b.w / 2 {
            b.put(u, 0, 1, Block::OakFence);
        }
    }
    b.put(0, 0, 3, Block::Wool(bot));
    b
}

/// A path of gravel or trodden earth, level with the ground, from a marker post.
fn path(rng: &mut Rng, bot: usize) -> Design {
    let mut b = Design::new(6 + rng.below(3) as i32, 1);
    let paving = rng.pick(&[Block::Gravel, Block::DirtPath]);
    b.put(0, 0, 1, Block::OakFence);
    b.put(0, 0, 2, Block::OakFence);
    b.put(0, 0, 3, Block::Wool(bot));
    for u in 1..b.w {
        b.lay(u, 0, paving);
    }
    b
}

/// A farm plot: three rows of wheat, and a post with the wool beside them.
fn farm(bot: usize) -> Design {
    let mut b = Design::new(5, 3);
    for v in 0..3 {
        for u in 0..4 {
            b.lay(u, v, Block::Farmland);
            b.put(u, v, 1, Block::Wheat);
        }
    }
    b.put(4, 1, 1, Block::OakFence);
    b.put(4, 1, 2, Block::Wool(bot));
    b
}

fn flag(bot: usize) -> Design {
    let mut b = Design::new(1, 1);
    b.put(0, 0, 1, Block::OakFence);
    b.put(0, 0, 2, Block::Wool(bot));
    b
}

fn design(kind: Kind, rng: &mut Rng, bot: usize) -> Design {
    match kind {
        Kind::Cottage => cottage(rng, bot),
        Kind::Tower => tower(rng, bot),
        Kind::Well => well(rng, bot),
        Kind::Fence => fence(rng, bot),
        Kind::Path => path(rng, bot),
        Kind::Farm => farm(bot),
        Kind::Flag => flag(bot),
    }
}

/// The ground of a world as it was made. By name: a material also holds what is made of the
/// block (`polished_andesite`) and what only sounds like it (`redstone_lamp`).
const TERRAIN: [&str; 19] = [
    "grass_block",
    "dirt",
    "coarse_dirt",
    "rooted_dirt",
    "podzol",
    "mycelium",
    "sand",
    "suspicious_sand",
    "sandstone",
    "gravel",
    "suspicious_gravel",
    "snow",
    "snow_block",
    "powder_snow",
    "moss_block",
    "stone",
    "granite",
    "diorite",
    "andesite",
];

/// The natural block whose material a column's ground is, and `None` for ground nothing is
/// built on.
fn natural(material: u8) -> Option<Block> {
    [
        ("grass", Block::Grass),
        ("dirt", Block::Dirt),
        ("sand", Block::Sand),
        ("gravel", Block::Gravel),
        ("snow", Block::Snow),
        ("moss", Block::Moss),
        ("mushroom", Block::Podzol),
        ("stone", Block::Stone),
    ]
    .into_iter()
    .find(|(m, _)| palette::index(m) == material)
    .map(|(_, b)| b)
}

/// A column's ground: the y of its top block, what that is, under a tuft, a flower or a layer
/// of snow, and whether that layer is there.
type Surface = (i32, Block, bool);

fn surface(grid: &Grid, x: i32, z: i32) -> Option<Surface> {
    let (top, ground) = grid.at(x, z)?;
    // The map's ground is under a layer of snow, and is a block of snow itself (`bots.rs`).
    let snowy = top.material == palette::index("snow") && ground.height < top.height;
    let under = snowy
        || top.material == palette::index("plant")
        || top.material == palette::index("flower");
    let c = if under { ground } else { top };
    // A height held at the top of its byte may be any height above.
    if c.height == u8::MAX {
        return None;
    }
    Some((c.height as i32 - 64, natural(c.material)?, snowy))
}

/// No build comes within two columns of this: water, lava, a tree, or a column not read yet.
fn blocked(grid: &Grid, x: i32, z: i32) -> bool {
    let Some((top, _)) = grid.at(x, z) else {
        return true;
    };
    ["unknown", "water", "lava", "leaves", "wood"]
        .iter()
        .any(|m| top.material == palette::index(m))
}

/// How many columns of the map are marked in any rectangle, in four reads: a site is looked for
/// among tens of thousands of columns, on a guest's one CPU beside the server.
struct Marked {
    region: crate::map::Region,
    /// Sums over the rectangle from the corner, one row and column more than the map.
    sums: Vec<u32>,
}

impl Marked {
    fn new(grid: &Grid, mark: impl Fn(i32, i32) -> bool) -> Self {
        let r = grid.region;
        let (w, h) = (r.w as usize, r.h as usize);
        let mut sums = vec![0u32; (w + 1) * (h + 1)];
        for j in 0..h {
            let mut row = 0;
            for i in 0..w {
                row += u32::from(mark(r.x0 + i as i32, r.z0 + j as i32));
                sums[(j + 1) * (w + 1) + i + 1] = sums[j * (w + 1) + i + 1] + row;
            }
        }
        Marked { region: r, sums }
    }

    /// Whether no column of `rect` is marked and all of it is on the map.
    fn none_in(&self, rect: Rect) -> bool {
        let r = self.region;
        let (x0, z0, x1, z1) = (
            rect.x0 - r.x0,
            rect.z0 - r.z0,
            rect.x1 - r.x0 + 1,
            rect.z1 - r.z0 + 1,
        );
        if x0 < 0 || z0 < 0 || x1 > r.w as i32 || z1 > r.h as i32 {
            return false;
        }
        let at = |x: i32, z: i32| self.sums[z as usize * (r.w as usize + 1) + x as usize];
        at(x1, z1) + at(x0, z0) == at(x0, z1) + at(x1, z0)
    }
}

/// The map as a search for a site reads it.
struct Survey {
    /// Water, lava, a tree, a column not read yet, or a build: none within [`GAP`] of a new one.
    keep_off: Marked,
    /// Ground nothing is built on: none under a build or the ring round it.
    unfit: Marked,
}

/// A block of a build: where, what, and the ground it took the place of.
type Built = ((i32, i32, i32), Block, Option<Block>);

/// A piece of land some build has taken: its footprint never changes, so what is built there
/// next is the same size.
#[derive(Debug)]
struct Lot {
    id: u32,
    kind: Kind,
    rect: Rect,
    /// The floor: the highest ground under the footprint.
    floor: i32,
    /// The ground as it was, over the footprint and the ring round it.
    ground: std::collections::BTreeMap<(i32, i32), Surface>,
    /// What stands there, in the order it was placed, with the ground it took the place of.
    built: Vec<Built>,
    done: bool,
    /// The bots could not get there: passed over until nothing else is left to build.
    given_up: bool,
}

/// What stands where, as this tile's bots have built it.
#[derive(Debug, Default)]
pub struct Village {
    /// Oldest build first.
    lots: Vec<Lot>,
    next_id: u32,
    /// Searches for free land made.
    #[cfg(test)]
    pub searches: u32,
}

/// The column of the ring round `rect` that a bot places `at` from: `from` while it reaches,
/// else the nearest that does.
fn stand_for(
    rect: Rect,
    ground: &std::collections::BTreeMap<(i32, i32), Surface>,
    at: (i32, i32, i32),
    from: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    let reaches = |s: (i32, i32)| {
        ground.get(&s).is_some_and(|&(y, ..)| {
            let (dx, dz) = ((s.0 - at.0) as f64, (s.1 - at.2) as f64);
            // eyes 1.62 over the top of the block stood on, to the block's middle
            let dy = at.1 as f64 + 0.5 - (y as f64 + 2.62);
            (dx * dx + dy * dy + dz * dz).sqrt() <= REACH
        })
    };
    if let Some(s) = from
        && !rect.contains(s.0, s.1)
        && reaches(s)
    {
        return Some(s);
    }
    let near = from.unwrap_or((at.0, at.2));
    let ring = rect.grown(1);
    (ring.x0..=ring.x1)
        .flat_map(|x| (ring.z0..=ring.z1).map(move |z| (x, z)))
        .filter(|&s| !rect.contains(s.0, s.1) && reaches(s))
        .min_by_key(|s| {
            let walk = (s.0 - near.0).abs() + (s.1 - near.1).abs();
            (walk, (s.0 - at.0).abs() + (s.1 - at.2).abs())
        })
}

/// The design as ops on a lot whose footprint it fills, turned a quarter `turn` times: from the
/// ground up, each block against one that is there, the next the nearest of those.
fn lay_out(design: &Design, turn: u64, lot: &mut Lot, ops: &mut Vec<Op>) -> Option<()> {
    let rect = lot.rect;
    let turned = |u: i32, v: i32| {
        let (x, z) = match turn % 4 {
            0 => (u, v),
            1 => (design.d - 1 - v, u),
            2 => (design.w - 1 - u, design.d - 1 - v),
            _ => (v, design.w - 1 - u),
        };
        (rect.x0 + x, rect.z0 + z)
    };
    let mut parts: Vec<((i32, i32, i32), Block, bool)> = design
        .parts
        .iter()
        .map(|p| {
            let (x, z) = turned(p.u, p.v);
            ((x, lot.floor + p.k, z), p.block, p.replace)
        })
        .collect();
    for &(u, v) in &design.floored {
        let (x, z) = turned(u, v);
        for y in lot.ground.get(&(x, z))?.0 + 1..=lot.floor {
            parts.push(((x, y, z), Block::Cobblestone, false));
        }
    }
    let mut stand = ops.last().map(|o| o.stand);
    let mut last = stand.unwrap_or((rect.x0, rect.z0));
    let mut there = std::collections::HashSet::new();
    // Where the next block has to go: the wheat on farmland just laid.
    let mut sow: Option<(i32, i32, i32)> = None;
    while !parts.is_empty() {
        let k = match sow {
            Some(at) => at.1,
            None => parts.iter().map(|p| p.0.1).min()?,
        };
        let support = |&((x, y, z), _, replace): &((i32, i32, i32), Block, bool)| {
            let below = replace
                || lot.ground.get(&(x, z)).is_some_and(|g| y - 1 <= g.0)
                || there.contains(&(x, y - 1, z));
            if below {
                return Some(Face::Up);
            }
            [Face::East, Face::West, Face::South, Face::North]
                .into_iter()
                .find(|f| {
                    let (dx, _, dz) = f.offset();
                    there.contains(&(x - dx, y, z - dz))
                })
        };
        let (i, face) = parts
            .iter()
            .enumerate()
            .filter(|(_, p)| p.0.1 == k && sow.is_none_or(|at| p.0 == at))
            .filter_map(|(i, p)| support(p).map(|f| (i, f)))
            .min_by_key(|&(i, _)| {
                let at = parts[i].0;
                (at.0 - last.0).abs() + (at.2 - last.1).abs()
            })?;
        let (at, block, replace) = parts.swap_remove(i);
        let s = stand_for(rect, &lot.ground, at, stand)?;
        let was = replace.then(|| lot.ground[&(at.0, at.2)].1);
        if let Some(was) = was {
            ops.push(Op {
                at,
                work: Work::Strip { was },
                stand: s,
            });
        }
        ops.push(Op {
            at,
            work: Work::Place { block, face },
            stand: s,
        });
        lot.built.push((at, block, was));
        there.insert(at);
        sow = (block == Block::Farmland).then(|| (at.0, at.1 + 1, at.2));
        stand = Some(s);
        last = (at.0, at.2);
    }
    Some(())
}

/// The ops that take a lot's build down, the last placed first, and put back what it lay in.
fn take_down(lot: &Lot) -> Option<Vec<Op>> {
    let mut ops: Vec<Op> = Vec::new();
    for &(at, block, was) in lot.built.iter().rev() {
        let stand = stand_for(lot.rect, &lot.ground, at, ops.last().map(|o| o.stand))?;
        ops.push(Op {
            at,
            work: Work::Dig { was: block },
            stand,
        });
        if let Some(block) = was {
            ops.push(Op {
                at,
                work: Work::Place {
                    block,
                    face: Face::Up,
                },
                stand,
            });
        }
    }
    // The snow that lay there.
    let rect = lot.rect;
    for (&(x, z), &(y, _, snowy)) in &lot.ground {
        if snowy && rect.contains(x, z) {
            let at = (x, y + 1, z);
            let stand = stand_for(rect, &lot.ground, at, ops.last().map(|o| o.stand))?;
            ops.push(Op {
                at,
                work: Work::Place {
                    block: Block::SnowLayer,
                    face: Face::Up,
                },
                stand,
            });
        }
    }
    Some(ops)
}

impl Village {
    /// Whether a build or the ring round it takes column (x, z): no walk ends there.
    pub fn covers(&self, x: i32, z: i32) -> bool {
        self.lots.iter().any(|l| l.rect.grown(1).contains(x, z))
    }

    /// The next build for the bot numbered `bot`, standing at column `from`, looking `reach`
    /// columns each way: on free land, or else where the oldest build stands, which is taken
    /// down first. `None` when there is neither.
    pub fn plan(
        &mut self,
        grid: &Grid,
        from: (i32, i32),
        bot: usize,
        seed: u64,
        reach: i32,
    ) -> Option<Job> {
        let mut rng = Rng(seed);
        let near = reach <= NEAR;
        if self.lots.len() < MAX_PLOTS
            && let Some(job) = self.found(grid, from, bot, &mut rng, reach, near)
        {
            return Some(job);
        }
        if near {
            return None;
        }
        let oldest = self.lots.iter().position(|l| l.done && !l.given_up)?;
        self.rebuild(oldest, bot, &mut rng)
    }

    /// Something of a bot's own, started at once: a small build on free land near it, or, with
    /// no room, one of the finished builds near it redone, not the oldest, which is the one
    /// any other copy of this tile takes down next.
    pub fn own(&mut self, grid: &Grid, from: (i32, i32), bot: usize, seed: u64) -> Option<Job> {
        let mut rng = Rng(seed);
        if self.lots.len() < MAX_PLOTS + SPARE_PLOTS
            && let Some(job) = self.found(grid, from, bot, &mut rng, OWN_REACH, true)
        {
            return Some(job);
        }
        let mut done: Vec<usize> = (0..self.lots.len())
            .filter(|&i| self.lots[i].done && !self.lots[i].given_up)
            .collect();
        if done.len() > 1 {
            done.remove(0);
        }
        done.sort_by_key(|&i| {
            let r = self.lots[i].rect;
            (r.x0 - from.0).abs() + (r.z0 - from.1).abs()
        });
        done.truncate(3);
        let at = *done.get(rng.below(done.len().max(1) as u64) as usize)?;
        self.rebuild(at, bot, &mut rng)
    }

    /// The lots, and those finished: what a search's answer turns on besides the map.
    pub fn counts(&self) -> (usize, usize) {
        (self.lots.len(), self.lots.iter().filter(|l| l.done).count())
    }

    /// The job's build is done: it may be taken down later.
    pub fn finished(&mut self, plot: u32) {
        if let Some(l) = self.lots.iter_mut().find(|l| l.id == plot) {
            l.done = true;
        }
    }

    /// The bots cannot get to this build's site.
    pub fn given_up(&mut self, plot: u32) {
        self.finished(plot);
        if let Some(l) = self.lots.iter_mut().find(|l| l.id == plot) {
            l.given_up = true;
        }
    }

    /// Sites given up may be built on again.
    pub fn forgive(&mut self) {
        for l in &mut self.lots {
            l.given_up = false;
        }
    }

    #[cfg(test)]
    pub fn is_done(&self, plot: u32) -> bool {
        self.lots.iter().any(|l| l.id == plot && l.done)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lots.len()
    }

    /// A build on land no other has, the nearest site to `from` for the kind drawn.
    fn found(
        &mut self,
        grid: &Grid,
        from: (i32, i32),
        bot: usize,
        rng: &mut Rng,
        reach: i32,
        near: bool,
    ) -> Option<Job> {
        #[cfg(test)]
        {
            self.searches += 1;
        }
        let kinds: &[(Kind, u64)] = if near {
            &[
                (Kind::Fence, 35),
                (Kind::Well, 25),
                (Kind::Path, 25),
                (Kind::Flag, 15),
            ]
        } else {
            &[
                (Kind::Cottage, 40),
                (Kind::Farm, 15),
                (Kind::Tower, 14),
                (Kind::Well, 11),
                (Kind::Fence, 11),
                (Kind::Path, 9),
            ]
        };
        let mut draw = rng.below(kinds.iter().map(|k| k.1).sum());
        let first = kinds
            .iter()
            .position(|k| {
                let hit = draw < k.1;
                draw = draw.wrapping_sub(k.1);
                hit
            })
            .unwrap_or(0);
        let jitter = |rng: &mut Rng| {
            if near {
                0
            } else {
                rng.below(2 * JITTER as u64 + 1) as i32 - JITTER
            }
        };
        let middle = (from.0 + jitter(rng), from.1 + jitter(rng));
        let survey = Survey {
            keep_off: Marked::new(grid, |x, z| {
                blocked(grid, x, z) || self.lots.iter().any(|l| l.rect.contains(x, z))
            }),
            unfit: Marked::new(grid, |x, z| surface(grid, x, z).is_none()),
        };
        // Past the map's far corner there is nothing to look at.
        let r = grid.region;
        let far = [r.x0, r.x0 + r.w as i32 - 1]
            .map(|x| (x - middle.0).abs())
            .into_iter()
            .chain([r.z0, r.z0 + r.h as i32 - 1].map(|z| (z - middle.1).abs()))
            .max()
            .unwrap_or(0);
        // The kind drawn, and where there is no room for it, each of the others, largest first.
        let order = std::iter::once(kinds[first].0).chain(kinds.iter().map(|k| k.0));
        for kind in order {
            let design = design(kind, rng, bot);
            let turn = rng.below(4);
            for r in 0..=reach.min(far) {
                for i in 0..(8 * r).max(1) {
                    let (cx, cz) = match (i / (2 * r).max(1), i % (2 * r).max(1)) {
                        _ if r == 0 => middle,
                        (0, t) => (middle.0 - r + t, middle.1 - r),
                        (1, t) => (middle.0 + r, middle.1 - r + t),
                        (2, t) => (middle.0 + r - t, middle.1 + r),
                        (_, t) => (middle.0 - r, middle.1 + r - t),
                    };
                    for turn in [turn, turn + 1] {
                        let (w, d) = if turn % 2 == 0 {
                            (design.w, design.d)
                        } else {
                            (design.d, design.w)
                        };
                        let rect = Rect {
                            x0: cx - w / 2,
                            z0: cz - d / 2,
                            x1: cx - w / 2 + w - 1,
                            z1: cz - d / 2 + d - 1,
                        };
                        if survey.keep_off.none_in(rect.grown(GAP))
                            && survey.unfit.none_in(rect.grown(1))
                            && let Some(job) = self.try_site(grid, kind, &design, turn, rect)
                        {
                            return Some(job);
                        }
                    }
                }
            }
        }
        None
    }

    fn try_site(
        &mut self,
        grid: &Grid,
        kind: Kind,
        design: &Design,
        turn: u64,
        rect: Rect,
    ) -> Option<Job> {
        let mut floor = i32::MIN;
        for x in rect.x0..=rect.x1 {
            for z in rect.z0..=rect.z1 {
                floor = floor.max(surface(grid, x, z)?.0);
            }
        }
        let ring = rect.grown(1);
        let mut ground = std::collections::BTreeMap::new();
        for x in ring.x0..=ring.x1 {
            for z in ring.z0..=ring.z1 {
                let s = surface(grid, x, z)?;
                let low = if design.level && rect.contains(x, z) {
                    floor
                } else {
                    floor - 1
                };
                if s.0 < low || s.0 > floor {
                    return None;
                }
                ground.insert((x, z), s);
            }
        }
        let mut lot = Lot {
            id: self.next_id,
            kind,
            rect,
            floor,
            ground,
            built: Vec::new(),
            done: false,
            given_up: false,
        };
        let mut ops = Vec::new();
        lay_out(design, turn, &mut lot, &mut ops)?;
        let job = Job {
            plot: lot.id,
            kind,
            rect,
            ops,
        };
        self.next_id += 1;
        self.lots.push(lot);
        Some(job)
    }

    /// Take down the finished build of lot `at` and put another of its size there.
    fn rebuild(&mut self, at: usize, bot: usize, rng: &mut Rng) -> Option<Job> {
        let old = &self.lots[at];
        let (w, d) = (old.rect.x1 - old.rect.x0 + 1, old.rect.z1 - old.rect.z0 + 1);
        let down = take_down(old)?;
        // Kinds that can have this footprint; the old one last, so the village changes.
        let kinds = [
            Kind::Cottage,
            Kind::Farm,
            Kind::Tower,
            Kind::Well,
            Kind::Fence,
            Kind::Path,
            Kind::Flag,
        ];
        let start = rng.below(kinds.len() as u64) as usize;
        let order = (0..kinds.len())
            .map(|i| kinds[(start + i) % kinds.len()])
            .filter(|&k| k != old.kind)
            .chain([old.kind]);
        for kind in order {
            // A design's size varies: a few draws to hit this one.
            for _ in 0..12 {
                let design = design(kind, rng, bot);
                let turn = rng.below(2) * 2 + u64::from(design.w != w || design.d != d);
                let fits = if turn.is_multiple_of(2) {
                    (design.w, design.d) == (w, d)
                } else {
                    (design.d, design.w) == (w, d)
                };
                let level = (old.rect.x0..=old.rect.x1).all(|x| {
                    (old.rect.z0..=old.rect.z1).all(|z| old.ground[&(x, z)].0 == old.floor)
                });
                if !fits || (design.level && !level) {
                    continue;
                }
                let mut lot = Lot {
                    id: old.id,
                    kind,
                    rect: old.rect,
                    floor: old.floor,
                    ground: old.ground.clone(),
                    built: Vec::new(),
                    done: false,
                    given_up: false,
                };
                let mut ops = down.clone();
                if lay_out(&design, turn, &mut lot, &mut ops).is_none() {
                    continue;
                }
                // What the old build has stays listed, also where this one places another block:
                // this job may end before it has taken it down. A block is listed once a place,
                // so the list is no longer than the kinds of block the bots have there.
                let placed: std::collections::HashSet<_> =
                    lot.built.iter().map(|b| (b.0, b.1)).collect();
                let left = old.built.iter().filter(|b| !placed.contains(&(b.0, b.1)));
                lot.built = left.copied().chain(lot.built).collect();
                let job = Job {
                    plot: lot.id,
                    kind,
                    rect: lot.rect,
                    ops,
                };
                self.lots.remove(at);
                self.lots.push(lot);
                return Some(job);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::{Cell, Region};
    use std::collections::{HashMap, HashSet, VecDeque};

    fn rng(seed: &mut u64) -> u64 {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *seed >> 33
    }

    /// Generated terrain: grass with patches a block higher or lower, lakes, trees (a trunk and
    /// a crown), tufts of short grass and a beach of sand.
    fn terrain(seed: u64, side: i32, lakes: u64, trees: u64) -> Grid {
        let mut s = seed ^ 0x5eed;
        let mut g = Grid::new(Region {
            x0: -16,
            z0: 32,
            w: side as u32,
            h: side as u32,
        });
        let n = (side * side) as usize;
        let mut y = vec![70i32; n];
        let mut m = vec!["grass"; n];
        let blot = |s: &mut u64, r: i32, f: &mut dyn FnMut(usize)| {
            let (cx, cz) = (rng(s) as i32 % side, rng(s) as i32 % side);
            for z in (cz - r).max(0)..(cz + r + 1).min(side) {
                for x in (cx - r).max(0)..(cx + r + 1).min(side) {
                    f((z * side + x) as usize);
                }
            }
        };
        for i in 0..12 {
            let d = if i % 2 == 0 { 1 } else { -1 };
            blot(&mut s, 2 + (i % 5), &mut |k| y[k] = 70 + d);
        }
        blot(&mut s, 9, &mut |k| m[k] = "sand");
        for _ in 0..lakes {
            blot(&mut s, 4, &mut |k| {
                m[k] = "water";
                y[k] = 68;
            });
        }
        for _ in 0..trees {
            blot(&mut s, 2, &mut |k| {
                if m[k] != "water" {
                    m[k] = "leaves";
                }
            });
            blot(&mut s, 0, &mut |k| m[k] = "wood");
        }
        for k in 0..n {
            let cover = m[k] == "grass" && rng(&mut s).is_multiple_of(9);
            let top = if cover {
                Cell::new(palette::index("plant"), y[k] + 1)
            } else if m[k] == "leaves" || m[k] == "wood" {
                Cell::new(palette::index(m[k]), y[k] + 5)
            } else {
                Cell::new(palette::index(m[k]), y[k])
            };
            g.cells[k] = top;
            g.ground[k] = if top.material == palette::index(m[k]) && !cover {
                top
            } else {
                Cell::new(palette::index("grass"), y[k])
            };
        }
        g.known = n;
        g
    }

    /// The world as blocks over the terrain: what the ops change.
    struct World<'a> {
        /// The terrain as it started.
        grid: &'a Grid,
        /// The map the planner reads: the terrain with what was built on it.
        map: Grid,
        /// `None`: dug.
        changed: HashMap<(i32, i32, i32), Option<String>>,
    }

    impl<'a> World<'a> {
        fn new(grid: &'a Grid) -> Self {
            World {
                grid,
                map: grid.clone(),
                changed: HashMap::new(),
            }
        }

        /// The map's column again, as the tile reads it from the world.
        fn reread(&mut self, x: i32, z: i32) {
            let (i, g) = (self.grid.index(x, z).unwrap(), self.ground(x, z).unwrap());
            let cell = |y: i32| match self.changed.get(&(x, y, z)) {
                Some(Some(name)) => Some(Cell::new(palette::material(name), y)),
                Some(None) => None,
                None => (y <= g).then(|| Cell::new(self.grid.ground[i].material, y)),
            };
            let top = (g - 3..g + 12).rev().find_map(&cell).unwrap();
            let ground = (g - 3..=top.height as i32 - 64)
                .rev()
                .filter_map(&cell)
                .find(|c| !palette::is_cover(c.material))
                .unwrap();
            (self.map.cells[i], self.map.ground[i]) = (top, ground);
        }

        fn ground(&self, x: i32, z: i32) -> Option<i32> {
            let i = self.grid.index(x, z)?;
            Some(self.grid.ground[i].height as i32 - 64)
        }

        fn at(&self, p: (i32, i32, i32)) -> Option<String> {
            if let Some(c) = self.changed.get(&p) {
                return c.clone();
            }
            let g = self.ground(p.0, p.2)?;
            (p.1 <= g).then(|| "stone".to_string())
        }

        fn solid(&self, p: (i32, i32, i32)) -> bool {
            self.at(p).is_some_and(|n| n != "wheat")
        }

        /// The server's rules for one op, and ours for where it is done from.
        fn apply(&mut self, op: &Op, job: &Job) {
            let g = self
                .ground(op.stand.0, op.stand.1)
                .expect("stand on the map");
            assert!(
                !job.rect.contains(op.stand.0, op.stand.1),
                "stands in the build: {op:?}"
            );
            let i = self.grid.index(op.stand.0, op.stand.1).unwrap();
            assert!(
                !matches!(self.grid.cells[i].material, m if m == palette::index("water") || m == palette::index("leaves")),
                "stands in water or a tree: {op:?}"
            );
            assert!(
                self.solid((op.stand.0, g, op.stand.1)),
                "stands on nothing: {op:?}"
            );
            assert!(
                !self.solid((op.stand.0, g + 1, op.stand.1)),
                "stands in a block: {op:?}"
            );
            assert!(
                !self.solid((op.stand.0, g + 2, op.stand.1)),
                "no head room: {op:?}"
            );
            let eye = (
                op.stand.0 as f64 + 0.5,
                g as f64 + 2.62,
                op.stand.1 as f64 + 0.5,
            );
            let far = |p: (i32, i32, i32)| {
                let d = (
                    p.0 as f64 + 0.5 - eye.0,
                    p.1 as f64 + 0.5 - eye.1,
                    p.2 as f64 + 0.5 - eye.2,
                );
                (d.0 * d.0 + d.1 * d.1 + d.2 * d.2).sqrt()
            };
            assert!(
                far(op.at) <= REACH,
                "out of reach ({:.2}): {op:?} {:?}",
                far(op.at),
                job.kind
            );
            match op.work {
                Work::Strip { .. } | Work::Dig { .. } => {
                    assert!(self.at(op.at).is_some(), "digs air: {op:?}");
                    self.changed.insert(op.at, None);
                }
                Work::Place { block, .. } => {
                    let behind = op.support().unwrap();
                    assert!(
                        self.solid(behind),
                        "placed against nothing: {op:?} {:?}",
                        job.kind
                    );
                    assert!(far(behind) <= REACH + 1.0);
                    let there = self.at(op.at);
                    assert!(
                        there.is_none(),
                        "placed into {there:?}: {op:?} {:?}",
                        job.kind
                    );
                    self.changed.insert(op.at, Some(block.name()));
                }
            }
            self.reread(op.at.0, op.at.2);
        }

        /// As a bot does it: what needs nothing done is passed over.
        fn run(&mut self, job: &Job) {
            for (i, op) in job.ops.iter().enumerate() {
                if !job.done(i, self.at(op.at).as_deref()) {
                    self.apply(op, job);
                }
            }
        }

        /// Where a player can stand in column (x, z): on a solid block, two blocks of room. A
        /// fence cannot be stood on.
        fn floors(&self, x: i32, z: i32) -> Vec<i32> {
            let Some(g) = self.ground(x, z) else {
                return vec![];
            };
            (g - 3..g + 12)
                .filter(|&y| {
                    self.solid((x, y, z))
                        && self.at((x, y, z)).as_deref() != Some("oak_fence")
                        && !self.solid((x, y + 1, z))
                        && !self.solid((x, y + 2, z))
                })
                .collect()
        }

        /// Every floor level place inside `rect` can be walked out of to ten columns away.
        fn nobody_is_sealed_in(&self, rect: Rect) {
            let around = rect.grown(3);
            let level = self.floors(rect.x0 - 1, rect.z0 - 1)[0];
            for x in rect.x0..=rect.x1 {
                for z in rect.z0..=rect.z1 {
                    for y in self
                        .floors(x, z)
                        .into_iter()
                        .filter(|y| (y - level).abs() <= 1)
                    {
                        let mut seen = HashSet::from([(x, y, z)]);
                        let mut queue = VecDeque::from([(x, y, z)]);
                        let mut out = false;
                        while let Some((cx, cy, cz)) = queue.pop_front() {
                            if !around.contains(cx, cz) {
                                out = true;
                                break;
                            }
                            for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                                let (nx, nz) = (cx + dx, cz + dz);
                                for ny in self.floors(nx, nz) {
                                    if (ny - cy).abs() <= 1 && seen.insert((nx, ny, nz)) {
                                        queue.push_back((nx, ny, nz));
                                    }
                                }
                            }
                        }
                        assert!(out, "sealed in at {:?} of {rect:?}", (x, y, z));
                    }
                }
            }
        }
    }

    fn clear_of_water_and_trees(g: &Grid, rect: Rect) {
        let r = rect.grown(2);
        for x in r.x0..=r.x1 {
            for z in r.z0..=r.z1 {
                let i = g.index(x, z).expect("a build's margin is on the map");
                for bad in ["water", "leaves", "wood", "unknown"] {
                    assert_ne!(
                        g.cells[i].material,
                        palette::index(bad),
                        "{bad} beside {rect:?}"
                    );
                }
            }
        }
    }

    fn apart(a: Rect, b: Rect) -> bool {
        let g = a.grown(GAP);
        b.x1 < g.x0 || b.x0 > g.x1 || b.z1 < g.z0 || b.z0 > g.z1
    }

    /// Plan `jobs` builds in turn, carrying each out; returns them and the village.
    fn build(world: &mut World, seed: u64, jobs: usize) -> (Vec<Job>, Village) {
        let g = world.grid;
        let mut v = Village::default();
        let mut s = seed;
        let mut done = Vec::new();
        for n in 0..jobs {
            let from = (
                g.region.x0 + (g.region.w / 2) as i32 + (rng(&mut s) % 9) as i32 - 4,
                g.region.z0 + (g.region.h / 2) as i32 + (rng(&mut s) % 9) as i32 - 4,
            );
            let Some(job) = v.plan(&world.map, from, n % 3, rng(&mut s), g.region.w as i32) else {
                continue;
            };
            world.run(&job);
            v.finished(job.plot);
            done.push(job);
        }
        (done, v)
    }

    #[test]
    fn builds_over_many_terrains_are_complete_reachable_clear_and_never_seal_anyone_in() {
        let mut kinds = HashMap::<Kind, usize>::new();
        for seed in 0..120 {
            let g = terrain(seed, 80, 3, 14);
            let mut w = World::new(&g);
            let (jobs, _) = build(&mut w, seed, 8);
            assert!(jobs.len() >= 6, "seed {seed}: only {} builds", jobs.len());
            for (i, job) in jobs.iter().enumerate() {
                *kinds.entry(job.kind).or_default() += 1;
                clear_of_water_and_trees(&g, job.rect);
                let (dx, dz) = (job.rect.x1 - job.rect.x0 + 1, job.rect.z1 - job.rect.z0 + 1);
                assert!(
                    dx.min(dz) <= 5 && dx.max(dz) <= 9,
                    "{:?} is {dx} x {dz}",
                    job.kind
                );
                let floor = w.floors(job.rect.x0 - 1, job.rect.z0 - 1)[0];
                for op in &job.ops {
                    assert!(
                        (floor - 1..=floor + 7).contains(&op.at.1),
                        "too high: {op:?}"
                    );
                    assert!(
                        job.rect.contains(op.at.0, op.at.2),
                        "outside its footprint: {op:?}"
                    );
                }
                let wool = job
                    .ops
                    .iter()
                    .filter(|o| {
                        matches!(
                            o.work,
                            Work::Place {
                                block: Block::Wool(_),
                                ..
                            }
                        )
                    })
                    .count();
                assert!((1..=3).contains(&wool), "{:?} has {wool} wool", job.kind);
                w.nobody_is_sealed_in(job.rect);
                for other in &jobs[..i] {
                    assert!(
                        apart(job.rect, other.rect),
                        "{:?} and {:?}",
                        job.rect,
                        other.rect
                    );
                }
            }
        }
        for k in [
            Kind::Cottage,
            Kind::Tower,
            Kind::Well,
            Kind::Fence,
            Kind::Path,
            Kind::Farm,
        ] {
            assert!(
                kinds.get(&k).copied().unwrap_or(0) >= 20,
                "{k:?}: {kinds:?}"
            );
        }
    }

    #[test]
    fn a_cottage_has_a_door_windows_a_roof_and_log_corners() {
        let g = terrain(1, 80, 0, 0);
        let job = (0..200)
            .filter_map(|s| Village::default().plan(&g, (20, 70), 1, s, 40))
            .find(|j| j.kind == Kind::Cottage)
            .expect("a cottage");
        let mut w = World::new(&g);
        w.run(&job);
        let count =
            |f: &dyn Fn(&str) -> bool| w.changed.values().flatten().filter(|n| f(n)).count();
        assert!(count(&|n| n == "glass") >= 2);
        assert!(count(&|n| n.ends_with("_log")) >= 12);
        assert!(count(&|n| n.ends_with("_planks")) >= 8);
        assert!(count(&|n| n == "cobblestone") >= 8);
        // the roof: every column of the footprint is covered four blocks up
        let floor = w.floors(job.rect.x0 - 1, job.rect.z0 - 1)[0];
        let inside = job.rect.grown(-1);
        for x in inside.x0..=inside.x1 {
            for z in inside.z0..=inside.z1 {
                assert!(w.solid((x, floor + 4, z)), "no roof at {x} {z}");
                assert!(
                    !w.solid((x, floor + 1, z)),
                    "the inside is filled at {x} {z}"
                );
            }
        }
        assert!(job.ops.len() >= 60);
    }

    #[test]
    fn an_hour_of_building_leaves_a_village_not_a_heap() {
        for seed in 0..6 {
            let g = terrain(seed, 128, 3, 20);
            let mut w = World::new(&g);
            // three bots for an hour finish well over a hundred builds
            let (jobs, v) = build(&mut w, seed, 200);
            assert!(
                jobs.len() >= 190,
                "seed {seed}: building stopped at {}",
                jobs.len()
            );
            assert!(v.len() <= MAX_PLOTS, "{} builds standing", v.len());
            let mut columns = HashSet::new();
            for (p, b) in &w.changed {
                if b.is_some() && b.as_deref() != Some("grass_block") {
                    columns.insert((p.0, p.2));
                }
            }
            assert!(
                columns.len() <= MAX_PLOTS * 25,
                "{} columns built on",
                columns.len()
            );
            // what stands now is each plot's newest build, whole, with nothing left of the old
            let mut newest: HashMap<u32, &Job> = HashMap::new();
            jobs.iter().for_each(|j| {
                newest.insert(j.plot, j);
            });
            for job in newest.values() {
                let mut want = HashMap::new();
                for op in &job.ops {
                    match op.work {
                        Work::Place { block, .. } => want.insert(op.at, block.name()),
                        Work::Strip { .. } | Work::Dig { .. } => want.remove(&op.at),
                    };
                }
                for (p, name) in want {
                    assert_eq!(w.changed.get(&p), Some(&Some(name)), "seed {seed} at {p:?}");
                }
                w.nobody_is_sealed_in(job.rect);
            }
        }
    }

    #[test]
    fn a_full_map_is_tidied_and_built_again() {
        let g = terrain(3, 24, 0, 0);
        let mut w = World::new(&g);
        let (jobs, v) = build(&mut w, 3, 40);
        assert!(v.len() < MAX_PLOTS);
        assert!(jobs.len() >= 30, "{}", jobs.len());
        assert!(
            jobs.iter()
                .any(|j| j.ops.iter().any(|o| matches!(o.work, Work::Dig { .. })))
        );
    }

    #[test]
    fn a_bot_just_restored_gets_a_small_build_close_by() {
        let mut found = 0;
        for seed in 0..40 {
            let g = terrain(seed, 80, 2, 8);
            let from = (20, 70);
            if let Some(job) = Village::default().plan(&g, from, 0, seed, 6) {
                let (cx, cz) = (
                    (job.rect.x0 + job.rect.x1) / 2,
                    (job.rect.z0 + job.rect.z1) / 2,
                );
                assert!((cx - from.0).abs() <= 6 && (cz - from.1).abs() <= 6);
                assert!(job.ops.len() <= 30, "{:?}: {}", job.kind, job.ops.len());
                found += 1;
            }
        }
        assert!(found >= 30, "{found} of 40 found a build close by");
    }

    #[test]
    fn a_flower_where_a_block_goes_is_broken_first() {
        // the server places nothing into a flower
        let op = |work| Op {
            at: (0, 71, 0),
            work,
            stand: (1, 0),
        };
        let place = op(Work::Place {
            block: Block::Cobblestone,
            face: Face::Up,
        });
        assert!(place.blocked_by(Some("dandelion")));
        assert!(!place.blocked_by(None));
        assert!(!place.blocked_by(Some("cobblestone")));
        let dig = op(Work::Dig { was: Block::Grass });
        assert!(!dig.blocked_by(Some("grass_block")));
    }

    /// A column read as 255 may be any height above it: a peak looked level.
    #[test]
    fn nothing_is_built_where_the_height_is_held_at_its_top() {
        let mut g = terrain(1, 64, 0, 0);
        for c in g.cells.iter_mut().chain(g.ground.iter_mut()) {
            *c = Cell::new(palette::index("grass"), 200);
        }
        let mut v = Village::default();
        for seed in 0..20 {
            assert!(v.plan(&g, (16, 64), 0, seed, 64).is_none(), "seed {seed}");
        }
    }

    /// Grass at y 70 with a layer of snow on it, everywhere.
    fn snowfield(side: i32) -> Grid {
        let mut g = terrain(1, side, 0, 0);
        g.cells.fill(Cell::new(palette::index("snow"), 71));
        g.ground.fill(Cell::new(palette::index("grass"), 70));
        g
    }

    #[test]
    fn a_layer_of_snow_is_not_ground_and_is_put_back() {
        let g = snowfield(14);
        let mut v = Village::default();
        // on the ground under the snow, not on the snow
        for seed in 0..10 {
            let job = Village::default().plan(&g, (-9, 39), 0, seed, 16).unwrap();
            let lowest = job.ops.iter().map(|o| o.at.1).min().unwrap();
            assert!(lowest <= 71, "seed {seed}: {lowest}");
        }
        let job = v.plan(&g, (-9, 39), 0, 3, 16).unwrap();
        v.finished(job.plot);
        let again = loop {
            let next = v.plan(&g, (-9, 39), 0, 4, 16).unwrap();
            if next.plot == job.plot {
                break next;
            }
            v.finished(next.plot);
        };
        let restored: HashSet<(i32, i32)> = again
            .ops
            .iter()
            .filter(|o| {
                matches!(
                    o.work,
                    Work::Place {
                        block: Block::SnowLayer,
                        ..
                    }
                ) && o.at.1 == 71
            })
            .map(|o| (o.at.0, o.at.2))
            .collect();
        for x in job.rect.x0..=job.rect.x1 {
            for z in job.rect.z0..=job.rect.z1 {
                assert!(restored.contains(&(x, z)), "no snow put back at {x} {z}");
            }
        }
    }

    /// Plans until there is none left, finishing each: the plots handed out.
    fn all_plans(v: &mut Village, g: &Grid, own: bool) -> Vec<u32> {
        let mut plots = Vec::new();
        for seed in 0..60 {
            let next = if own {
                v.own(g, (-9, 39), 0, seed)
            } else {
                v.plan(g, (-9, 39), 0, seed, 16)
            };
            let Some(job) = next else { break };
            plots.push(job.plot);
            v.finished(job.plot);
        }
        plots
    }

    #[test]
    fn a_site_given_up_is_not_built_on_again() {
        let g = terrain(1, 14, 0, 0);
        for own in [false, true] {
            let mut v = Village::default();
            let job = v.plan(&g, (-9, 39), 0, 3, 16).unwrap();
            v.given_up(job.plot);
            // the only finished lot: nothing is taken down there, whatever the seed
            for seed in 0..20 {
                let next = if own {
                    v.own(&g, (-9, 39), 0, seed)
                } else {
                    v.plan(&g, (-9, 39), 0, seed, 16)
                };
                assert_ne!(
                    next.map(|j| j.plot),
                    Some(job.plot),
                    "seed {seed} own {own}"
                );
            }
            assert!(!all_plans(&mut v, &g, own).contains(&job.plot));
        }
    }

    #[test]
    fn what_a_rebuild_left_standing_is_taken_down_by_the_next() {
        let g = terrain(1, 14, 0, 0);
        let placed = |j: &Job| -> HashSet<(i32, i32, i32)> {
            j.ops
                .iter()
                .filter(|o| matches!(o.work, Work::Place { .. }))
                .map(|o| o.at)
                .collect()
        };
        for seed in 0..10 {
            let mut v = Village::default();
            let first = v.plan(&g, (-9, 39), 0, seed, 16).unwrap();
            v.finished(first.plot);
            let rebuild = |v: &mut Village| loop {
                let job = v.plan(&g, (-9, 39), 0, seed + 1, 16).unwrap();
                v.finished(job.plot);
                if job.plot == first.plot {
                    break job;
                }
            };
            // the second is given no block before the third takes its place
            rebuild(&mut v);
            let third = rebuild(&mut v);
            let dug: HashSet<_> = third
                .ops
                .iter()
                .filter(|o| matches!(o.work, Work::Dig { .. }))
                .map(|o| o.at)
                .collect();
            let left: Vec<_> = placed(&first).difference(&dug).copied().collect();
            assert!(left.is_empty(), "seed {seed}: left in no list {left:?}");
        }
    }

    #[test]
    fn a_block_a_rebuild_never_got_to_is_still_the_builds_to_take_down() {
        let g = terrain(1, 14, 0, 0);
        let puts = |j: &Job| -> Vec<((i32, i32, i32), Block)> {
            let mut last = HashMap::new();
            for o in &j.ops {
                if let Work::Place { block, .. } = o.work {
                    last.insert(o.at, block);
                }
            }
            last.into_iter().collect()
        };
        let mut replaced = 0;
        for seed in 0..10 {
            let mut v = Village::default();
            let first = v.plan(&g, (-9, 39), 0, seed, 16).unwrap();
            v.finished(first.plot);
            let rebuild = |v: &mut Village| loop {
                let job = v.plan(&g, (-9, 39), 0, seed + 1, 16).unwrap();
                v.finished(job.plot);
                if job.plot == first.plot {
                    break job;
                }
            };
            // the second changes nothing, so the first still stands when the third comes
            let second: HashMap<_, _> = puts(&rebuild(&mut v)).into_iter().collect();
            let third = rebuild(&mut v);
            for (at, block) in puts(&first) {
                replaced += usize::from(second.get(&at).is_some_and(|&b| b != block));
                assert!(
                    third
                        .ops
                        .iter()
                        .any(|o| o.at == at && o.work == Work::Dig { was: block }),
                    "seed {seed}: {block:?} at {at:?} is not taken down"
                );
            }
        }
        assert!(replaced > 0, "no seed put another block in a block's place");
    }

    #[test]
    fn only_ground_and_plants_are_cleared_and_not_what_is_made_of_them() {
        let job = Job {
            plot: 0,
            kind: Kind::Path,
            rect: Rect {
                x0: 0,
                z0: 0,
                x1: 0,
                z1: 0,
            },
            ops: Vec::new(),
        };
        for name in [
            "grass_block",
            "coarse_dirt",
            "sand",
            "gravel",
            "snow",
            "moss_block",
            "podzol",
            "stone",
            "andesite",
            "iron_ore",
            "short_grass",
            "poppy",
            "oak_leaves",
            "water",
        ] {
            assert!(job.may_clear((0, 71, 0), name), "{name} is in the way");
        }
        for name in [
            "redstone_lamp",
            "smooth_stone",
            "polished_andesite",
            "cut_sandstone",
            "stone_pressure_plate",
            "lodestone",
            "potted_poppy",
            "flower_pot",
            "red_wool",
        ] {
            assert!(!job.may_clear((0, 71, 0), name), "{name} was broken");
        }
    }

    #[test]
    fn a_block_another_takes_the_place_of_is_not_placed_first() {
        let place = |block| Op {
            at: (0, 71, 0),
            work: Work::Place {
                block,
                face: Face::Up,
            },
            stand: (0, 1),
        };
        let job = Job {
            plot: 0,
            kind: Kind::Flag,
            rect: Rect {
                x0: 0,
                z0: 0,
                x1: 0,
                z1: 0,
            },
            ops: vec![place(Block::SnowLayer), place(Block::Cobblestone)],
        };
        assert!(job.done(0, None));
        assert!(!job.done(1, None));
    }

    #[test]
    fn an_op_is_done_when_its_block_or_a_later_one_is_there() {
        let at = (0, 71, 0);
        let op = |work| Op {
            at,
            work,
            stand: (1, 0),
        };
        let place = |block| Work::Place {
            block,
            face: Face::Up,
        };
        let job = Job {
            plot: 0,
            kind: Kind::Path,
            rect: Rect {
                x0: 0,
                z0: 0,
                x1: 0,
                z1: 0,
            },
            ops: vec![
                op(Work::Dig {
                    was: Block::Farmland,
                }),
                op(place(Block::Grass)),
                op(Work::Strip { was: Block::Grass }),
                op(place(Block::Gravel)),
            ],
        };
        // the old farmland is dug, though something is there; air is what a dig leaves
        assert!(!job.done(0, Some("farmland")));
        assert!(job.done(0, None) && job.done(2, None));
        assert!(!job.done(3, None));
        // the ground is not put back where the new build goes
        assert!(job.done(1, None));
        assert!(job.done(1, Some("grass_block")));
        assert!(!job.done(2, Some("grass_block")));
        // a second pass over a finished job does nothing: the gravel is not dug up again
        assert!((0..4).all(|i| job.done(i, Some("gravel"))));
    }

    #[test]
    fn a_bot_walks_round_a_build_to_the_far_side_and_never_through_it() {
        for (w, d) in [(1, 1), (5, 4), (8, 1), (1, 7), (3, 3)] {
            let rect = Rect {
                x0: 10,
                z0: 20,
                x1: 10 + w - 1,
                z1: 20 + d - 1,
            };
            let ring = rect.grown(1);
            let cells: Vec<(i32, i32)> = (ring.x0..=ring.x1)
                .flat_map(|x| (ring.z0..=ring.z1).map(move |z| (x, z)))
                .filter(|&(x, z)| !rect.contains(x, z))
                .collect();
            for &from in &cells {
                for &to in &cells {
                    let (mut p, mut legs) = (from, 0);
                    while p != to {
                        let next = route(rect, p, to);
                        assert!(
                            next.0 == p.0 || next.1 == p.1,
                            "{p:?} to {next:?} cuts across"
                        );
                        for x in p.0.min(next.0)..=p.0.max(next.0) {
                            for z in p.1.min(next.1)..=p.1.max(next.1) {
                                assert!(!rect.contains(x, z), "{p:?} to {next:?} through {rect:?}");
                            }
                        }
                        (p, legs) = (next, legs + 1);
                        assert!(legs <= 3, "{from:?} to {to:?} of {rect:?}");
                    }
                }
            }
            // from further off, onto the ring first
            assert_eq!(route(rect, (0, 0), (ring.x0, ring.z1)), (ring.x0, ring.z0));
        }
    }

    #[test]
    fn wheat_is_sown_as_soon_as_its_farmland_is_laid() {
        // Bare farmland with no water by it turns back to dirt, and then takes no seed.
        let g = terrain(3, 128, 0, 0);
        let mut sown = 0;
        for seed in 0..60 {
            let Some(job) = Village::default().plan(&g, (64, 64), 0, seed, 128) else {
                continue;
            };
            for (i, op) in job.ops.iter().enumerate() {
                if matches!(
                    op.work,
                    Work::Place {
                        block: Block::Farmland,
                        ..
                    }
                ) {
                    let next = job.ops[i + 1];
                    assert_eq!(
                        next.at,
                        (op.at.0, op.at.1 + 1, op.at.2),
                        "seed {seed} op {i}"
                    );
                    assert!(matches!(
                        next.work,
                        Work::Place {
                            block: Block::Wheat,
                            ..
                        }
                    ));
                    sown += 1;
                }
            }
        }
        assert!(sown >= 24, "{sown} farm cells planned");
    }

    #[test]
    fn nothing_is_built_on_water_or_in_a_forest() {
        let mut sea = terrain(1, 32, 0, 0);
        sea.cells
            .iter_mut()
            .for_each(|c| *c = Cell::new(palette::index("water"), 62));
        assert_eq!(Village::default().plan(&sea, (0, 48), 0, 1, 64), None);
        let mut wood = terrain(1, 32, 0, 0);
        for (i, c) in wood.cells.iter_mut().enumerate() {
            if i % 5 == 0 {
                *c = Cell::new(palette::index("leaves"), 76);
            }
        }
        assert_eq!(Village::default().plan(&wood, (0, 48), 0, 1, 64), None);
    }

    #[test]
    fn every_block_the_bots_place_is_one_the_map_and_the_page_know() {
        use Block::*;
        let all = [
            Cobblestone,
            Stone,
            OakLog,
            SpruceLog,
            OakPlanks,
            SprucePlanks,
            Bricks,
            Glass,
            OakFence,
            BlueIce,
            Gravel,
            DirtPath,
            Farmland,
            Wheat,
            Grass,
            Dirt,
            Sand,
            Snow,
            Moss,
            Podzol,
        ];
        for b in all.into_iter().chain((0..8).map(Wool)) {
            assert_ne!(palette::material(&b.name()), 0, "{b:?}");
        }
        for (n, c) in COLORS.iter().enumerate() {
            assert_eq!(palette::material(&Wool(n).name()), palette::index(c));
        }
    }
}
