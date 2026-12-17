//! The tiles' latest screenshots, by content, for the frame socket's `GET /shot/...`
//! (fleet/PROTOCOL.md, "The frame socket").
//!
//! A worker writes a render's image to a staging file of its own (one per worker, written
//! after the answer is in hand and before the line that answers), and the module moves it
//! into the store under `<side>/<page>/<sha256>.jpg` when it reads that line. The module is the
//! store's only writer: it renames images in and removes them, so a tile's images change only
//! on the module's loop. The frame process only reads.
//!
//! Each tile keeps its [`KEPT_PER_TILE`] most recent distinct images: an image goes once four
//! other images of its tile have been the tile's latest since it last was. Everything is
//! under the run directory, which the reaper removes.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use fleet_core::renders::RendersPage;
use fleet_core::renders_wall::SIDES;

/// The distinct images a tile keeps: its latest and the three before it.
pub const KEPT_PER_TILE: usize = 4;

/// The store's directory under the run directory, and the workers' staging directory.
pub const STORE: &str = "shots";
pub const STAGING: &str = "shots-incoming";

/// Whether `sha` names an image: 64 lowercase hex digits.
pub fn is_sha256(sha: &str) -> bool {
    sha.len() == 64
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// An image's path in the store at `dir`.
pub fn image_path(dir: &Path, side: &str, page: &str, sha: &str) -> PathBuf {
    dir.join(side).join(page).join(format!("{sha}.jpg"))
}

/// Worker `index` of `side`'s staging file in the staging directory `dir`.
pub fn staging_file(dir: &Path, side: usize, index: usize) -> PathBuf {
    dir.join(format!("{}-{index}.jpg", SIDES[side]))
}

pub struct ShotStore {
    dir: PathBuf,
    staging: PathBuf,
    pages: Vec<String>,
    /// Per tile (`side * pages + page`), its kept images, the latest first.
    kept: Vec<VecDeque<String>>,
}

impl ShotStore {
    /// Make the store's directories under `run_dir` for `pages` on both sides.
    pub fn create(run_dir: &Path, pages: &[RendersPage]) -> std::io::Result<Self> {
        let dir = run_dir.join(STORE);
        let staging = run_dir.join(STAGING);
        crate::paths::ensure_dir(&staging)?;
        for side in SIDES {
            for page in pages {
                crate::paths::ensure_dir(dir.join(side).join(&page.id))?;
            }
        }
        Ok(ShotStore {
            dir,
            staging,
            pages: pages.iter().map(|p| p.id.clone()).collect(),
            kept: vec![VecDeque::new(); SIDES.len() * pages.len()],
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn staging_dir(&self) -> &Path {
        &self.staging
    }

    /// The staging file of worker `index` of `side`.
    pub fn staging(&self, side: usize, index: usize) -> PathBuf {
        staging_file(&self.staging, side, index)
    }

    /// Move `staged` into the store as the latest image of tile (`side`, `page`), and remove
    /// the tile's images past [`KEPT_PER_TILE`].
    pub fn put(
        &mut self,
        side: usize,
        page: usize,
        sha: &str,
        staged: &Path,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(is_sha256(sha), "{sha:?} is not a sha256");
        let id = self
            .pages
            .get(page)
            .ok_or_else(|| anyhow::anyhow!("no page {page}"))?;
        let path = image_path(&self.dir, SIDES[side], id, sha);
        std::fs::rename(staged, &path).map_err(|e| {
            anyhow::anyhow!("moving {} to {}: {e}", staged.display(), path.display())
        })?;
        let kept = &mut self.kept[side * self.pages.len() + page];
        kept.retain(|s| s != sha);
        kept.push_front(sha.to_string());
        while kept.len() > KEPT_PER_TILE {
            let gone = kept.pop_back().expect("longer than the limit");
            let path = image_path(&self.dir, SIDES[side], id, &gone);
            if let Err(e) = std::fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(target: "renders", "removing {}: {e}", path.display());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pages() -> Vec<RendersPage> {
        ["https://a.test/", "https://b.test/"]
            .iter()
            .map(|u| RendersPage {
                id: crate::fleet::renders::page_id(u),
                url: u.to_string(),
            })
            .collect()
    }

    fn sha(c: char) -> String {
        std::iter::repeat_n(c, 64).collect()
    }

    /// An image stays while its tile shows it and the three images after it, and is gone once
    /// the tile has moved on four images further. The same image again is not a further one,
    /// and another tile's images change nothing.
    #[test]
    fn an_image_is_gone_after_four_further_images_of_its_tile_and_never_before() {
        let run = tempfile::tempdir().unwrap();
        let mut store = ShotStore::create(run.path(), &pages()).unwrap();
        let put = |store: &mut ShotStore, side: usize, page: usize, c: char| {
            let staged = store.staging(side, 3);
            std::fs::write(&staged, format!("jpeg {c}")).unwrap();
            store.put(side, page, &sha(c), &staged).unwrap();
            assert!(!staged.exists(), "the staging file is moved, not copied");
        };
        let there = |store: &ShotStore, side: &str, page: &str, c: char| {
            image_path(store.dir(), side, page, &sha(c)).exists()
        };
        put(&mut store, 0, 0, 'a');
        assert_eq!(
            std::fs::read_to_string(image_path(store.dir(), "fcvm", "a.test", &sha('a'))).unwrap(),
            "jpeg a"
        );
        for (n, c) in ['b', 'c', 'd'].into_iter().enumerate() {
            put(&mut store, 0, 0, c);
            assert!(
                there(&store, "fcvm", "a.test", 'a'),
                "after {} further",
                n + 1
            );
            // the other side's tile of the same page, and another page, are not this tile
            put(&mut store, 1, 0, 'f');
            put(&mut store, 0, 1, 'e');
        }
        // the same image again moves nothing on
        put(&mut store, 0, 0, 'd');
        assert!(there(&store, "fcvm", "a.test", 'a'));
        put(&mut store, 0, 0, 'e');
        assert!(!there(&store, "fcvm", "a.test", 'a'), "four further images");
        for c in ['b', 'c', 'd', 'e'] {
            assert!(there(&store, "fcvm", "a.test", c), "{c}");
        }
        // an image shown again is kept from then on
        put(&mut store, 0, 0, 'b');
        put(&mut store, 0, 0, 'a');
        assert!(there(&store, "fcvm", "a.test", 'b') && there(&store, "fcvm", "a.test", 'a'));
        assert!(!there(&store, "fcvm", "a.test", 'c'));
        assert!(there(&store, "kitesurf", "a.test", 'f'));
        assert!(there(&store, "fcvm", "b.test", 'e'));
        // a name that is not a sha256 is refused, and its staged file stays where it is
        let staged = store.staging(0, 0);
        std::fs::write(&staged, "x").unwrap();
        assert!(store.put(0, 0, "../../x", &staged).is_err());
        assert!(store.put(0, 9, &sha('a'), &staged).is_err());
        assert!(staged.exists());
    }

    #[test]
    fn a_sha256_is_64_lowercase_hex_digits() {
        assert!(is_sha256(&sha('0')));
        assert!(is_sha256(&"0123456789abcdef".repeat(4)));
        assert!(!is_sha256(&"0123456789ABCDEF".repeat(4)));
        assert!(!is_sha256(&sha('0')[1..]));
        assert!(!is_sha256(&format!("{}g", &sha('0')[1..])));
    }
}
