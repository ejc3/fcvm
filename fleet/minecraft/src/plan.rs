//! Where a bot that nobody drives walks, planned over the map's grid: dry land only, so no bot
//! ends standing in a lake. What it builds there is `village.rs`. Pure.

use crate::map::{Cell, Grid};
use crate::palette;

pub(crate) fn cell(grid: &Grid, x: i32, z: i32) -> Option<Cell> {
    let r = grid.region;
    if x < r.x0 || z < r.z0 || x >= r.x0 + r.w as i32 || z >= r.z0 + r.h as i32 {
        return None;
    }
    grid.cells
        .get(((z - r.z0) * r.w as i32 + (x - r.x0)) as usize)
        .copied()
}

/// The top block's y of a column a bot can stand on and build on: inside the map, read from a
/// loaded chunk, and not water, lava or a tree's crown. `None` for every other column.
pub fn land(grid: &Grid, x: i32, z: i32) -> Option<i32> {
    let c = cell(grid, x, z)?;
    palette::is_land(c.material).then_some(c.height as i32 - 64)
}

/// Whether a bot standing in column `(x, z)` stands in water (the column's top block is water).
pub fn in_water(grid: &Grid, x: i32, z: i32) -> bool {
    cell(grid, x, z).is_some_and(|c| c.material == palette::index("water"))
}

/// What a bot that is not on land is on or in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Off {
    Water,
    /// On top of a tree, not under it. The server's spawn point can be there, and the pathfinder,
    /// which falls three blocks at the most, seldom finds a way down.
    Crown,
}

/// Whether a bot in column `(x, z)` with its feet at `feet` has to leave where it is before it
/// can walk to a job. `None` on land, and off the map.
pub fn off_land(grid: &Grid, x: i32, z: i32, feet: i32) -> Option<Off> {
    let c = cell(grid, x, z)?;
    if in_water(grid, x, z) {
        Some(Off::Water)
    } else if c.material == palette::index("leaves") && feet >= c.height as i32 - 64 {
        Some(Off::Crown)
    } else {
        None
    }
}

/// The dry column nearest `(x, z)`, searched in growing squares up to `reach` columns away.
pub fn nearest_land(grid: &Grid, x: i32, z: i32, reach: i32) -> Option<(i32, i32)> {
    nearest_land_counted(grid, x, z, reach).0
}

/// [`nearest_land`], with how many columns it looked at. Each square is walked along its edge
/// only (8r columns at r away), so a search that finds nothing costs `1 + 4 * reach * (reach + 1)`
/// looks: 16,641 at a reach of 64. A caller that finds nothing waits before it looks again
/// (`bots.rs`, `MISS_WAIT_MS`).
pub fn nearest_land_counted(
    grid: &Grid,
    x: i32,
    z: i32,
    reach: i32,
) -> (Option<(i32, i32)>, usize) {
    let mut looked = 0;
    for r in 0..=reach {
        let mut best: Option<((i32, i32), i32)> = None;
        let mut look = |dx: i32, dz: i32| {
            looked += 1;
            if land(grid, x + dx, z + dz).is_some() {
                let d = dx * dx + dz * dz;
                if best.is_none_or(|(_, b)| d < b) {
                    best = Some(((x + dx, z + dz), d));
                }
            }
        };
        if r == 0 {
            look(0, 0);
        } else {
            // the two whole rows, then the two columns between them
            for dx in -r..=r {
                look(dx, -r);
                look(dx, r);
            }
            for dz in -r + 1..r {
                look(-r, dz);
                look(r, dz);
            }
        }
        if let Some((p, _)) = best {
            return (Some(p), looked);
        }
    }
    (None, looked)
}

/// Where to walk next from `(x, z)`: a dry column within `reach` whose eight neighbours are dry
/// too (room to build), from the `picks` given (offsets a caller draws at random, each in
/// `-reach..=reach`). The first pick that fits; else the nearest dry column; else nowhere.
pub fn walk_target(
    grid: &Grid,
    x: i32,
    z: i32,
    reach: i32,
    picks: &[(i32, i32)],
) -> Option<(i32, i32)> {
    let roomy = |px: i32, pz: i32| {
        (-1..=1).all(|dz| (-1..=1).all(|dx| land(grid, px + dx, pz + dz).is_some()))
    };
    picks
        .iter()
        .map(|&(dx, dz)| (x + dx.clamp(-reach, reach), z + dz.clamp(-reach, reach)))
        .find(|(px, pz)| (*px, *pz) != (x, z) && roomy(*px, *pz))
        .or_else(|| nearest_land(grid, x, z, reach.max(48)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::Region;

    /// A 32 x 32 map of grass at y = 70 with a lake (water at y = 62) over x 20..28, z 4..12 and
    /// a tree's crown (leaves at y = 76) at (10, 10).
    fn grid() -> Grid {
        let mut g = Grid::new(Region {
            x0: 0,
            z0: 0,
            w: 32,
            h: 32,
        });
        for z in 0..32 {
            for x in 0..32 {
                let c = if (20..28).contains(&x) && (4..12).contains(&z) {
                    Cell::new(palette::index("water"), 62)
                } else if (x, z) == (10, 10) {
                    Cell::new(palette::index("leaves"), 76)
                } else {
                    Cell::new(palette::index("grass"), 70)
                };
                g.cells[(z * 32 + x) as usize] = c;
            }
        }
        g.known = g.cells.len();
        g
    }

    #[test]
    fn a_bot_on_a_tree_has_to_leave_it_and_one_under_it_has_not() {
        let g = grid();
        // the crown's top block is at y = 76, so a bot on it has its feet at 77
        assert_eq!(off_land(&g, 10, 10, 77), Some(Off::Crown));
        assert_eq!(off_land(&g, 10, 10, 71), None, "under the tree");
        assert_eq!(off_land(&g, 9, 10, 71), None, "beside it");
        assert_eq!(off_land(&g, 22, 6, 62), Some(Off::Water));
        assert_eq!(off_land(&g, -1, 10, 77), None, "off the map");
        // where it goes: the nearest land, right beside the trunk's crown
        assert_eq!(
            nearest_land(&g, 10, 10, 64).map(|p| (p.0 - 10).abs() + (p.1 - 10).abs()),
            Some(1)
        );
    }

    #[test]
    fn land_is_dry_ground_inside_the_map() {
        let g = grid();
        assert_eq!(land(&g, 3, 3), Some(70));
        assert_eq!(land(&g, 22, 6), None, "water");
        assert_eq!(land(&g, 10, 10), None, "a tree's crown");
        assert_eq!(land(&g, -1, 3), None);
        assert_eq!(land(&g, 3, 32), None);
        // a column no chunk has given yet is unknown, and nobody is sent there
        let mut blank = g.clone();
        blank.cells[5] = Cell::default();
        assert_eq!(land(&blank, 5, 0), None);
        assert!(in_water(&g, 22, 6) && !in_water(&g, 3, 3) && !in_water(&g, -5, 0));
    }

    #[test]
    fn a_bot_in_the_lake_is_sent_to_the_nearest_shore() {
        let g = grid();
        // from the lake's middle the nearest dry column is four away, on the x = 19 or 28 shore
        let (x, z) = nearest_land(&g, 23, 8, 48).unwrap();
        assert!(land(&g, x, z).is_some());
        assert_eq!((x - 23).abs().max((z - 8).abs()), 4);
        // on land it is where the bot already stands
        assert_eq!(nearest_land(&g, 3, 3, 48), Some((3, 3)));
        // a map of nothing but water has no shore
        let mut sea = g.clone();
        sea.cells
            .iter_mut()
            .for_each(|c| *c = Cell::new(palette::index("water"), 62));
        assert_eq!(nearest_land(&sea, 3, 3, 48), None);
        // A search that finds nothing looks at each square's edge once, not at every square
        // whole: 9,409 columns at a reach of 48 (whole squares were 156,849), 16,641 at the 64
        // a bot in water uses.
        assert_eq!(nearest_land_counted(&sea, 3, 3, 48), (None, 9_409));
        assert_eq!(nearest_land_counted(&sea, 3, 3, 64).1, 16_641);
        // far outside the map (a driven bot can be) it is the same bound, and finds the map's edge
        let (far, looked) = nearest_land_counted(&g, -40, 3, 64);
        assert_eq!(far.map(|(x, _)| x), Some(0));
        assert!(looked <= 16_641);
        // every column at exactly r away is looked at, and none twice
        for r in 1..6 {
            let before = nearest_land_counted(&sea, 3, 3, r - 1).1;
            assert_eq!(
                nearest_land_counted(&sea, 3, 3, r).1 - before,
                8 * r as usize
            );
        }
    }

    #[test]
    fn walks_end_on_dry_ground_with_room_to_build() {
        let g = grid();
        // picks in the lake, on its shore and beside the tree are passed over
        let t = walk_target(&g, 16, 8, 12, &[(6, 0), (3, 0), (-5, 1), (-9, -3)]).unwrap();
        assert_eq!(t, (7, 5));
        // with every pick in the water, the nearest dry column
        let t = walk_target(&g, 23, 8, 12, &[(0, 0), (1, 1), (2, -1)]).unwrap();
        assert!(land(&g, t.0, t.1).is_some());
        // a pick outside the reach is held to it
        assert_eq!(walk_target(&g, 5, 20, 4, &[(-100, 0)]), Some((1, 20)));
    }
}
