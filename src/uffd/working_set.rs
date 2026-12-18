//! The restore working set: which pages of a snapshot a clone actually touches.
//!
//! A clone restored over UFFD starts with *nothing* resident and faults its way in one page
//! at a time. Every fault is a vCPU trap, a read from the uffd queue, and an ioctl — measured
//! at ~5.6 us marginal on this host, and a Chromium clone takes ~56,300 of them, so the
//! demand-paging tax is hundreds of milliseconds of pure latency before the guest does any
//! useful work.
//!
//! Clones of the same snapshot fault almost the same pages: across 8 clones of one snapshot
//! the pairwise page-set Jaccard median is 0.927 and 82.2% of the union is faulted by ALL 8.
//! What is *not* reproducible is the ORDER — only 8.6% of faults land on the page after the
//! previous one, which is why readahead and fault-around do nothing here. The set is stable
//! even though the sequence is not, so the thing worth persisting is the SET.
//!
//! This module records that set, keeps it beside the snapshot, and hands it back on the next
//! restore so the server can populate those pages up front instead of trapping for each one.
//!
//! # The set is a hint, never data
//!
//! A working set only ever says WHICH offsets to populate. The bytes always come from the
//! memory file being served right now, through the same code path a demand fault would use.
//! So a wrong, stale, or truncated set cannot corrupt a guest — the worst case is a wasted
//! copy of pages nobody asked for, plus the demand faults that still happen for the pages the
//! set missed. Every validation failure in here therefore degrades to "prefetch nothing and
//! re-record", never to an error that reaches the VM.
//!
//! # Why the image key is an identity tuple and not a content hash
//!
//! The key exists to stop a set recorded against one memory image from being replayed against
//! a different one. Because a mismatch can only waste work (see above), the key is sized to
//! that harm: SHA-256 over the exact snapshot `config.json` digest plus the memory file's
//! `(len, mtime)` with nanosecond mtime, which is one small read and one `stat`.
//! Hashing the image itself was measured at 1.5 GB/s on this host — 1.4 s for a 2 GiB snapshot,
//! paid on every `snapshot serve` startup — which is a far bigger cost than the mis-prefetch it
//! would prevent. Rewriting a snapshot (`snapshot create --tag` over an existing tag) always
//! writes a new file with a new mtime and a new config, so the stale set is dropped.
//!
//! The inode and device number are not part of the key. A store restored from a tar archive
//! (or copied with `cp -p`, `rsync -t`) holds the same bytes under a new inode and possibly a
//! new device, and keying on them made the first restore on every such host skip replay. Length
//! and nanosecond mtime survive that copy and still change on a rewrite. A copy that loses the
//! nanoseconds (tar's default format keeps whole seconds) misses, which is safe: the set is a
//! hint. A false match is also safe: it can only copy pages nobody asked for, since the bytes
//! always come from the served file.

use anyhow::{Context, Result};
use nix::fcntl::{Flock, FlockArg};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tracing::{debug, info, warn};

/// How many clones of one serve record into a generation's working set while it has none
/// ([`WorkingSetStore::admit_recorder`]). Several, so one clone killed early or atypical does
/// not decide the set alone; few, so the set stays one restore's working set.
pub const RECORDING_CLONES: u64 = 4;

/// Env var behind `snapshot serve --working-set-key`, and the only way to give the implicit
/// server inside `snapshot run` a key.
pub const WORKING_SET_KEY_ENV: &str = "FCVM_UFFD_WORKING_SET_KEY";

/// Which workload's working set a store records and replays (`--working-set-key`).
///
/// The server cannot tell its clones' workloads apart: nothing in the handshake says what a
/// clone will do or how long it will live. Without a key every serve of a snapshot shares one
/// set, so a population of long-held clones adds the pages it touches seconds or minutes in,
/// and every 1 s clone of another serve replays them. Measured on a 256 MiB guest: 8,883 pages
/// grew to 17,249 (7,082 of them first touched after 2 s), and the 1 s clones at 500 starts/s
/// went into direct reclaim. A keyed store has a sidecar of its own, so a recording of another
/// workload never adds a page to it or freezes it.
///
/// A key is `[a-z0-9][a-z0-9-]{0,62}`: it becomes part of a file name, so it holds no path
/// separator, no dot and nothing that could collide with the unkeyed sidecar's `.lock` and
/// `.<uuid>.tmp` files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkingSetKey(Option<String>);

impl WorkingSetKey {
    /// The one set every serve of the snapshot shares, as before keys existed.
    pub const UNKEYED: Self = Self(None);

    /// The most characters a key holds.
    pub const MAX_LEN: usize = 63;

    /// A key named `raw`, refused unless it is `[a-z0-9][a-z0-9-]{0,62}`.
    pub fn parse(raw: &str) -> Result<Self> {
        let bytes = raw.as_bytes();
        let valid = !bytes.is_empty()
            && bytes.len() <= Self::MAX_LEN
            && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
            && bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-');
        anyhow::ensure!(
            valid,
            "invalid working-set key {raw:?}: a key is 1 to {} characters of lowercase letters, \
             digits and '-', starting with a letter or a digit",
            Self::MAX_LEN
        );
        Ok(Self(Some(raw.to_string())))
    }

    /// From `--working-set-key`: unkeyed when not given.
    pub fn from_arg(raw: Option<&str>) -> Result<Self> {
        raw.map_or(Ok(Self::UNKEYED), Self::parse)
    }

    /// From [`WORKING_SET_KEY_ENV`], for the implicit server inside `snapshot run`: unkeyed
    /// when unset.
    pub fn from_env() -> Result<Self> {
        Self::from_env_value(std::env::var(WORKING_SET_KEY_ENV))
    }

    fn from_env_value(value: std::result::Result<String, std::env::VarError>) -> Result<Self> {
        match value {
            Ok(raw) => Self::parse(&raw)
                .with_context(|| format!("{WORKING_SET_KEY_ENV}={raw:?} is not a usable key")),
            Err(std::env::VarError::NotPresent) => Ok(Self::UNKEYED),
            Err(std::env::VarError::NotUnicode(raw)) => {
                anyhow::bail!("{WORKING_SET_KEY_ENV}={raw:?} is not valid UTF-8")
            }
        }
    }

    /// The key's name, `None` for the unkeyed set.
    pub fn name(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

/// The name, or `(none)` for the unkeyed set: no key can be `(none)`.
impl std::fmt::Display for WorkingSetKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name().unwrap_or("(none)"))
    }
}

/// Bitmap granularity, in bytes.
///
/// Fixed at 4 KiB rather than the clone's page size so ONE recorded set serves every clone of
/// a snapshot regardless of how its guest memory is backed: 4 KiB, ARM64 16 KiB, and 2 MiB
/// hugepage granules are all whole multiples of this, so a fault on any of them marks a whole
/// number of bits and a set recorded by a 4 KiB clone is directly usable by a 2 MiB one.
pub const GRANULE: u64 = 4096;

/// `magic || version || granule || mem_len || granules || image_key || tier_recordings`, then
/// the bitmap's u64 words, then one little-endian [`FirstTouch`] for each granule in the set,
/// in ascending granule order.
pub(crate) const HEADER_LEN: usize = 8 + 8 + 8 + 8 + 8 + 32 + TIERS * 8;
const MAGIC: &[u8; 8] = b"FCVMWSET";
pub(crate) const VERSION: u64 = 4;

/// When a granule was first touched: tenths of a second after the handshake of the clone that
/// touched it, plus one, saturating at `u16::MAX`. 0 means no time is known. Merging two
/// observations keeps the earlier time, so a set converges on the time the guest first needs
/// each page, whichever clone saw it first.
pub type FirstTouch = u16;

/// The [`FirstTouch`] of a fault `elapsed` after its clone's handshake.
pub fn first_touch_stamp(elapsed: std::time::Duration) -> FirstTouch {
    (elapsed.as_millis() / 100 + 1).min(u128::from(FirstTouch::MAX)) as FirstTouch
}

/// Upper bounds, in tenths of a second after the handshake, of the first-touch tiers replay
/// works through in order: the first half second, then each tier twice as long as the one
/// before. A granule with no known time goes in the tier after the last bound. Tiers keep
/// replay an ordered pass over bitmaps rather than a sort of millions of runs.
const TIER_BOUNDS: [FirstTouch; 10] = [5, 10, 20, 40, 80, 160, 320, 640, 1280, 2560];

/// Number of first-touch tiers, the last holding granules touched after the last bound or at
/// an unknown time.
pub const TIERS: usize = TIER_BOUNDS.len() + 1;

/// The tier of a granule first touched at `stamp`.
fn tier_of(stamp: FirstTouch) -> usize {
    if stamp == 0 {
        return TIERS - 1;
    }
    TIER_BOUNDS
        .iter()
        .position(|bound| stamp <= *bound)
        .unwrap_or(TIERS - 1)
}

/// Which first-touch tiers a recording's fault service stayed open through.
///
/// A recording whose window closed (`completed`) covered every tier its server can observe.
/// Otherwise it covered each bounded tier whose upper bound (`TIER_BOUNDS[t]`, in tenths of
/// a second) is at most `elapsed_open`, the time fault service ran with the window open.
pub(crate) fn covered_tiers(elapsed_open: Duration, completed: bool) -> [bool; TIERS] {
    if completed {
        return [true; TIERS];
    }
    let mut covered = [false; TIERS];
    for (tier, &bound_tenths) in TIER_BOUNDS.iter().enumerate() {
        if elapsed_open >= Duration::from_millis(u64::from(bound_tenths) * 100) {
            covered[tier] = true;
        }
    }
    covered
}

/// The earlier of two first-touch times, where 0 is unknown and loses to any known time.
fn earlier(a: FirstTouch, b: FirstTouch) -> FirstTouch {
    match (a, b) {
        (0, other) | (other, 0) => other,
        (a, b) => a.min(b),
    }
}

/// Refuse to even allocate a bitmap for an implausible memory file (1 TiB of 4 KiB granules
/// is a 32 MiB bitmap). Guards against a corrupt header turning into a huge allocation.
const MAX_MEM_LEN: u64 = 1 << 40;

/// Identity of the snapshot memory image a working set was recorded against.
///
/// See the module docs for why this combines the exact config digest with a `stat` tuple
/// instead of hashing the multi-gigabyte memory image.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ImageKey([u8; 32]);

impl ImageKey {
    /// The key of a memory image of `len` bytes, last modified at `mtime_sec` seconds and
    /// `mtime_nsec` nanoseconds, in the snapshot generation whose `config.json` has the
    /// SHA-256 `config_digest`. [`ImageKey::of`] takes the three facts from a `stat`;
    /// `snapshot import` takes them from an archive's manifest, which records them as they
    /// were on the exporting host.
    pub(crate) fn from_parts(
        config_digest: &[u8; 32],
        len: u64,
        mtime_sec: i64,
        mtime_nsec: i64,
    ) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(config_digest);
        hasher.update(len.to_le_bytes());
        hasher.update(mtime_sec.to_le_bytes());
        hasher.update(mtime_nsec.to_le_bytes());
        Self(hasher.finalize().into())
    }

    /// Derive the key of the memory image at `path`.
    pub fn of(path: &Path, config_digest: &[u8; 32]) -> Result<Self> {
        let meta = std::fs::metadata(path)
            .with_context(|| format!("stat-ing memory image {}", path.display()))?;
        Ok(Self::from_parts(
            config_digest,
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
        ))
    }

    /// Derive the key of the snapshot generation whose memory image and config are at these
    /// paths: the key [`WorkingSetStore::open`] binds a store to.
    pub fn of_generation(mem_path: &Path, config_path: &Path) -> Result<Self> {
        let config = std::fs::read(config_path).with_context(|| {
            format!(
                "reading snapshot generation config {}",
                config_path.display()
            )
        })?;
        let config_digest: [u8; 32] = Sha256::digest(&config).into();
        Self::of(mem_path, &config_digest)
    }
}

impl std::fmt::Debug for ImageKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for b in &self.0[..8] {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// Why the bytes of a sidecar are not the recorded working set of the image they were
/// decoded for. It prints as the rest of a sentence whose subject is the sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unusable {
    /// Not a whole sidecar: what is wrong with it.
    Malformed(&'static str),
    /// Written in another format version: the one it has.
    Version(u64),
    /// Recorded against a memory image of another length: the one it describes.
    ImageLength(u64),
    /// Recorded against another memory image or another generation's config.
    Key,
}

impl std::fmt::Display for Unusable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(why) => write!(f, "does not decode ({why})"),
            Self::Version(found) => write!(
                f,
                "has format version {found} and this build reads version {VERSION}"
            ),
            Self::ImageLength(found) => write!(
                f,
                "describes a memory image of {found} bytes, which is not the length it was \
                 checked against"
            ),
            Self::Key => write!(
                f,
                "was recorded against another memory image or another config than the ones \
                 it was checked against"
            ),
        }
    }
}

/// A contiguous run of snapshot memory, in file offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub offset: u64,
    pub len: u64,
}

/// A set of snapshot pages, as a bitmap over [`GRANULE`]-sized granules of the memory file,
/// with the time each granule was first touched.
///
/// A bitmap rather than a list of offsets because it dedupes for free (the same page faults
/// more than once across a clone's life), costs a fixed 32 KiB per GiB of guest memory, and
/// makes merging two clones' observations a word-wise OR. The first-touch times cost 512 KiB
/// per GiB, and merge by keeping the earlier time.
#[derive(Clone, PartialEq, Eq)]
pub struct PageSet {
    granules: u64,
    words: Vec<u64>,
    /// One [`FirstTouch`] per granule; meaningful only where the bit is set.
    first: Vec<FirstTouch>,
    /// Per-tier count of covering recordings ([`WorkingSetStore::finish_recording`]), each
    /// capped at [`RECORDING_CLONES`]. A tier is frozen once its count reaches
    /// [`RECORDING_CLONES`]; a merge keeps the larger count per tier.
    tier_recordings: [u64; TIERS],
}

/// Print the runs, not 32 KiB of hex: a failing assertion should say WHICH pages differ.
impl std::fmt::Debug for PageSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PageSet({} of {} granules) ", self.len(), self.granules)?;
        f.debug_list()
            .entries(
                self.runs()
                    .map(|r| format!("{:#x}..{:#x}", r.offset, r.offset + r.len)),
            )
            .finish()
    }
}

impl PageSet {
    /// An empty set covering a memory image of `mem_len` bytes.
    pub fn empty(mem_len: u64) -> Self {
        let granules = mem_len.div_ceil(GRANULE);
        Self {
            granules,
            words: vec![0; (granules as usize).div_ceil(64)],
            first: vec![0; granules as usize],
            tier_recordings: [0; TIERS],
        }
    }

    /// Which tiers have reached [`RECORDING_CLONES`] covering recordings and accept no new
    /// granules or stamp moves.
    pub(crate) fn frozen_tiers(&self) -> [bool; TIERS] {
        std::array::from_fn(|t| self.tier_recordings[t] >= RECORDING_CLONES)
    }

    /// Whether every tier is frozen.
    pub(crate) fn all_tiers_frozen(&self) -> bool {
        self.tier_recordings
            .iter()
            .all(|&count| count >= RECORDING_CLONES)
    }

    /// How many tiers are frozen.
    pub(crate) fn frozen_tier_count(&self) -> usize {
        self.tier_recordings
            .iter()
            .filter(|&&count| count >= RECORDING_CLONES)
            .count()
    }

    /// Number of granules currently in the set.
    pub fn len(&self) -> u64 {
        self.words.iter().map(|w| w.count_ones() as u64).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|w| *w == 0)
    }

    /// Bytes covered by the set.
    pub fn bytes(&self) -> u64 {
        self.len() * GRANULE
    }

    /// Mark the whole `[offset, offset + len)` range as touched.
    ///
    /// Ranges outside the image are ignored rather than rejected: this is called from the
    /// fault path, where a mapping that runs past the end of a truncated memory file is
    /// already handled (zero-filled) and must not become an error here.
    pub fn insert_range(&mut self, offset: u64, len: u64) {
        self.insert_range_at(offset, len, 0);
    }

    /// Mark `[offset, offset + len)` as touched at `stamp` (see [`FirstTouch`]). A granule that
    /// already has an earlier time keeps it.
    pub fn insert_range_at(&mut self, offset: u64, len: u64, stamp: FirstTouch) {
        let first = offset / GRANULE;
        let last = offset.saturating_add(len.max(1) - 1) / GRANULE;
        for granule in first..=last.min(self.granules.saturating_sub(1)) {
            if granule >= self.granules {
                break;
            }
            let bit = 1u64 << (granule % 64);
            let word = &mut self.words[(granule / 64) as usize];
            let time = &mut self.first[granule as usize];
            *time = if *word & bit == 0 {
                stamp
            } else {
                earlier(*time, stamp)
            };
            *word |= bit;
        }
    }

    /// The first-touch time of a granule in the set (0 when unknown or absent).
    #[cfg(test)]
    pub(crate) fn first_touch(&self, granule: u64) -> FirstTouch {
        if self.contains(granule) {
            self.first[granule as usize]
        } else {
            0
        }
    }

    /// Membership of a single granule. Serving only ever walks whole [`Run`]s, so this exists
    /// for the tests that pin down `insert_range`'s granule arithmetic.
    #[cfg(test)]
    fn contains(&self, granule: u64) -> bool {
        granule < self.granules
            && self.words[(granule / 64) as usize] & (1u64 << (granule % 64)) != 0
    }

    /// OR `other` into `self`, returning how many granules were newly added.
    ///
    /// Sets built for different image sizes merge over their overlap; the caller validates
    /// sizes, this just refuses to read or write out of bounds.
    pub fn union_from(&mut self, other: &PageSet) -> u64 {
        self.union_changes(other).0
    }

    /// [`union_from`](Self::union_from), also saying whether any granule already in the set
    /// took an earlier first-touch time or any tier count rose: `(added, changed)`.
    fn union_changes(&mut self, other: &PageSet) -> (u64, bool) {
        self.union_respecting_frozen(other, &[false; TIERS])
    }

    /// Union `other` into `self` while leaving every tier marked in `frozen` untouched: no new
    /// granule is added to a frozen tier, no granule already in a frozen tier changes its
    /// stamp, and no unfrozen granule's stamp moves into a frozen tier.
    fn union_respecting_frozen(&mut self, other: &PageSet, frozen: &[bool; TIERS]) -> (u64, bool) {
        let mut added = 0u64;
        let mut changed = false;
        let common = self.words.len().min(other.words.len());
        for i in 0..common {
            let theirs = other.words[i];
            if theirs == 0 {
                continue;
            }
            let mut bits = theirs;
            while bits != 0 {
                let bit_idx = bits.trailing_zeros() as usize;
                let mask = 1u64 << bit_idx;
                let granule = i * 64 + bit_idx;
                bits &= bits - 1;
                if granule as u64 >= self.granules {
                    continue;
                }
                let Some(&time) = other.first.get(granule) else {
                    continue;
                };
                if self.words[i] & mask == 0 {
                    if frozen[tier_of(time)] {
                        continue;
                    }
                    self.words[i] |= mask;
                    self.first[granule] = time;
                    added += 1;
                } else {
                    let mine = self.first[granule];
                    if frozen[tier_of(mine)] {
                        continue;
                    }
                    let kept = earlier(mine, time);
                    if kept != mine && !frozen[tier_of(kept)] {
                        self.first[granule] = kept;
                        changed = true;
                    }
                }
            }
        }
        // A larger recording count in any tier is a change to publish, like an earlier touch.
        for t in 0..TIERS {
            if other.tier_recordings[t] > self.tier_recordings[t] {
                self.tier_recordings[t] = other.tier_recordings[t];
                changed = true;
            }
        }
        (added, changed)
    }

    /// Reconcile `self` (an in-memory union) against `published` (the authoritative disk
    /// union): every tier frozen in `published` replaces `self`'s copy of that tier verbatim,
    /// dropping any granules or stamp moves `self` had accumulated into it, while unfrozen
    /// tiers union as usual.
    fn sync_from_published(&mut self, published: &PageSet) -> (u64, bool) {
        let frozen = published.frozen_tiers();
        let mut added = 0u64;
        let mut changed = false;
        let common = self.words.len().min(published.words.len());
        for i in 0..common {
            let mut bits = self.words[i] | published.words[i];
            while bits != 0 {
                let bit_idx = bits.trailing_zeros() as usize;
                let mask = 1u64 << bit_idx;
                let granule = i * 64 + bit_idx;
                bits &= bits - 1;
                if granule as u64 >= self.granules {
                    continue;
                }
                let in_self = self.words[i] & mask != 0;
                let in_pub = published.words[i] & mask != 0;
                let self_stamp = if in_self { self.first[granule] } else { 0 };
                let pub_stamp = if in_pub { published.first[granule] } else { 0 };
                if in_pub && frozen[tier_of(pub_stamp)] {
                    if !in_self {
                        self.words[i] |= mask;
                        self.first[granule] = pub_stamp;
                        added += 1;
                    } else if self_stamp != pub_stamp {
                        self.first[granule] = pub_stamp;
                        changed = true;
                    }
                } else if in_self && frozen[tier_of(self_stamp)] {
                    if in_pub {
                        self.first[granule] = pub_stamp;
                    } else {
                        self.words[i] &= !mask;
                        self.first[granule] = 0;
                    }
                    changed = true;
                } else if in_pub {
                    if !in_self {
                        self.words[i] |= mask;
                        self.first[granule] = pub_stamp;
                        added += 1;
                    } else {
                        let kept = earlier(self_stamp, pub_stamp);
                        if kept != self_stamp && !frozen[tier_of(kept)] {
                            self.first[granule] = kept;
                            changed = true;
                        }
                    }
                }
            }
        }
        for t in 0..TIERS {
            if published.tier_recordings[t] > self.tier_recordings[t] {
                self.tier_recordings[t] = published.tier_recordings[t];
                changed = true;
            }
        }
        (added, changed)
    }

    /// The set split by first-touch tier: one bitmap per tier, earliest first, each holding the
    /// granules first touched in that tier's interval (the last also those with no known time).
    /// Replay and the page cache warm-up walk the tiers in order, so the pages a clone needs
    /// first are mapped first. Costs one bitmap per tier, which the image size fixes.
    pub fn by_first_touch(&self) -> Vec<PageSet> {
        let mut tiers: Vec<PageSet> = (0..TIERS)
            .map(|_| PageSet {
                granules: self.granules,
                words: vec![0; self.words.len()],
                first: Vec::new(),
                tier_recordings: [0; TIERS],
            })
            .collect();
        for (i, word) in self.words.iter().enumerate() {
            let mut bits = *word;
            while bits != 0 {
                let granule = i * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let tier = tier_of(self.first.get(granule).copied().unwrap_or(0));
                tiers[tier].words[i] |= 1u64 << (granule % 64);
            }
        }
        tiers
    }

    /// Coalesce the set into as few contiguous runs as possible.
    ///
    /// For a Chromium clone this turns 56k scattered fault offsets into a few hundred bulk
    /// copies: the arrival ORDER of faults is scattered, but the SET is dense in runs. A large
    /// warmed guest coalesces far less (see `prefetch::plan`), so replay plans every run and
    /// never a fixed number of them.
    pub fn runs(&self) -> RunIter<'_> {
        RunIter {
            set: self,
            cursor: 0,
        }
    }

    /// First granule at or after `from` that is in the set.
    fn next_set(&self, from: u64) -> Option<u64> {
        let mut granule = from;
        while granule < self.granules {
            let word_idx = (granule / 64) as usize;
            let word = self.words[word_idx] >> (granule % 64);
            if word != 0 {
                let hit = granule + word.trailing_zeros() as u64;
                return (hit < self.granules).then_some(hit);
            }
            granule = (word_idx as u64 + 1) * 64;
        }
        None
    }

    /// First granule at or after `from` that is NOT in the set (capped at `granules`).
    fn next_clear(&self, from: u64) -> u64 {
        let mut granule = from;
        while granule < self.granules {
            let word_idx = (granule / 64) as usize;
            let word = !self.words[word_idx] >> (granule % 64);
            if word != 0 {
                return (granule + word.trailing_zeros() as u64).min(self.granules);
            }
            granule = (word_idx as u64 + 1) * 64;
        }
        self.granules
    }

    /// Serialise to the on-disk representation.
    fn encode(&self, key: &ImageKey, mem_len: u64) -> Vec<u8> {
        let mut buf = Vec::with_capacity(HEADER_LEN + self.words.len() * 8);
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&VERSION.to_le_bytes());
        buf.extend_from_slice(&GRANULE.to_le_bytes());
        buf.extend_from_slice(&mem_len.to_le_bytes());
        buf.extend_from_slice(&self.granules.to_le_bytes());
        buf.extend_from_slice(&key.0);
        for count in &self.tier_recordings {
            buf.extend_from_slice(&count.to_le_bytes());
        }
        for word in &self.words {
            buf.extend_from_slice(&word.to_le_bytes());
        }
        for (i, word) in self.words.iter().enumerate() {
            let mut bits = *word;
            while bits != 0 {
                let granule = i * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                buf.extend_from_slice(&self.first[granule].to_le_bytes());
            }
        }
        buf
    }

    /// Parse the on-disk representation, checking it describes `key`'s image.
    ///
    /// Every rejection is a `None` with a logged reason, not an error: a working set that
    /// does not apply is absent.
    fn decode(buf: &[u8], key: &ImageKey, mem_len: u64) -> Option<Self> {
        match Self::decode_recorded(buf, key, mem_len) {
            Ok(set) => Some(set),
            Err(why @ Unusable::Version(_)) => {
                warn!(target: "uffd", reason = %why, "ignoring recorded working set");
                None
            }
            Err(why) => {
                debug!(target: "uffd", reason = %why, "ignoring recorded working set");
                None
            }
        }
    }

    /// [`decode`](Self::decode) for a caller that reports why a sidecar does not apply:
    /// `snapshot import`, which decodes an archived sidecar under the key of the exporting
    /// host's image before it writes the set under the installed image's key.
    pub(crate) fn decode_recorded(
        buf: &[u8],
        key: &ImageKey,
        mem_len: u64,
    ) -> Result<Self, Unusable> {
        let reject =
            |why: &'static str| -> Result<Self, Unusable> { Err(Unusable::Malformed(why)) };
        let u64_at = |off: usize| u64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
        // Check magic + version before the v4 header length: a valid v3 sidecar for a small
        // image (80-byte header) can be shorter than v4's header and must report Version(3).
        if buf.len() >= 16 && &buf[0..8] == MAGIC && u64_at(8) != VERSION {
            return Err(Unusable::Version(u64_at(8)));
        }
        if buf.len() < HEADER_LEN {
            return reject("file shorter than header");
        }
        if &buf[0..8] != MAGIC {
            return reject("bad magic");
        }
        if u64_at(16) != GRANULE {
            return reject("different granule");
        }
        if u64_at(24) != mem_len {
            return Err(Unusable::ImageLength(u64_at(24)));
        }
        let granules = u64_at(32);
        if granules != mem_len.div_ceil(GRANULE) {
            return reject("granule count does not match image size");
        }
        if buf[40..72] != key.0 {
            return Err(Unusable::Key);
        }
        let words = (granules as usize).div_ceil(64);
        if buf.len() < HEADER_LEN + words * 8 {
            return reject("truncated bitmap");
        }
        let mut set = Self {
            granules,
            words: Vec::with_capacity(words),
            first: vec![0; granules as usize],
            // Clamped: each tier's count is only compared with the bound, and a corrupt one
            // must not overflow `completed + in_flight`.
            tier_recordings: std::array::from_fn(|t| u64_at(72 + t * 8).min(RECORDING_CLONES)),
        };
        for i in 0..words {
            let off = HEADER_LEN + i * 8;
            set.words
                .push(u64::from_le_bytes(buf[off..off + 8].try_into().unwrap()));
        }
        // Bits past the end of the image would produce runs outside the file.
        if granules % 64 != 0 {
            let tail = &mut set.words[words - 1];
            *tail &= u64::MAX >> (64 - granules % 64);
        }
        let members = set.len() as usize;
        let times_at = HEADER_LEN + words * 8;
        if buf.len() < times_at + members * 2 {
            return reject("truncated first-touch times");
        }
        if buf.len() > times_at + members * 2 {
            return reject("bytes after the first-touch times");
        }
        let mut next = times_at;
        for (i, word) in set.words.iter().enumerate() {
            let mut bits = *word;
            while bits != 0 {
                let granule = i * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                set.first[granule] = u16::from_le_bytes([buf[next], buf[next + 1]]);
                next += 2;
            }
        }
        Ok(set)
    }
}

/// Iterator over the maximal contiguous runs of a [`PageSet`].
pub struct RunIter<'a> {
    set: &'a PageSet,
    cursor: u64,
}

impl Iterator for RunIter<'_> {
    type Item = Run;

    fn next(&mut self) -> Option<Run> {
        let start = self.set.next_set(self.cursor)?;
        let end = self.set.next_clear(start);
        self.cursor = end;
        Some(Run {
            offset: start * GRANULE,
            len: (end - start) * GRANULE,
        })
    }
}

/// The runs of a [`PageSet`] in first-touch order: every run of the earliest tier in
/// ascending offset, then every run of the next tier, and so on (see
/// [`PageSet::by_first_touch`]). Runs of different tiers are never joined, so a run is
/// contiguous within its tier.
pub struct OrderedRuns {
    tiers: Arc<Vec<PageSet>>,
    tier: usize,
    cursor: u64,
}

impl OrderedRuns {
    pub fn new(set: &PageSet) -> Self {
        Self::from_tiers(Arc::new(set.by_first_touch()))
    }

    /// The runs of a set already split by [`PageSet::by_first_touch`].
    pub fn from_tiers(tiers: Arc<Vec<PageSet>>) -> Self {
        Self {
            tiers,
            tier: 0,
            cursor: 0,
        }
    }

    /// The tier of the run [`next`](Iterator::next) returned last.
    pub fn tier(&self) -> usize {
        self.tier
    }

    /// How far into its current tier this iterator has read, in bytes.
    #[cfg(test)]
    pub(crate) fn position(&self) -> u64 {
        self.cursor * GRANULE
    }
}

impl Iterator for OrderedRuns {
    type Item = Run;

    fn next(&mut self) -> Option<Run> {
        loop {
            let set = self.tiers.get(self.tier)?;
            let Some(start) = set.next_set(self.cursor) else {
                self.tier += 1;
                self.cursor = 0;
                continue;
            };
            let end = set.next_clear(start);
            self.cursor = end;
            return Some(Run {
                offset: start * GRANULE,
                len: (end - start) * GRANULE,
            });
        }
    }
}

/// What a merge did, for logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeOutcome {
    /// Granules in the union after merging.
    pub total: u64,
    /// Granules this clone contributed that nothing had recorded before.
    pub added: u64,
    /// Whether the union was written back to disk (only when it grew).
    pub persisted: bool,
    /// The image at the memory path is no longer the one we served, so nothing was published.
    /// Happens when a snapshot tag is recreated while this serve process is still running: the
    /// server keeps its open (old) inode, but the working-set path now belongs to the NEW
    /// image, and publishing our bitmap there would clobber the new generation's record.
    pub superseded: bool,
}

/// One clone-completion notification for the persistence worker.
///
/// The bitmap itself is already merged into [`WorkingSetStore::known`] before this is queued;
/// the request is only a coalescible prompt to publish the latest in-memory union.
struct PersistRequest {
    vm_id: String,
    faulted_pages: u64,
    learned_pages: u64,
}

/// A non-blocking front end to the on-disk working-set hint.
///
/// One detached OS thread owns filesystem persistence for a served snapshot. Tokio does not
/// own or join that thread, so a stuck filesystem cannot retain a clone's admission slot or
/// prevent the async runtime from shutting down. The one-entry channel is intentionally
/// bounded: every caller first unions its observations into `known`, so a queued request will
/// publish all later observations too and additional requests can be safely coalesced.
#[derive(Clone)]
pub(crate) struct WorkingSetPersistence {
    store: Arc<WorkingSetStore>,
    requests: SyncSender<PersistRequest>,
    pending: Arc<Pending>,
}

/// Requests sent to the worker that it has not finished. A request that coalesces behind a
/// queued one is covered by that one, so it is not counted.
#[derive(Default)]
struct Pending {
    count: Mutex<u64>,
    finished: Condvar,
}

impl Pending {
    fn add(&self) {
        *self.count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    }

    fn done(&self) {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        self.finished.notify_all();
    }

    /// Wait up to `timeout` for every counted request to finish. True when none is left.
    fn wait(&self, timeout: Duration) -> bool {
        let count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        let (count, _) = self
            .finished
            .wait_timeout_while(count, timeout, |count| *count > 0)
            .unwrap_or_else(|e| e.into_inner());
        *count == 0
    }
}

impl WorkingSetPersistence {
    pub(crate) fn new(store: Arc<WorkingSetStore>) -> Result<Self> {
        let (requests, receiver) = sync_channel(1);
        let worker_store = Arc::clone(&store);
        let pending = Arc::new(Pending::default());
        let worker_pending = Arc::clone(&pending);
        let worker = std::thread::Builder::new()
            .name("fcvm-ws-write".to_string())
            .spawn(move || persistence_worker(worker_store, receiver, worker_pending))
            .context("spawning working-set persistence worker")?;
        // Deliberately detach: unlike Tokio's blocking pool, a stuck hint writer must not be
        // joined during runtime/process teardown. Shutdown waits for it with a bound instead
        // (`drain`).
        drop(worker);
        Ok(Self {
            store,
            requests,
            pending,
        })
    }

    /// Wait up to `timeout` for the publications already scheduled to finish, so a server
    /// that stops right after its last clone exits still writes what that clone recorded.
    /// Without the wait the process exits with the union only in memory, and the next
    /// server finds no working set: on a 128 GiB guest stopped this way after each clone,
    /// four restores in a row replayed nothing. True when nothing is left to write; false
    /// when the writer is still busy at the deadline (a stuck filesystem), in which case the
    /// union is lost, as before.
    pub(crate) fn drain(&self, timeout: Duration) -> bool {
        self.pending.wait(timeout)
    }

    /// [`Self::drain`], then, when the last publication was skipped because the sidecar was
    /// busy, one more publication, drained within what is left of `timeout`. A publication
    /// that was queued or still running when the last clone's handler exited can find the
    /// sidecar busy after that handler's own retry, and with no clone left nothing else would
    /// try again before the process exits. True when nothing is left to write.
    pub(crate) fn drain_and_retry(&self, vm_id: &str, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        if !self.drain(timeout) {
            return false;
        }
        if !self
            .store
            .unpublished
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return true;
        }
        self.prompt(vm_id, 0, 0);
        self.drain(deadline.saturating_duration_since(std::time::Instant::now()))
    }

    /// Merge `observed` into memory and non-blockingly prompt the worker to publish it.
    #[cfg(test)]
    pub(crate) fn schedule(&self, vm_id: &str, observed: PageSet) {
        let faulted_pages = observed.len();
        let learned_pages = self.store.remember(&observed);
        self.prompt(vm_id, faulted_pages, learned_pages);
    }

    /// End one clone's recording ([`WorkingSetStore::finish_recording`]) and prompt the
    /// worker to publish it when the recording changed the union or a previous publication was
    /// skipped.
    pub(crate) fn finish(&self, vm_id: &str, observed: PageSet, covered: [bool; TIERS]) {
        let faulted_pages = observed.len();
        let (learned_pages, changed) = self.store.finish_recording_outcome(&observed, covered);
        if learned_pages > 0
            || changed
            || self.store.has_unpublished_changes()
            || self
                .store
                .unpublished
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.prompt(vm_id, faulted_pages, learned_pages);
        }
    }

    /// Prompt the worker again when its last publication did not land: a busy sidecar skips
    /// a publication, and without a retry the fourth recording's count would wait for the
    /// next serve. The fault handler calls this on its progress tick and when its clone
    /// exits, and a stopping server through [`Self::drain_and_retry`].
    pub(crate) fn retry_if_unpublished(&self, vm_id: &str) {
        if self
            .store
            .unpublished
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.prompt(vm_id, 0, 0);
        }
    }

    fn prompt(&self, vm_id: &str, faulted_pages: u64, learned_pages: u64) {
        let request = PersistRequest {
            vm_id: vm_id.to_string(),
            faulted_pages,
            learned_pages,
        };
        // Counted before the send, so the worker cannot finish it first.
        self.pending.add();
        match self.requests.try_send(request) {
            Ok(()) => {}
            Err(TrySendError::Full(request)) => {
                self.pending.done();
                debug!(
                    target: "uffd",
                    vm_id = %request.vm_id,
                    faulted_pages = request.faulted_pages,
                    learned_pages = request.learned_pages,
                    "coalesced working-set persistence behind the queued union"
                )
            }
            Err(TrySendError::Disconnected(request)) => {
                self.pending.done();
                warn!(
                    target: "uffd",
                    vm_id = %request.vm_id,
                    faulted_pages = request.faulted_pages,
                    learned_pages = request.learned_pages,
                    "working-set persistence worker is unavailable; restore remains demand-page safe"
                )
            }
        }
    }
}

fn persistence_worker(
    store: Arc<WorkingSetStore>,
    receiver: Receiver<PersistRequest>,
    pending: Arc<Pending>,
) {
    while let Ok(request) = receiver.recv() {
        failpoint::hit("working_set.pre_persist");
        persist_one(&store, &request);
        pending.done();
    }
}

fn persist_one(store: &WorkingSetStore, request: &PersistRequest) {
    match store.try_persist_known() {
        Ok(Some(outcome)) => info!(
            target: "uffd",
            vm_id = %request.vm_id,
            working_set_key = %store.workload,
            faulted_pages = request.faulted_pages,
            learned_pages = request.learned_pages,
            known_pages = outcome.total,
            persisted = outcome.persisted,
            superseded = outcome.superseded,
            "merged this clone's faults into the snapshot's working set"
        ),
        Ok(None) => debug!(
            target: "uffd",
            vm_id = %request.vm_id,
            working_set_key = %store.workload,
            faulted_pages = request.faulted_pages,
            learned_pages = request.learned_pages,
            "working-set sidecar is busy; retained the union in memory"
        ),
        Err(error) => warn!(
            target: "uffd",
            vm_id = %request.vm_id,
            working_set_key = %store.workload,
            faulted_pages = request.faulted_pages,
            learned_pages = request.learned_pages,
            error = ?error,
            "could not persist the working set; restore remains demand-page safe"
        ),
    }
}

/// The working set stored beside a snapshot's memory image.
///
/// One store per served snapshot, shared by every clone the server hosts. It holds the union
/// of everything known about the image — what was on disk at startup, plus what each clone has
/// contributed since — so a clone that starts later in the same server benefits from what an
/// earlier clone already discovered without a round trip through the filesystem.
pub struct WorkingSetStore {
    path: PathBuf,
    /// The memory image this set describes. Kept so the identity can be re-checked at publish
    /// time — the path may name a different image by then (see `MergeOutcome::superseded`).
    mem_path: PathBuf,
    /// Exact config bytes bind the hint to one atomically installed snapshot generation,
    /// independently of filesystem inode reuse or timestamp granularity.
    generation_config_path: PathBuf,
    generation_config_digest: [u8; 32],
    /// Stable sibling generation lock used by snapshot create/delete/restore.
    ///
    /// A merge takes this shared before it re-identifies the memory image and keeps it
    /// through the atomic sidecar publication. Without that single critical section, a
    /// creator could replace the snapshot after the identity check but before `rename`, and
    /// the old server would publish its bitmap into the new generation.
    generation_lock_path: PathBuf,
    lock_path: PathBuf,
    key: ImageKey,
    /// The workload this store records and replays for, which names its sidecar.
    workload: WorkingSetKey,
    mem_len: u64,
    known: Mutex<PageSet>,
    /// Per-tier covering recordings, the sidecar's and this server's
    /// ([`WorkingSetStore::finish_recording`]). A tier freezes at [`RECORDING_CLONES`]; once
    /// every tier reaches [`RECORDING_CLONES`] the store admits no more recorders.
    tier_completed: [std::sync::atomic::AtomicU64; TIERS],
    /// Clones of this server recording now ([`WorkingSetStore::admit_recorder`]).
    in_flight: std::sync::atomic::AtomicU64,
    /// Per-tier covering recordings this server finished, and how many of them a publication
    /// has added to the sidecar's counts. A publication adds the difference to each tier's
    /// count on disk, so servers that record at the same time sum their recordings.
    local_tier_completed: [std::sync::atomic::AtomicU64; TIERS],
    published_tier_completed: [std::sync::atomic::AtomicU64; TIERS],
    /// Monotonic version bumped under `known` whenever local in-memory state changes, and the
    /// highest version confirmed written (or matching disk) for the current snapshot generation.
    /// When `dirty_version > published_version` (e.g. after a transient write error), the next
    /// recording finish prompts the persistence worker even if that recording itself is a no-op.
    dirty_version: std::sync::atomic::AtomicU64,
    published_version: std::sync::atomic::AtomicU64,
    /// The last publication attempt was skipped because the sidecar was busy;
    /// [`WorkingSetPersistence::retry_if_unpublished`] tries again.
    unpublished: std::sync::atomic::AtomicBool,
    /// `known` split by first-touch tier, for replay. Splitting a large set scans every
    /// granule (about 144 ms for a dense 128 GiB guest), so it is done when the set is loaded
    /// and on a thread of its own after the set changes, never on a clone's fault path.
    ordered: Arc<Mutex<OrderedTiers>>,
}

/// A cached [`PageSet::by_first_touch`] of the store's union, and which change of the union
/// it was split from.
#[derive(Default)]
struct OrderedTiers {
    /// Bumped by every change of the union.
    version: u64,
    /// The version `tiers` was split from.
    split_from: u64,
    tiers: Option<Arc<Vec<PageSet>>>,
}

impl WorkingSetStore {
    /// Path of the working set recorded beside the memory image at `mem_file_path` for the
    /// workload `workload`: `memory.bin.working-set` unkeyed, `memory.bin.working-set@NAME`
    /// for a key.
    pub fn path_for(mem_file_path: &Path, workload: &WorkingSetKey) -> PathBuf {
        let mut name = mem_file_path.file_name().unwrap_or_default().to_os_string();
        name.push(".working-set");
        if let Some(key) = workload.name() {
            name.push("@");
            name.push(key);
        }
        mem_file_path.with_file_name(name)
    }

    /// The workload this store records and replays for.
    pub fn workload(&self) -> &WorkingSetKey {
        &self.workload
    }

    /// Open (and load, if present and applicable) the working set for a memory image.
    ///
    /// Never fails because of the recorded file: an unreadable, stale or corrupt one leaves an
    /// empty store, which prefetches nothing and re-records from scratch. The exact config,
    /// memory identity, and sidecar are read under the snapshot's shared generation lease so
    /// a creator cannot mix generations during startup.
    pub fn open(
        mem_file_path: &Path,
        mem_len: u64,
        generation_config_path: &Path,
        generation_lock_path: &Path,
        workload: &WorkingSetKey,
    ) -> Result<Self> {
        let generation_file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(generation_lock_path)
            .with_context(|| {
                format!(
                    "opening snapshot generation lock {}",
                    generation_lock_path.display()
                )
            })?;
        let generation_lock = Flock::lock(generation_file, FlockArg::LockShared)
            .map_err(|(_, err)| err)
            .context("locking snapshot generation while opening its working set")?;
        let store = Self::open_held_generation(
            mem_file_path,
            mem_len,
            generation_config_path,
            generation_lock_path,
            workload,
        );
        generation_lock.unlock().map_err(|(_, err)| err).ok();
        store
    }

    /// [`Self::open`] for a caller that holds the generation's lock itself: a second `flock` on
    /// it from this process would wait on an exclusive one.
    pub(crate) fn open_held_generation(
        mem_file_path: &Path,
        mem_len: u64,
        generation_config_path: &Path,
        generation_lock_path: &Path,
        workload: &WorkingSetKey,
    ) -> Result<Self> {
        anyhow::ensure!(
            mem_len <= MAX_MEM_LEN,
            "memory image {} is {mem_len} bytes, past the {MAX_MEM_LEN}-byte working-set limit",
            mem_file_path.display()
        );
        let generation_config = std::fs::read(generation_config_path).with_context(|| {
            format!(
                "reading snapshot generation config {}",
                generation_config_path.display()
            )
        })?;
        let generation_config_digest: [u8; 32] = Sha256::digest(&generation_config).into();
        let key = ImageKey::of(mem_file_path, &generation_config_digest)?;
        let path = Self::path_for(mem_file_path, workload);
        let lock_path = sidecar_lock_path(&path);

        let known = match read_set(&path, &key, mem_len) {
            Some(set) => {
                info!(
                    target: "uffd",
                    path = %path.display(),
                    pages = set.len(),
                    mib = set.bytes() / (1024 * 1024),
                    frozen_tiers = set.frozen_tier_count(),
                    frozen = set.all_tiers_frozen(),
                    key = ?key,
                    working_set_key = %workload,
                    "loaded recorded restore working set"
                );
                if hint_covers_most_of_the_image(set.bytes(), mem_len) {
                    warn!(
                        target: "uffd",
                        path = %path.display(),
                        hint_mib = set.bytes() / (1024 * 1024),
                        guest_mib = mem_len / (1024 * 1024),
                        "recorded working set covers more than half the guest, which looks \
                         like a lifetime footprint rather than a restore working set (issue \
                         #858); replay will populate all of it. To re-record: stop the serve \
                         process, delete the sidecar, then restart the serve. Deleting it \
                         while a serve is running does not repair that server; the loaded \
                         hint stays in its in-memory union, and while it has fewer than four \
                         complete recordings the persistence worker can write it back."
                    );
                }
                set
            }
            None => PageSet::empty(mem_len),
        };

        Ok(Self {
            path,
            mem_path: mem_file_path.to_path_buf(),
            generation_config_path: generation_config_path.to_path_buf(),
            generation_config_digest,
            generation_lock_path: generation_lock_path.to_path_buf(),
            lock_path,
            key,
            workload: workload.clone(),
            mem_len,
            ordered: Arc::new(Mutex::new(OrderedTiers {
                version: 0,
                split_from: 0,
                tiers: Some(Arc::new(known.by_first_touch())),
            })),
            tier_completed: std::array::from_fn(|t| {
                std::sync::atomic::AtomicU64::new(known.tier_recordings[t])
            }),
            in_flight: std::sync::atomic::AtomicU64::new(0),
            local_tier_completed: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            published_tier_completed: std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)),
            dirty_version: std::sync::atomic::AtomicU64::new(0),
            published_version: std::sync::atomic::AtomicU64::new(0),
            unpublished: std::sync::atomic::AtomicBool::new(false),
            known: Mutex::new(known),
        })
    }

    /// Write `set` as the recorded working set of the snapshot generation whose memory image
    /// and config are at these paths, replacing any, for a caller that holds that generation's
    /// lock exclusively: `snapshot create` calls it after publishing the snapshot and before it
    /// gives the lock back.
    ///
    /// No serve can open the generation's store or publish into it while that lock is held,
    /// so the set is on disk before any serve of the generation loads one. This takes no
    /// generation lock of its own: the caller already holds it, and a second `flock` on it
    /// from this process through another descriptor would wait on the caller. The sidecar's
    /// own lock still orders the write against any other writer.
    pub(crate) fn seed_held_generation(
        mem_file_path: &Path,
        mem_len: u64,
        generation_config_path: &Path,
        set: &PageSet,
    ) -> Result<()> {
        let (path, key) = Self::seed_target(mem_file_path, mem_len, generation_config_path)?;
        let lock_file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(sidecar_lock_path(&path))
            .with_context(|| format!("opening the working-set lock for {}", path.display()))?;
        let lock = Flock::lock(lock_file, FlockArg::LockExclusive)
            .map_err(|(_, err)| err)
            .context("locking working set")?;
        let result = write_set(&path, set, &key, mem_len);
        lock.unlock().map_err(|(_, err)| err).ok();
        result
    }

    /// Write `set` as the recorded working set of a snapshot generation that is staged and
    /// has no name yet: `snapshot import` calls it on its staging directory, after it has
    /// written the generation's config and before it syncs the directory and renames it to
    /// the tag.
    ///
    /// The caller must hold the tag's lock exclusively, and the directory must not have the
    /// tag's name yet: this takes no lock and makes no lock file, so it is safe only while
    /// the sidecar has no other writer and no reader. A staging directory under that lock
    /// has neither until the rename, which publishes the sidecar whole with the rest of the
    /// generation.
    ///
    /// The key is the one [`WorkingSetStore::open`] derives once the directory has its
    /// name: the config's bytes and the memory image's length and modification time, none
    /// of which the rename changes.
    pub(crate) fn seed_staged_generation(
        mem_file_path: &Path,
        mem_len: u64,
        generation_config_path: &Path,
        set: &PageSet,
    ) -> Result<()> {
        let (path, key) = Self::seed_target(mem_file_path, mem_len, generation_config_path)?;
        write_set(&path, set, &key, mem_len)
    }

    /// Where a seeded set is written and the key it is written under.
    fn seed_target(
        mem_file_path: &Path,
        mem_len: u64,
        generation_config_path: &Path,
    ) -> Result<(PathBuf, ImageKey)> {
        anyhow::ensure!(
            mem_len <= MAX_MEM_LEN,
            "memory image {} is {mem_len} bytes, past the {MAX_MEM_LEN}-byte working-set limit",
            mem_file_path.display()
        );
        let key = ImageKey::of_generation(mem_file_path, generation_config_path)?;
        Ok((Self::path_for(mem_file_path, &WorkingSetKey::UNKEYED), key))
    }

    /// The set to prefetch for a clone starting now.
    pub fn to_prefetch(&self) -> PageSet {
        self.known.lock().expect("working set mutex").clone()
    }

    /// The set to prefetch for a clone starting now, split by first-touch tier. The split is the
    /// cached one when it is current, which is the usual case: it was made when the set loaded
    /// or after its last change. Otherwise it is made here.
    pub fn to_prefetch_ordered(&self) -> Arc<Vec<PageSet>> {
        let known = self.known.lock().expect("working set mutex");
        let mut ordered = self.ordered.lock().expect("working set order mutex");
        if ordered.split_from == ordered.version {
            if let Some(tiers) = &ordered.tiers {
                return tiers.clone();
            }
        }
        let tiers = Arc::new(known.by_first_touch());
        ordered.split_from = ordered.version;
        ordered.tiers = Some(tiers.clone());
        tiers
    }

    /// Split the union again on a thread of its own after it changed. A split that a later
    /// change made stale is dropped.
    fn resplit_after_change(&self, known: &PageSet) {
        let version = {
            let mut ordered = self.ordered.lock().expect("working set order mutex");
            ordered.version += 1;
            ordered.version
        };
        let set = known.clone();
        let ordered = self.ordered.clone();
        let spawned = std::thread::Builder::new()
            .name("fcvm-ws-order".into())
            .spawn(move || {
                let tiers = Arc::new(set.by_first_touch());
                let mut ordered = ordered.lock().expect("working set order mutex");
                if ordered.version == version {
                    ordered.split_from = version;
                    ordered.tiers = Some(tiers);
                }
            });
        if let Err(error) = spawned {
            debug!(target: "uffd", %error, "the working-set order split runs on the next clone instead");
        }
    }

    /// An empty set sized for this image, for a clone to record into.
    pub fn recorder(&self) -> PageSet {
        PageSet::empty(self.mem_len)
    }

    /// Lowest covering-recording count across all tiers: the bound for admitting recorders.
    fn min_tier_completed(&self) -> u64 {
        self.tier_completed
            .iter()
            .map(|c| c.load(std::sync::atomic::Ordering::SeqCst))
            .min()
            .unwrap_or(0)
    }

    /// Whether the in-memory union has changes not yet confirmed published to disk.
    fn has_unpublished_changes(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        self.dirty_version.load(SeqCst) > self.published_version.load(SeqCst)
    }

    fn log_frozen(&self, known: &PageSet) {
        info!(
            target: "uffd",
            path = %self.path.display(),
            working_set_key = %self.workload,
            pages = known.len(),
            frozen_tiers = known.frozen_tier_count(),
            "froze the recorded working set: no clone of this snapshot generation records \
             into it now; to re-record, stop the serve, delete the sidecar and start it again"
        );
    }

    /// A recorder for one more clone, or None when the set takes no more recordings: every
    /// tier already holds [`RECORDING_CLONES`] covering recordings, or the least-covered tier
    /// plus in-flight recorders in this server reaches [`RECORDING_CLONES`]. The clone gives
    /// the slot back through [`finish_recording`](Self::finish_recording).
    ///
    /// Before this bound every clone's recording window was unioned in, so the set grew with
    /// every clone (issue #955).
    pub fn admit_recorder(&self) -> Option<PageSet> {
        use std::sync::atomic::Ordering::SeqCst;
        let in_flight = self.in_flight.fetch_add(1, SeqCst);
        if self.min_tier_completed() + in_flight >= RECORDING_CLONES {
            self.in_flight.fetch_sub(1, SeqCst);
            return None;
        }
        Some(self.recorder())
    }

    /// Add a recording clone's observations to the in-process union and give its slot back.
    /// Tiers already frozen locally accept no new granules or stamp moves. Each tier marked in
    /// `covered` increments its recording count when the recording observed a fault or the
    /// store already held pages to replay (an empty clone on an empty store leaves its slot to
    /// the next clone). Returns how many granules were new.
    pub(crate) fn finish_recording(&self, observed: &PageSet, covered: [bool; TIERS]) -> u64 {
        self.finish_recording_outcome(observed, covered).0
    }

    fn finish_recording_outcome(&self, observed: &PageSet, covered: [bool; TIERS]) -> (u64, bool) {
        use std::sync::atomic::Ordering::SeqCst;
        let mut known = self.known.lock().expect("working set mutex");
        let locally_frozen = known.frozen_tiers();
        let was_all_frozen = known.all_tiers_frozen();
        let (added, mut changed) = known.union_respecting_frozen(observed, &locally_frozen);
        if !observed.is_empty() || !known.is_empty() {
            for (tier, &was_covered) in covered.iter().enumerate() {
                if was_covered && known.tier_recordings[tier] < RECORDING_CLONES {
                    self.local_tier_completed[tier].fetch_add(1, SeqCst);
                    let count =
                        (self.tier_completed[tier].fetch_add(1, SeqCst) + 1).min(RECORDING_CLONES);
                    if count > known.tier_recordings[tier] {
                        known.tier_recordings[tier] = count;
                        changed = true;
                    }
                }
            }
            if !was_all_frozen && known.all_tiers_frozen() {
                self.log_frozen(&known);
            }
        }
        // Saturating: a recorder made by `recorder()` rather than admitted holds no slot. A
        // compare-exchange loop, because `fetch_update` is deprecated in Rust 1.100 and its
        // replacement `try_update` is newer than the crate's MSRV.
        let mut n = self.in_flight.load(SeqCst);
        while let Err(current) =
            self.in_flight
                .compare_exchange_weak(n, n.saturating_sub(1), SeqCst, SeqCst)
        {
            n = current;
        }
        if added > 0 || changed {
            self.dirty_version.fetch_add(1, SeqCst);
            self.resplit_after_change(&known);
        }
        (added, changed)
    }

    #[cfg(test)]
    pub(crate) fn sidecar_path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    pub(crate) fn sidecar_lock_path(&self) -> &Path {
        &self.lock_path
    }

    /// Add one clone's observations to the in-process union without touching the filesystem.
    #[cfg(test)]
    fn remember(&self, observed: &PageSet) -> u64 {
        let mut known = self.known.lock().expect("working set mutex");
        let (added, made_earlier) = known.union_changes(observed);
        // An unchanged union keeps its split: a new one would put the next clone's split back
        // on its fault path until the thread finished.
        if added > 0 || made_earlier {
            self.dirty_version
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.resplit_after_change(&known);
        }
        added
    }

    /// Merge one clone's observations into the union and persist it if it grew.
    ///
    /// Two clones of a snapshot fault nearly the same pages, so in the steady state this adds
    /// nothing and writes nothing. A clone killed before its window closed does not count
    /// toward [`RECORDING_CLONES`], so the next clone records what it missed.
    ///
    /// Race-free against both other servers and snapshot replacement: the whole
    /// read-modify-write runs under an exclusive `flock` on a sidecar lock file, while a
    /// shared snapshot-generation lease spans the final image-identity check and atomic
    /// rename. Creators/deleters take that generation lease exclusively, so they cannot land
    /// in the check/publish gap. Losing the cache to a crash is harmless: the next server
    /// records again while the set has fewer than [`RECORDING_CLONES`] complete recordings.
    ///
    /// This is the synchronous transaction used by direct callers and store tests. Production
    /// clone teardown first updates the in-memory union and schedules
    /// [`WorkingSetPersistence`], whose detached worker uses a non-blocking sidecar lock. The
    /// in-memory mutex is held only long enough to clone or update the bitmap, never while
    /// waiting on `flock` or doing filesystem I/O.
    pub fn merge_and_persist(&self, observed: &PageSet) -> Result<MergeOutcome> {
        self.merge_and_persist_inner(observed, false)?
            .ok_or_else(|| anyhow::anyhow!("blocking working-set lock unexpectedly contended"))
    }

    /// Publish the latest in-memory union without ever waiting for the sidecar lock.
    ///
    /// Another persistence worker already owns that lock when this returns `None`. The
    /// observations remain in `known`; that worker's queued successor or a later clone will
    /// publish the union. Contention can therefore cost a cache update, never liveness.
    fn try_persist_known(&self) -> Result<Option<MergeOutcome>> {
        let result = self.merge_and_persist_inner(&PageSet::empty(self.mem_len), true);
        // Only a busy sidecar is retried: an error (a directory that cannot be written) would
        // fail the same way every tick.
        self.unpublished.store(
            matches!(result, Ok(None)),
            std::sync::atomic::Ordering::SeqCst,
        );
        result
    }

    fn merge_and_persist_inner(
        &self,
        observed: &PageSet,
        nonblocking_sidecar: bool,
    ) -> Result<Option<MergeOutcome>> {
        self.merge_and_persist_with(observed, nonblocking_sidecar, write_set)
    }

    fn merge_and_persist_with(
        &self,
        observed: &PageSet,
        nonblocking_sidecar: bool,
        write: impl FnOnce(&Path, &PageSet, &ImageKey, u64) -> Result<()>,
    ) -> Result<Option<MergeOutcome>> {
        use std::sync::atomic::Ordering::SeqCst;
        // The union and this server's per-tier counts of covering recordings are read together:
        // `finish_recording` adds a recording's pages and its counts under this mutex, so a
        // publication never counts a recording whose pages it does not write.
        let (merged, local, dirty_version) = {
            let known = self.known.lock().expect("working set mutex");
            (
                known.clone(),
                std::array::from_fn::<u64, TIERS, _>(|t| self.local_tier_completed[t].load(SeqCst)),
                self.dirty_version.load(SeqCst),
            )
        };

        // Snapshot creators/deleters take this inode exclusively. Keep the shared lease from
        // the image-identity check through the sidecar rename: checking first and locking
        // later leaves a check/use race in which a replacement generation receives the old
        // generation's bitmap.
        let generation_file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.generation_lock_path)
            .with_context(|| {
                format!(
                    "opening snapshot generation lock {}",
                    self.generation_lock_path.display()
                )
            })?;
        let generation_lock = Flock::lock(generation_file, FlockArg::LockShared)
            .map_err(|(_, err)| err)
            .context("locking snapshot generation for working-set publication")?;

        let lock_file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.lock_path)
            .with_context(|| format!("opening working-set lock {}", self.lock_path.display()))?;
        let lock_arg = if nonblocking_sidecar {
            FlockArg::LockExclusiveNonblock
        } else {
            FlockArg::LockExclusive
        };
        let lock = match Flock::lock(lock_file, lock_arg) {
            Ok(lock) => lock,
            Err((_file, error))
                if nonblocking_sidecar && error == nix::errno::Errno::EWOULDBLOCK =>
            {
                generation_lock.unlock().map_err(|(_, err)| err).ok();
                return Ok(None);
            }
            Err((_file, error)) => return Err(error).context("locking working set"),
        };

        // Re-read under the lock: another serve process may have recorded or frozen tiers since
        // we loaded. The freshly read disk copy is the authority on which tiers are frozen:
        // granules and stamp moves into a disk-frozen tier are dropped, while unfrozen tiers
        // accept this server's wave whole.
        let on_disk = read_set(&self.path, &self.key, self.mem_len);
        let published =
            std::array::from_fn::<u64, TIERS, _>(|t| self.published_tier_completed[t].load(SeqCst));
        let (out, added) = if let Some(disk) = on_disk.as_ref() {
            let disk_frozen = disk.frozen_tiers();
            let mut out = disk.clone();
            out.union_respecting_frozen(&merged, &disk_frozen);
            let added = out.union_respecting_frozen(observed, &disk_frozen).0;
            for t in 0..TIERS {
                out.tier_recordings[t] = disk.tier_recordings[t]
                    .saturating_add(local[t].saturating_sub(published[t]))
                    .min(RECORDING_CLONES);
            }
            (out, added)
        } else {
            let mut out = merged;
            let locally_frozen = out.frozen_tiers();
            let added = out.union_respecting_frozen(observed, &locally_frozen).0;
            for t in 0..TIERS {
                out.tier_recordings[t] = out.tier_recordings[t]
                    .max(local[t].saturating_sub(published[t]))
                    .min(RECORDING_CLONES);
            }
            (out, added)
        };
        let total = out.len();
        // Compare against the file on disk: unchanged when no unfrozen tier gained a granule,
        // an earlier first-touch time, or a higher recording count.
        let changed = match on_disk.as_ref() {
            Some(disk) => disk != &out,
            None => !out.is_empty(),
        };

        // Publish ONLY if the path still names the image we served. A snapshot tag may have
        // been recreated before this merge acquired its shared generation lease: we keep
        // serving the old inode we already opened, but `self.path` would now sit beside a NEW
        // image. The lease prevents any further replacement through the rename below; this
        // identity check rejects a replacement that already completed.
        let superseded = !self.image_is_still_ours();
        let persisted = changed && !superseded;
        let result = if persisted {
            write(&self.path, &out, &self.key, self.mem_len)
        } else {
            Ok(())
        };
        if result.is_ok() && !superseded {
            for (t, &count) in local.iter().enumerate() {
                self.published_tier_completed[t].fetch_max(count, SeqCst);
            }
            self.published_version.fetch_max(dirty_version, SeqCst);
        }

        // Release explicitly, so both locks demonstrably span the whole identity-check and
        // publication transaction above rather than ending wherever the compiler last uses
        // them. Failed unlocks need no special handling: closing each fd releases its lock.
        lock.unlock().map_err(|(_, err)| err).ok();
        generation_lock.unlock().map_err(|(_, err)| err).ok();

        // Reconcile the in-memory union against the authoritative committed disk set: on
        // success `out` is what disk now holds; on write error only `on_disk` was committed,
        // so unpersisted `out` must not freeze tiers or drop concurrent open-tier observations;
        // on supersession disk belongs to a new snapshot generation and is ignored.
        let reconcile_target = if superseded {
            None
        } else if result.is_ok() {
            Some(&out)
        } else {
            on_disk.as_ref()
        };
        if let Some(target) = reconcile_target {
            let mut known = self.known.lock().expect("working set mutex");
            let was_all_frozen = known.all_tiers_frozen();
            let (synced_added, synced_changed) = known.sync_from_published(target);
            for t in 0..TIERS {
                self.tier_completed[t].fetch_max(known.tier_recordings[t], SeqCst);
            }
            if !was_all_frozen && known.all_tiers_frozen() {
                self.log_frozen(&known);
            }
            if synced_added > 0 || synced_changed {
                self.resplit_after_change(&known);
            }
        }

        result?;
        Ok(Some(MergeOutcome {
            total,
            added,
            persisted,
            superseded,
        }))
    }

    /// Whether the snapshot generation and memory image at our paths are still the ones this
    /// set describes.
    ///
    /// A stat failure counts as "not ours": if the image cannot be identified we must not
    /// publish, because the file we would write next to is not one we can vouch for.
    fn image_is_still_ours(&self) -> bool {
        let current_config = match std::fs::read(&self.generation_config_path) {
            Ok(config) => config,
            Err(error) => {
                warn!(
                    target: "uffd",
                    path = %self.generation_config_path.display(),
                    error = %error,
                    "cannot re-identify the snapshot generation; not publishing its working set"
                );
                return false;
            }
        };
        let current_config_digest: [u8; 32] = Sha256::digest(&current_config).into();
        if current_config_digest != self.generation_config_digest {
            return false;
        }
        match ImageKey::of(&self.mem_path, &current_config_digest) {
            Ok(now) => now == self.key,
            Err(e) => {
                warn!(
                    target: "uffd",
                    path = %self.mem_path.display(),
                    error = ?e,
                    "cannot re-identify the memory image; not publishing a working set for it"
                );
                false
            }
        }
    }
}

/// Whether a recorded hint is so large relative to the guest that it looks like a
/// lifetime footprint rather than a restore working set.
///
/// Honest restore working sets measured 5 to 11 percent of guest memory (6.5 and 14 GiB
/// of a 128 GiB guest, issue #858); the two poisoned sidecars observed there covered 66
/// and 95 percent. Half the guest separates the two populations with margin on both
/// sides.
pub fn hint_covers_most_of_the_image(hint_bytes: u64, mem_len: u64) -> bool {
    // Division, not saturating_mul(2): doubling saturates at u64::MAX and
    // would call a more-than-half hint safe at the boundary.
    hint_bytes > mem_len / 2
}

/// The most bytes the recorded working set of a `mem_len`-byte image takes on disk: the
/// header, the bitmap, and a first-touch time for every granule.
fn encoded_len_bound(mem_len: u64) -> u64 {
    let granules = mem_len.div_ceil(GRANULE);
    let bitmap_bytes = granules.div_ceil(64).saturating_mul(8);
    let times_bytes = granules.saturating_mul(std::mem::size_of::<FirstTouch>() as u64);
    (HEADER_LEN as u64)
        .saturating_add(bitmap_bytes)
        .saturating_add(times_bytes)
}

/// [`encoded_len_bound`] for a caller that holds a sidecar's bytes in memory before it
/// decodes them. `None` for an image past the length a working set is recorded for
/// ([`MAX_MEM_LEN`]), whose bound is no bound on an allocation.
pub(crate) fn max_recorded_len(mem_len: u64) -> Option<u64> {
    (mem_len <= MAX_MEM_LEN).then(|| encoded_len_bound(mem_len))
}

/// Read and validate a recorded set. `None` means "nothing usable here", which is always a
/// normal outcome and never an error.
fn read_set(path: &Path, key: &ImageKey, mem_len: u64) -> Option<PageSet> {
    let max_len = encoded_len_bound(mem_len);
    let mut buf = Vec::new();
    match File::open(path).and_then(|f| f.take(max_len.saturating_add(1)).read_to_end(&mut buf)) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            warn!(
                target: "uffd",
                path = %path.display(),
                error = %e,
                "could not read recorded working set - restore will fault on demand"
            );
            return None;
        }
    }
    if buf.len() as u64 > max_len {
        warn!(
            target: "uffd",
            path = %path.display(),
            bytes = buf.len(),
            max_len,
            "recorded working set is oversized - restore will fault on demand"
        );
        return None;
    }
    PageSet::decode(&buf, key, mem_len)
}

/// The lock file that orders writers of the working set at `sidecar`.
fn sidecar_lock_path(sidecar: &Path) -> PathBuf {
    let mut name = sidecar.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    sidecar.with_file_name(name)
}

/// Publish a set atomically: unique temp name in the same directory, then rename.
///
/// The temp name carries a uuid rather than a pid because nested VMs have separate pid
/// namespaces and would collide (see AGENTS.md).
fn write_set(path: &Path, set: &PageSet, key: &ImageKey, mem_len: u64) -> Result<()> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let tmp = path.with_file_name(tmp_name);

    let encoded = set.encode(key, mem_len);
    let write = || -> Result<()> {
        let mut f = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(&encoded)
            .with_context(|| format!("writing {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("syncing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("publishing {}", path.display()))?;
        Ok(())
    };
    let result = write();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Owns every sidecar a store test creates, so a panic cannot leak state into a later run.
    struct FakeImage {
        _dir: TempDir,
        path: PathBuf,
    }

    /// A fake memory image of `len` bytes, so `ImageKey::of` has something to stat.
    fn fake_image(tag: &str, len: u64) -> FakeImage {
        let dir = tempfile::Builder::new()
            .prefix(&format!("fcvm-ws-test-{tag}-"))
            .tempdir()
            .unwrap();
        let path = dir.path().join("memory.bin");
        let f = File::create(&path).unwrap();
        f.set_len(len).unwrap();
        FakeImage { _dir: dir, path }
    }

    impl std::ops::Deref for FakeImage {
        type Target = Path;

        fn deref(&self) -> &Self::Target {
            &self.path
        }
    }

    impl AsRef<Path> for FakeImage {
        fn as_ref(&self) -> &Path {
            &self.path
        }
    }

    fn generation_lock_for(image: &Path) -> PathBuf {
        let mut name = image.file_name().unwrap_or_default().to_os_string();
        name.push(".generation.lock");
        image.with_file_name(name)
    }

    fn generation_config_for(image: &Path) -> PathBuf {
        let mut name = image.file_name().unwrap_or_default().to_os_string();
        name.push(".config.json");
        image.with_file_name(name)
    }

    fn image_key(image: &Path) -> ImageKey {
        ImageKey::of(image, &[0x42; 32]).unwrap()
    }

    fn open_store(image: &Path, mem_len: u64) -> WorkingSetStore {
        let config = generation_config_for(image);
        if !config.exists() {
            std::fs::write(&config, b"generation-1").unwrap();
        }
        WorkingSetStore::open(
            image,
            mem_len,
            &config,
            &generation_lock_for(image),
            &WorkingSetKey::UNKEYED,
        )
        .unwrap()
    }

    #[test]
    fn insert_range_marks_every_granule_it_spans() {
        let mut set = PageSet::empty(16 * GRANULE);
        // A 2 MiB-granule fault marks all the 4 KiB granules under it.
        set.insert_range(4 * GRANULE, 3 * GRANULE);
        assert_eq!(set.len(), 3);
        assert!(!set.contains(3));
        assert!(set.contains(4) && set.contains(5) && set.contains(6));
        assert!(!set.contains(7));

        // A sub-granule fault still marks exactly one granule.
        set.insert_range(9 * GRANULE + 17, 1);
        assert!(set.contains(9));
        assert_eq!(set.len(), 4);
    }

    #[test]
    fn insert_range_ignores_offsets_past_the_image() {
        let mut set = PageSet::empty(4 * GRANULE);
        set.insert_range(100 * GRANULE, GRANULE);
        assert!(set.is_empty(), "out-of-range insert must be dropped");
        // A range that straddles the end keeps the part that is inside.
        set.insert_range(3 * GRANULE, 8 * GRANULE);
        assert_eq!(set.len(), 1);
        assert!(set.contains(3));

        // A malformed mapping must not wrap the inclusive end back into the bitmap.
        set.insert_range(u64::MAX - GRANULE, 4 * GRANULE);
        assert_eq!(set.len(), 1, "overflowing ranges must remain out of bounds");
    }

    #[test]
    fn runs_coalesce_contiguous_granules() {
        let mut set = PageSet::empty(300 * GRANULE);
        for granule in [0u64, 1, 2, 5, 130, 131] {
            set.insert_range(granule * GRANULE, GRANULE);
        }
        let runs: Vec<Run> = set.runs().collect();
        assert_eq!(
            runs,
            vec![
                Run {
                    offset: 0,
                    len: 3 * GRANULE
                },
                Run {
                    offset: 5 * GRANULE,
                    len: GRANULE
                },
                Run {
                    offset: 130 * GRANULE,
                    len: 2 * GRANULE
                },
            ]
        );
        // Runs cover exactly the set, so bulk copies never touch an unrecorded page.
        assert_eq!(runs.iter().map(|r| r.len).sum::<u64>(), set.bytes());
    }

    #[test]
    fn runs_handle_a_full_set_and_an_empty_set() {
        let empty = PageSet::empty(64 * GRANULE);
        assert_eq!(empty.runs().count(), 0);

        let mut full = PageSet::empty(200 * GRANULE);
        full.insert_range(0, 200 * GRANULE);
        let runs: Vec<Run> = full.runs().collect();
        assert_eq!(
            runs,
            vec![Run {
                offset: 0,
                len: 200 * GRANULE
            }],
            "a fully-faulted image must be ONE run, not 200"
        );
    }

    #[test]
    fn union_reports_only_newly_added_granules() {
        let mut a = PageSet::empty(64 * GRANULE);
        a.insert_range(0, 2 * GRANULE);
        let mut b = PageSet::empty(64 * GRANULE);
        b.insert_range(GRANULE, 3 * GRANULE); // granules 1,2,3 - overlaps a on 1

        assert_eq!(a.union_from(&b), 2, "only granules 2 and 3 are new");
        assert_eq!(a.len(), 4);
        assert_eq!(a.union_from(&b), 0, "re-merging adds nothing");
    }

    #[test]
    fn encode_decode_round_trips() {
        let image = fake_image("roundtrip", 1024 * GRANULE);
        let key = image_key(&image);
        let mem_len = 1024 * GRANULE;

        let mut set = PageSet::empty(mem_len);
        set.insert_range(0, GRANULE);
        set.insert_range(1000 * GRANULE, 5 * GRANULE);

        let encoded = set.encode(&key, mem_len);
        let decoded = PageSet::decode(&encoded, &key, mem_len).expect("must decode");
        assert_eq!(decoded, set);
        assert_eq!(decoded.len(), 6);
    }

    #[test]
    fn first_touch_times_merge_to_the_earlier_known_time() {
        let mem_len = 64 * GRANULE;
        let mut a = PageSet::empty(mem_len);
        a.insert_range_at(0, GRANULE, 30);
        a.insert_range_at(GRANULE, GRANULE, 0);
        a.insert_range_at(2 * GRANULE, GRANULE, 7);
        a.insert_range_at(2 * GRANULE, GRANULE, 12);
        let mut b = PageSet::empty(mem_len);
        b.insert_range_at(0, GRANULE, 5);
        b.insert_range_at(GRANULE, GRANULE, 40);
        b.insert_range_at(3 * GRANULE, GRANULE, 9);
        assert_eq!(a.union_from(&b), 1);
        assert_eq!(
            (0..4).map(|g| a.first_touch(g)).collect::<Vec<_>>(),
            vec![5, 40, 7, 9],
            "a merge keeps the earlier known time, and a known time beats an unknown one"
        );
    }

    #[test]
    fn first_touch_times_round_trip_through_the_file() {
        let image = fake_image("times", 1024 * GRANULE);
        let key = image_key(&image);
        let mem_len = 1024 * GRANULE;
        let mut set = PageSet::empty(mem_len);
        set.insert_range_at(0, GRANULE, 3);
        set.insert_range_at(700 * GRANULE, 2 * GRANULE, 900);
        set.insert_range_at(1000 * GRANULE, GRANULE, 0);
        let encoded = set.encode(&key, mem_len);
        assert_eq!(encoded.len(), HEADER_LEN + 16 * 8 + 4 * 2);
        let decoded = PageSet::decode(&encoded, &key, mem_len).expect("must decode");
        assert_eq!(decoded, set);
        assert_eq!(decoded.first_touch(701), 900);
        let mut longer = encoded.clone();
        longer.push(0);
        assert!(PageSet::decode(&longer, &key, mem_len).is_none());
        assert!(PageSet::decode(&encoded[..encoded.len() - 1], &key, mem_len).is_none());
    }

    #[test]
    fn ordered_runs_come_earliest_tier_first() {
        let mem_len = 256 * GRANULE;
        let mut set = PageSet::empty(mem_len);
        // High offsets touched first, low offsets late or at an unknown time.
        set.insert_range_at(0, 4 * GRANULE, 0);
        set.insert_range_at(10 * GRANULE, 2 * GRANULE, 600);
        set.insert_range_at(200 * GRANULE, 3 * GRANULE, 2);
        set.insert_range_at(203 * GRANULE, GRANULE, 15);
        let runs: Vec<(u64, u64)> = OrderedRuns::new(&set)
            .map(|r| (r.offset / GRANULE, r.len / GRANULE))
            .collect();
        assert_eq!(
            runs,
            vec![(200, 3), (203, 1), (10, 2), (0, 4)],
            "runs must come first-touch tier by tier, and a tier boundary splits a run"
        );
        assert_eq!(
            runs.iter().map(|(_, n)| n).sum::<u64>(),
            set.len(),
            "every granule once"
        );
    }

    #[test]
    fn decode_rejects_a_set_recorded_for_a_different_image() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("key-a", mem_len);
        let other = fake_image("key-b", mem_len);
        // Same length and, on a coarse clock, possibly the same tick: the key tells images apart
        // by mtime, not by inode, so make the difference explicit.
        let mtime = std::fs::metadata(&image).unwrap().modified().unwrap();
        File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(mtime + std::time::Duration::from_nanos(1))
            .unwrap();
        let key = image_key(&image);
        let other_key = image_key(&other);
        assert_ne!(
            key.0, other_key.0,
            "two distinct images must not share a key"
        );

        let mut set = PageSet::empty(mem_len);
        set.insert_range(0, GRANULE);
        let encoded = set.encode(&key, mem_len);

        assert!(
            PageSet::decode(&encoded, &other_key, mem_len).is_none(),
            "a set from another image must be rejected"
        );
        assert!(
            PageSet::decode(&encoded, &key, mem_len * 2).is_none(),
            "a set from another image SIZE must be rejected"
        );
    }

    #[test]
    fn decode_rejects_corrupt_and_truncated_files() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("corrupt", mem_len);
        let key = image_key(&image);
        let mut set = PageSet::empty(mem_len);
        set.insert_range(0, GRANULE);
        let good = set.encode(&key, mem_len);

        assert!(PageSet::decode(&[], &key, mem_len).is_none(), "empty file");
        assert!(
            PageSet::decode(&good[..HEADER_LEN - 1], &key, mem_len).is_none(),
            "short header"
        );
        assert!(
            PageSet::decode(&good[..good.len() - 1], &key, mem_len).is_none(),
            "truncated bitmap"
        );

        let mut bad_magic = good.clone();
        bad_magic[0] = b'X';
        assert!(
            PageSet::decode(&bad_magic, &key, mem_len).is_none(),
            "magic"
        );

        let mut bad_version = good.clone();
        bad_version[8] = 99;
        assert!(
            PageSet::decode(&bad_version, &key, mem_len).is_none(),
            "version"
        );
    }

    #[test]
    fn decode_masks_bits_past_the_end_of_the_image() {
        // 100 granules is not a multiple of 64, so the last word has 36 unused bits. A file
        // with those bits set (corruption, or a hand-edited file) must not produce runs that
        // point past the image.
        let mem_len = 100 * GRANULE;
        let image = fake_image("tail", mem_len);
        let key = image_key(&image);
        let mut encoded = PageSet::empty(mem_len).encode(&key, mem_len);
        let last_word = encoded.len() - 8;
        encoded[last_word..].copy_from_slice(&u64::MAX.to_le_bytes());
        // The 36 granules left after masking each carry an (unknown) first-touch time.
        encoded.extend(std::iter::repeat_n(0u8, (100 - 64) * 2));

        let decoded = PageSet::decode(&encoded, &key, mem_len).unwrap();
        let end = decoded.runs().map(|r| r.offset + r.len).max().unwrap_or(0);
        assert!(
            end <= mem_len,
            "runs must stay inside the image (got end {end} > {mem_len})"
        );
    }

    /// A drain returns once the worker has written what was scheduled, so a server that
    /// stops right after its last clone leaves the recording on disk. Each schedule here is
    /// drained before the next, and a later one that coalesces is covered too.
    #[test]
    fn drain_waits_for_every_scheduled_publication() {
        let mem_len = 512 * GRANULE;
        let image = fake_image("drain", mem_len);
        let store = Arc::new(open_store(&image, mem_len));
        let persistence = WorkingSetPersistence::new(Arc::clone(&store)).unwrap();
        let sidecar = WorkingSetStore::path_for(&image, &WorkingSetKey::UNKEYED);
        assert!(
            persistence.drain(Duration::ZERO),
            "nothing scheduled, nothing to wait for"
        );

        for round in 0..20u64 {
            let mut observed = store.recorder();
            observed.insert_range(round * GRANULE, GRANULE);
            persistence.schedule("vm-drain", observed.clone());
            persistence.schedule("vm-drain", observed);
            assert!(
                persistence.drain(Duration::from_secs(10)),
                "round {round}: the writer did not finish within the bound"
            );
            let reopened = open_store(&image, mem_len);
            assert_eq!(
                reopened.to_prefetch().len(),
                round + 1,
                "round {round}: the drained publication is not on disk ({})",
                sidecar.display()
            );
        }
    }

    #[test]
    fn store_persists_a_union_that_only_gained_an_earlier_time() {
        let mem_len = 512 * GRANULE;
        let image = fake_image("earlier", mem_len);
        let store = open_store(&image, mem_len);
        let mut clone1 = store.recorder();
        clone1.insert_range_at(0, GRANULE, 300);
        assert!(store.merge_and_persist(&clone1).unwrap().persisted);
        let mut clone2 = store.recorder();
        clone2.insert_range_at(0, GRANULE, 4);
        let outcome = store.merge_and_persist(&clone2).unwrap();
        assert_eq!((outcome.total, outcome.added), (1, 0));
        assert!(
            outcome.persisted,
            "an earlier first-touch time with no new granule was not written"
        );
        let reopened = open_store(&image, mem_len);
        assert_eq!(reopened.to_prefetch().first_touch(0), 4);
        let mut clone3 = store.recorder();
        clone3.insert_range_at(0, GRANULE, 50);
        assert!(
            !store.merge_and_persist(&clone3).unwrap().persisted,
            "a later time changes nothing, so nothing is written"
        );
    }

    /// A clone takes the tier split the store made when it loaded the set, not one made on its
    /// fault path, and a change of the union is split again on another thread.
    #[test]
    fn the_store_keeps_its_tier_split_off_the_fault_path() {
        let mem_len = 512 * GRANULE;
        let image = fake_image("tiers", mem_len);
        let store = open_store(&image, mem_len);
        let mut clone1 = store.recorder();
        clone1.insert_range_at(0, GRANULE, 600);
        store.merge_and_persist(&clone1).unwrap();
        let reopened = open_store(&image, mem_len);
        {
            // The split exists before any clone asks for it: made when the set loaded.
            let ordered = reopened.ordered.lock().unwrap();
            assert!(
                ordered.tiers.is_some() && ordered.split_from == ordered.version,
                "loading the set did not split it"
            );
        }
        let first = reopened.to_prefetch_ordered();
        assert!(
            Arc::ptr_eq(&first, &reopened.to_prefetch_ordered()),
            "a clone split the set itself instead of taking the store's split"
        );
        let mut clone2 = reopened.recorder();
        clone2.insert_range_at(100 * GRANULE, GRANULE, 1);
        reopened.remember(&clone2);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let ordered = reopened.ordered.lock().unwrap();
            if ordered.split_from == ordered.version {
                break;
            }
            drop(ordered);
            assert!(
                std::time::Instant::now() < deadline,
                "the union was not split again"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let runs: Vec<u64> = OrderedRuns::from_tiers(reopened.to_prefetch_ordered())
            .map(|run| run.offset / GRANULE)
            .collect();
        assert_eq!(
            runs,
            vec![100, 0],
            "the new split holds the change, earliest first"
        );

        // A clone that adds nothing and moves no time earlier leaves the split as it is.
        let version = reopened.ordered.lock().unwrap().version;
        let split = reopened.to_prefetch_ordered();
        let mut same = reopened.recorder();
        same.insert_range_at(100 * GRANULE, GRANULE, 9);
        reopened.remember(&same);
        reopened.remember(&reopened.recorder());
        assert_eq!(
            reopened.ordered.lock().unwrap().version,
            version,
            "an unchanged union invalidated the split"
        );
        assert!(Arc::ptr_eq(&split, &reopened.to_prefetch_ordered()));
    }

    #[test]
    fn an_empty_recording_writes_no_sidecar() {
        let mem_len = 512 * GRANULE;
        let image = fake_image("empty-recording", mem_len);
        let store = open_store(&image, mem_len);
        let outcome = store.merge_and_persist(&store.recorder()).unwrap();
        assert!(!outcome.persisted, "an empty recording was published");
        assert!(
            !WorkingSetStore::path_for(&image, &WorkingSetKey::UNKEYED).exists(),
            "an empty recording wrote a sidecar"
        );
    }

    #[test]
    fn store_persists_the_union_and_reloads_it() {
        let mem_len = 512 * GRANULE;
        let image = fake_image("store", mem_len);

        let store = open_store(&image, mem_len);
        assert!(
            store.to_prefetch().is_empty(),
            "a snapshot with no recording prefetches nothing"
        );

        // Clone 1 faults 3 granules.
        let mut clone1 = store.recorder();
        clone1.insert_range(0, 2 * GRANULE);
        clone1.insert_range(10 * GRANULE, GRANULE);
        let outcome = store.merge_and_persist(&clone1).unwrap();
        assert_eq!(
            outcome,
            MergeOutcome {
                total: 3,
                added: 3,
                persisted: true,
                superseded: false
            }
        );

        // Clone 2 faults an overlapping set: only the new granule is added, and because the
        // union grew it is written again.
        let mut clone2 = store.recorder();
        clone2.insert_range(0, GRANULE);
        clone2.insert_range(11 * GRANULE, GRANULE);
        let outcome = store.merge_and_persist(&clone2).unwrap();
        assert_eq!(
            outcome,
            MergeOutcome {
                total: 4,
                added: 1,
                persisted: true,
                superseded: false
            }
        );

        // Clone 3 adds nothing: the steady state writes nothing at all.
        let outcome = store.merge_and_persist(&clone2).unwrap();
        assert_eq!(
            outcome,
            MergeOutcome {
                total: 4,
                added: 0,
                persisted: false,
                superseded: false
            }
        );

        // A fresh server for the same image sees the union.
        let reopened = open_store(&image, mem_len);
        let loaded = reopened.to_prefetch();
        assert_eq!(loaded.len(), 4);
        assert_eq!(
            loaded.runs().collect::<Vec<_>>(),
            vec![
                Run {
                    offset: 0,
                    len: 2 * GRANULE
                },
                Run {
                    offset: 10 * GRANULE,
                    len: 2 * GRANULE
                },
            ]
        );
    }

    #[test]
    fn store_drops_a_set_recorded_before_the_snapshot_was_rewritten() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("rewrite", mem_len);

        let store = open_store(&image, mem_len);
        let mut observed = store.recorder();
        observed.insert_range(0, 4 * GRANULE);
        store.merge_and_persist(&observed).unwrap();
        assert_eq!(open_store(&image, mem_len).to_prefetch().len(), 4);

        // Rewriting the snapshot replaces the memory image: new mtime, new config, new key.
        std::fs::remove_file(&image).unwrap();
        let f = File::create(&image).unwrap();
        f.set_len(mem_len).unwrap();
        drop(f);
        std::fs::write(generation_config_for(&image), b"generation-2").unwrap();

        let after = open_store(&image, mem_len);
        assert!(
            after.to_prefetch().is_empty(),
            "a working set from the previous snapshot must not be replayed"
        );
    }

    /// Copy a snapshot directory the way an extracted tar archive lands: every file is a new
    /// inode with the same bytes, length and nanosecond mtime.
    fn copy_dir_like_tar(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let dest = to.join(entry.file_name());
            std::fs::copy(entry.path(), &dest).unwrap();
            let mtime = std::fs::metadata(entry.path()).unwrap().modified().unwrap();
            File::options()
                .write(true)
                .open(&dest)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        }
    }

    #[test]
    fn store_survives_a_copy_that_keeps_content_length_and_mtime() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("tar-src", mem_len);
        let store = open_store(&image, mem_len);
        let mut observed = store.recorder();
        observed.insert_range(0, 4 * GRANULE);
        assert!(store.merge_and_persist(&observed).unwrap().persisted);

        let dest = tempfile::Builder::new()
            .prefix("fcvm-ws-test-tar-dst-")
            .tempdir()
            .unwrap();
        copy_dir_like_tar(image.parent().unwrap(), dest.path());
        let copied = dest.path().join("memory.bin");
        let (a, b) = (
            std::fs::metadata(&image).unwrap(),
            std::fs::metadata(&copied).unwrap(),
        );
        assert_ne!(a.ino(), b.ino(), "the copy must be a new inode");
        assert_eq!(a.mtime_nsec(), b.mtime_nsec());

        assert_eq!(
            open_store(&copied, mem_len).to_prefetch().len(),
            4,
            "a tar-restored snapshot must keep its recorded working set"
        );
    }

    #[test]
    fn store_drops_a_set_when_the_image_length_or_mtime_changed() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("rewrite-in-place", mem_len);
        let store = open_store(&image, mem_len);
        let mut observed = store.recorder();
        observed.insert_range(0, 4 * GRANULE);
        assert!(store.merge_and_persist(&observed).unwrap().persisted);
        assert_eq!(open_store(&image, mem_len).to_prefetch().len(), 4);

        // Same config, same path: only the image's own stat differs.
        let original = std::fs::metadata(&image).unwrap().modified().unwrap();
        let f = File::options().write(true).open(&image).unwrap();
        f.set_modified(original + std::time::Duration::from_nanos(1))
            .unwrap();
        assert!(
            open_store(&image, mem_len).to_prefetch().is_empty(),
            "a changed mtime means a rewritten image"
        );
        f.set_modified(original).unwrap();
        assert_eq!(open_store(&image, mem_len).to_prefetch().len(), 4);

        let longer = mem_len + GRANULE;
        f.set_len(longer).unwrap();
        f.set_modified(original).unwrap();
        assert!(
            open_store(&image, longer).to_prefetch().is_empty(),
            "a changed length means a rewritten image"
        );
    }

    #[test]
    fn store_binds_to_the_exact_snapshot_config_generation() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("config-generation", mem_len);
        let store = open_store(&image, mem_len);
        let mut observed = store.recorder();
        observed.insert_range(0, 2 * GRANULE);
        assert!(store.merge_and_persist(&observed).unwrap().persisted);

        // Leave memory.bin completely untouched. A different config.json alone represents a
        // different atomically installed generation and must invalidate the old hint.
        std::fs::write(generation_config_for(&image), b"generation-2").unwrap();
        assert!(
            open_store(&image, mem_len).to_prefetch().is_empty(),
            "a new config generation must not replay the prior generation's bitmap"
        );
        let outcome = store.merge_and_persist(&observed).unwrap();
        assert!(outcome.superseded && !outcome.persisted);
    }

    /// A server keeps serving the inode it opened, but its working-set PATH resolves through
    /// the snapshot tag. If the tag was recreated before its merge acquired the generation
    /// lease, the finishing old clone must NOT publish over the new generation's record.
    #[test]
    fn an_old_generation_clone_does_not_clobber_the_new_generations_record() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("supersede", mem_len);

        // Generation 1: the serve process that is still running.
        let old = open_store(&image, mem_len);

        // The tag is recreated in place: same path, new image.
        std::fs::remove_file(&image).unwrap();
        let f = File::create(&image).unwrap();
        f.set_len(mem_len).unwrap();
        drop(f);
        std::fs::write(generation_config_for(&image), b"generation-2").unwrap();

        // Generation 2 records its own working set at the same path.
        let new = open_store(&image, mem_len);
        assert_ne!(
            old.key, new.key,
            "test is vacuous unless rewriting the image changed its identity"
        );
        let mut new_observed = new.recorder();
        new_observed.insert_range(10 * GRANULE, 3 * GRANULE);
        assert!(new.merge_and_persist(&new_observed).unwrap().persisted);

        // Now generation 1's clone finishes and tries to record a DIFFERENT set.
        let mut old_observed = old.recorder();
        old_observed.insert_range(0, 5 * GRANULE);
        let outcome = old.merge_and_persist(&old_observed).unwrap();
        assert!(
            outcome.superseded,
            "publishing must be recognised as superseded once the image was replaced"
        );
        assert!(
            !outcome.persisted,
            "an old-generation set must never be published over the new one"
        );

        // The new generation's record must be intact and still usable.
        let reloaded = open_store(&image, mem_len).to_prefetch();
        assert_eq!(reloaded.len(), 3, "the new generation's set must survive");
        assert!(reloaded.contains(10) && reloaded.contains(12));
        assert!(
            !reloaded.contains(0),
            "the old generation's pages must not have leaked in"
        );
    }

    /// A creator must not be able to replace the snapshot after the old image is checked but
    /// before its working set is atomically published. Hold the sidecar lock to park a real
    /// merge after it acquires the generation lease, then prove a separate open file
    /// description cannot acquire the creator's exclusive lease until that merge completes.
    #[test]
    fn working_set_publication_holds_the_snapshot_generation_lease() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("generation-lease", mem_len);
        let store = open_store(&image, mem_len);
        let sidecar_lock_path = store.lock_path.clone();
        let generation_lock_path = store.generation_lock_path.clone();

        let sidecar_file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&sidecar_lock_path)
            .unwrap();
        let sidecar_guard = Flock::lock(sidecar_file, FlockArg::LockExclusive).unwrap();

        let mut observed = store.recorder();
        observed.insert_range(0, GRANULE);
        let merge = std::thread::spawn(move || store.merge_and_persist(&observed));

        let generation_probe = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&generation_lock_path)
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match generation_probe.try_lock().map_err(std::io::Error::from) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Ok(()) => {
                    generation_probe.unlock().unwrap();
                    assert!(
                        std::time::Instant::now() < deadline,
                        "merge never acquired its shared snapshot-generation lease"
                    );
                    std::thread::yield_now();
                }
                Err(error) => panic!("probing snapshot-generation lease: {error}"),
            }
        }

        sidecar_guard.unlock().unwrap();
        let outcome = merge.join().unwrap().unwrap();
        assert!(
            outcome.persisted,
            "the parked merge must publish after release"
        );
        generation_probe
            .try_lock()
            .map_err(std::io::Error::from)
            .expect("creator's exclusive lease must become available after publication");
        generation_probe.unlock().unwrap();
    }

    /// Direct callers can still wait synchronously on another process's `flock`, while clone
    /// startup calls `to_prefetch()` on an async worker. A blocked transaction therefore must
    /// not hold the in-memory set mutex that clone startup needs. Production finalization uses
    /// the detached non-blocking worker tested below.
    #[test]
    fn persistence_waiting_on_file_lock_does_not_block_prefetch_snapshot() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("nonblocking-prefetch-snapshot", mem_len);
        let store = std::sync::Arc::new(open_store(&image, mem_len));

        // Park the real persistence path on the sidecar flock.
        let sidecar_file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&store.lock_path)
            .unwrap();
        let sidecar_guard = Flock::lock(sidecar_file, FlockArg::LockExclusive).unwrap();

        let mut observed = store.recorder();
        observed.insert_range(0, GRANULE);
        let merge_store = std::sync::Arc::clone(&store);
        let merge = std::thread::spawn(move || merge_store.merge_and_persist(&observed));

        // Seeing the merge's shared generation lease proves it reached the blocking sidecar
        // lock. This is an exact interleaving, not a sleep or a scheduler guess.
        let generation_probe = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&store.generation_lock_path)
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match generation_probe.try_lock().map_err(std::io::Error::from) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Ok(()) => {
                    generation_probe.unlock().unwrap();
                    assert!(
                        std::time::Instant::now() < deadline,
                        "merge never reached the sidecar-lock boundary"
                    );
                    std::thread::yield_now();
                }
                Err(error) => panic!("probing snapshot-generation lease: {error}"),
            }
        }

        let prefetch_snapshot_is_available = store.known.try_lock().is_ok();
        sidecar_guard.unlock().unwrap();
        let outcome = merge.join().unwrap().unwrap();
        assert!(outcome.persisted, "the released merge must publish");
        assert!(
            prefetch_snapshot_is_available,
            "a merger blocked on filesystem I/O held the in-memory set mutex and would block \
             clone startup on a Tokio worker"
        );
    }

    #[test]
    fn background_persistence_skips_sidecar_contention_without_losing_the_union() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("fail-soft-sidecar-contention", mem_len);
        let store = open_store(&image, mem_len);

        let sidecar_file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&store.lock_path)
            .unwrap();
        let sidecar_guard = Flock::lock(sidecar_file, FlockArg::LockExclusive).unwrap();

        let mut observed = store.recorder();
        observed.insert_range(3 * GRANULE, 2 * GRANULE);
        assert_eq!(store.remember(&observed), 2);
        assert!(
            store.try_persist_known().unwrap().is_none(),
            "the hint path must skip a busy sidecar instead of waiting"
        );
        let generation_probe = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&store.generation_lock_path)
            .unwrap();
        generation_probe
            .try_lock()
            .map_err(std::io::Error::from)
            .expect("skipping a busy sidecar must release the snapshot-generation lease");
        generation_probe.unlock().unwrap();
        assert_eq!(
            store.to_prefetch().len(),
            2,
            "skipping disk persistence must retain the union for this server's next clone"
        );

        sidecar_guard.unlock().unwrap();
        let outcome = store
            .try_persist_known()
            .unwrap()
            .expect("the retry must acquire the released sidecar");
        assert!(outcome.persisted);
        assert_eq!(open_store(&image, mem_len).to_prefetch().len(), 2);
    }

    /// Issue #858's poisoned-sidecar tell: a hint covering most of the guest cannot be a
    /// restore working set. The thresholds pin the measured populations: honest sets were
    /// 6.5 and 14 GiB of a 128 GiB guest, poisoned ones 84 and 122 GiB.
    #[test]
    fn a_hint_covering_most_of_the_guest_is_flagged_as_suspect() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let guest = 128 * GIB;

        // Honest restore working sets must not be flagged.
        assert!(!hint_covers_most_of_the_image(13 * GIB / 2, guest));
        assert!(!hint_covers_most_of_the_image(14 * GIB, guest));
        // Saturation boundary: doubling u64::MAX / 2 + 1 saturates to u64::MAX,
        // which is not strictly greater than a u64::MAX-byte image, so the
        // multiply form called a more-than-half hint safe.
        assert!(hint_covers_most_of_the_image(u64::MAX / 2 + 1, u64::MAX));

        // The two poisoned sidecars from the issue must be.
        assert!(hint_covers_most_of_the_image(84 * GIB, guest));
        assert!(hint_covers_most_of_the_image(122 * GIB, guest));

        // Exactly half is the boundary: not suspect at half, suspect one granule past it.
        assert!(!hint_covers_most_of_the_image(64 * GIB, guest));
        assert!(hint_covers_most_of_the_image(64 * GIB + GRANULE, guest));

        // An empty hint on an empty image is not suspect.
        assert!(!hint_covers_most_of_the_image(0, 0));
    }

    /// The suspect-hint warning must order the repair as stop, delete, restart. Deleting
    /// the sidecar while the serve is still running does not repair that server: the
    /// suspect set stays in `WorkingSetStore::known`, later clones still replay it, and
    /// the persistence worker can rewrite the sidecar, racing the deletion.
    #[test]
    fn suspect_hint_warning_orders_stop_before_delete_before_restart() {
        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);

        impl Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
            type Writer = Captured;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        // Persist a hint covering more than half the image (33 of 64 granules).
        let mem_len = 64 * GRANULE;
        let image = fake_image("suspect-warning", mem_len);
        {
            let store = open_store(&image, mem_len);
            let mut set = store.recorder();
            set.insert_range(0, 33 * GRANULE);
            store.merge_and_persist(&set).unwrap();
        }

        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let _ = open_store(&image, mem_len);
        });

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(
            log.contains("covers more than half the guest"),
            "the suspect warning must fire for this hint; captured: {log}"
        );
        let stop = log
            .find("stop the serve")
            .unwrap_or_else(|| panic!("guidance must start with stopping the serve: {log}"));
        let delete = log
            .find("delete the sidecar")
            .unwrap_or_else(|| panic!("guidance must include deleting the sidecar: {log}"));
        let restart = log
            .find("restart the serve")
            .unwrap_or_else(|| panic!("guidance must end with restarting the serve: {log}"));
        assert!(
            stop < delete && delete < restart,
            "repair steps must read stop, then delete, then restart: {log}"
        );
    }

    #[test]
    fn store_survives_a_corrupt_recorded_file() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("garbage", mem_len);
        std::fs::write(
            WorkingSetStore::path_for(&image, &WorkingSetKey::UNKEYED),
            b"not a working set",
        )
        .unwrap();

        let store = open_store(&image, mem_len);
        assert!(store.to_prefetch().is_empty());

        // ...and recording over it repairs the file.
        let mut observed = store.recorder();
        observed.insert_range(0, GRANULE);
        assert!(store.merge_and_persist(&observed).unwrap().persisted);
        assert_eq!(open_store(&image, mem_len).to_prefetch().len(), 1);
    }

    #[test]
    fn store_rejects_a_record_larger_than_the_exact_bitmap_shape() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("oversized", mem_len);
        let store = open_store(&image, mem_len);
        let mut recorded = store.recorder();
        recorded.insert_range(0, GRANULE);
        let mut encoded = recorded.encode(&store.key, mem_len);
        encoded.push(0);
        std::fs::write(
            WorkingSetStore::path_for(&image, &WorkingSetKey::UNKEYED),
            encoded,
        )
        .unwrap();

        assert!(
            open_store(&image, mem_len).to_prefetch().is_empty(),
            "trailing bytes past the exact bitmap shape must invalidate the hint"
        );
    }

    /// Pages in four first-touch tiers: the first half second, two later ones, and no known
    /// time.
    fn tiered_set(mem_len: u64) -> PageSet {
        let mut set = PageSet::empty(mem_len);
        set.insert_range_at(0, 3 * GRANULE, 1);
        set.insert_range_at(10 * GRANULE, 2 * GRANULE, 30);
        set.insert_range_at(40 * GRANULE, GRANULE, 100);
        set.insert_range(63 * GRANULE, GRANULE);
        assert_eq!(
            set.by_first_touch()
                .iter()
                .filter(|tier| !tier.is_empty())
                .count(),
            4,
            "control: the set spans four first-touch tiers"
        );
        set
    }

    /// The key built from a config digest and a memory image's length and modification time
    /// is the key `ImageKey::of` derives from a `stat` of that image, and each of the four
    /// facts is part of it.
    #[test]
    fn a_key_from_parts_is_the_key_of_the_image_with_those_facts() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("parts", mem_len);
        let meta = std::fs::metadata(&image).unwrap();
        let (sec, nsec) = (meta.mtime(), meta.mtime_nsec());
        let digest = [0x42; 32];
        let key = ImageKey::of(&image, &digest).unwrap();

        assert_eq!(ImageKey::from_parts(&digest, mem_len, sec, nsec), key);
        for (what, other) in [
            (
                "config digest",
                ImageKey::from_parts(&[0x43; 32], mem_len, sec, nsec),
            ),
            (
                "length",
                ImageKey::from_parts(&digest, mem_len + 1, sec, nsec),
            ),
            (
                "seconds",
                ImageKey::from_parts(&digest, mem_len, sec + 1, nsec),
            ),
            (
                "nanoseconds",
                ImageKey::from_parts(&digest, mem_len, sec, nsec + 1),
            ),
        ] {
            assert!(
                other != key,
                "a key built with another {what} is the same key"
            );
        }
    }

    /// `decode_recorded` gives back the pages and first-touch times of a sidecar under the
    /// key and the image length it was written for, and otherwise says which of them is
    /// wrong: the key, the length, the format version, or the bytes.
    #[test]
    fn decode_recorded_says_why_a_sidecar_does_not_apply() {
        let mem_len = 64 * GRANULE;
        let image = fake_image("why", mem_len);
        let key = image_key(&image);
        let set = tiered_set(mem_len);
        let good = set.encode(&key, mem_len);

        assert_eq!(
            PageSet::decode_recorded(&good, &key, mem_len),
            Ok(set.clone())
        );
        let other_key = ImageKey::from_parts(&[0x43; 32], mem_len, 0, 0);
        assert_eq!(
            PageSet::decode_recorded(&good, &other_key, mem_len),
            Err(Unusable::Key)
        );
        assert_eq!(
            PageSet::decode_recorded(&good, &key, 2 * mem_len),
            Err(Unusable::ImageLength(mem_len))
        );
        let mut other_version = good.clone();
        other_version[8..16].copy_from_slice(&(VERSION + 1).to_le_bytes());
        assert_eq!(
            PageSet::decode_recorded(&other_version, &key, mem_len),
            Err(Unusable::Version(VERSION + 1))
        );
        for (bytes, why) in [
            (&good[..good.len() - 1], "truncated first-touch times"),
            (&good[..HEADER_LEN + 4], "truncated bitmap"),
            (&b"not a working set"[..], "file shorter than header"),
        ] {
            assert_eq!(
                PageSet::decode_recorded(bytes, &key, mem_len),
                Err(Unusable::Malformed(why))
            );
        }
    }

    /// What `snapshot import` does with an archived sidecar. The set recorded for one
    /// generation decodes under that generation's key, built from the digest of its config
    /// and its image's length and modification time. Seeded into a staged generation with
    /// another config and another modification time, it is what a store of that generation
    /// loads once the directory has its name: the same pages in the same first-touch tiers.
    /// The seed makes no lock file and leaves no temporary.
    #[test]
    fn a_set_seeded_into_a_staged_generation_is_what_its_store_loads() {
        let mem_len = 64 * GRANULE;
        let set = tiered_set(mem_len);

        // The exporting side: a generation with a recorded set.
        let source = fake_image("seed-source", mem_len);
        let source_config = generation_config_for(&source);
        std::fs::write(&source_config, b"exported generation").unwrap();
        WorkingSetStore::seed_held_generation(&source, mem_len, &source_config, &set).unwrap();
        let archived =
            std::fs::read(WorkingSetStore::path_for(&source, &WorkingSetKey::UNKEYED)).unwrap();
        let meta = std::fs::metadata(&source).unwrap();
        let archived_key = ImageKey::from_parts(
            &Sha256::digest(b"exported generation").into(),
            mem_len,
            meta.mtime(),
            meta.mtime_nsec(),
        );
        let decoded = PageSet::decode_recorded(&archived, &archived_key, mem_len)
            .expect("the sidecar decodes under the key of the facts it was recorded with");

        // The importing side: a staging directory with its own config and memory image.
        let root = tempfile::Builder::new()
            .prefix("fcvm-ws-test-staged-")
            .tempdir()
            .unwrap();
        let staging = root.path().join("example-tag.creating");
        std::fs::create_dir(&staging).unwrap();
        let (memory, config) = (staging.join("memory.bin"), staging.join("config.json"));
        let image = File::create(&memory).unwrap();
        image.set_len(mem_len).unwrap();
        image
            .set_modified(meta.modified().unwrap() + Duration::from_secs(3600))
            .unwrap();
        std::fs::write(&config, b"imported generation").unwrap();
        assert_eq!(
            PageSet::decode_recorded(
                &archived,
                &ImageKey::of_generation(&memory, &config).unwrap(),
                mem_len
            ),
            Err(Unusable::Key),
            "control: the staged generation has a key of its own"
        );

        WorkingSetStore::seed_staged_generation(&memory, mem_len, &config, &decoded).unwrap();

        let mut names: Vec<String> = std::fs::read_dir(&staging)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["config.json", "memory.bin", "memory.bin.working-set"],
            "the staged generation's files after the seed"
        );

        // Publication is a rename of the directory.
        let dir = root.path().join("example-tag");
        std::fs::rename(&staging, &dir).unwrap();
        let store = WorkingSetStore::open(
            &dir.join("memory.bin"),
            mem_len,
            &dir.join("config.json"),
            &root.path().join("example-tag.lock"),
            &WorkingSetKey::UNKEYED,
        )
        .unwrap();
        assert_eq!(store.to_prefetch(), set, "pages and first-touch times");
        assert!(
            *store.to_prefetch_ordered() == set.by_first_touch(),
            "first-touch tiers"
        );
    }

    /// The bound on a sidecar's length is the length of a set that holds every granule,
    /// and an image past the working-set limit has none.
    #[test]
    fn the_longest_sidecar_of_an_image_holds_every_granule() {
        let mem_len = 100 * GRANULE;
        let image = fake_image("longest", mem_len);
        let mut every = PageSet::empty(mem_len);
        every.insert_range(0, mem_len);
        assert_eq!(
            max_recorded_len(mem_len),
            Some(every.encode(&image_key(&image), mem_len).len() as u64)
        );
        assert!(max_recorded_len(MAX_MEM_LEN).is_some());
        assert_eq!(max_recorded_len(MAX_MEM_LEN + 1), None);
    }

    fn bound_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, u64) {
        let dir = tempfile::tempdir().unwrap();
        let (mem, config, lock) = (
            dir.path().join("memory.bin"),
            dir.path().join("config.json"),
            dir.path().join("snapshot.lock"),
        );
        let mem_len = 16 * GRANULE;
        std::fs::write(&mem, vec![0u8; mem_len as usize]).unwrap();
        std::fs::write(&config, "{}").unwrap();
        (dir, mem, config, lock, mem_len)
    }

    /// A recording with one page in it, at granule `g`.
    fn one_page(mut recorder: PageSet, g: u64) -> PageSet {
        recorder.insert_range(g * GRANULE, GRANULE);
        recorder
    }

    /// RECORDING_CLONES complete recordings freeze the set, in this server and in the next
    /// one, which loads their count from the sidecar (#955).
    #[test]
    fn a_working_set_freezes_after_four_complete_recordings() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let store =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        let recorders: Vec<_> = (0..RECORDING_CLONES + 3)
            .filter_map(|_| store.admit_recorder())
            .collect();
        assert_eq!(recorders.len() as u64, RECORDING_CLONES);
        for (g, recorder) in recorders.into_iter().enumerate() {
            store.finish_recording(&one_page(recorder, g as u64), [true; TIERS]);
        }
        assert!(store.admit_recorder().is_none());
        store.merge_and_persist(&PageSet::empty(mem_len)).unwrap();
        let next =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        assert!(next.admit_recorder().is_none());
        assert_eq!(next.to_prefetch().len(), RECORDING_CLONES);
    }

    /// (a) Clones killed before their window closed keep what they saw but do not count: the
    /// next clone, and the next server, record again.
    #[test]
    fn recordings_cut_short_do_not_freeze_the_set() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let store =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        for g in 0..RECORDING_CLONES {
            let recorder = store.admit_recorder().unwrap();
            store.finish_recording(&one_page(recorder, g), [false; TIERS]);
        }
        assert_eq!(store.to_prefetch().len(), RECORDING_CLONES);
        assert!(store.admit_recorder().is_some());
        store.merge_and_persist(&PageSet::empty(mem_len)).unwrap();
        let next =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        assert!(next.admit_recorder().is_some());
    }

    /// (b) One server per restore (an implicit server of `snapshot run --snapshot`): the set
    /// is frozen by the fourth complete recording across servers, not by the first.
    #[test]
    fn one_server_per_restore_freezes_after_four_restores() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        for g in 0..RECORDING_CLONES {
            let store =
                WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED)
                    .unwrap();
            let recorder = store.admit_recorder().expect("the set is not frozen yet");
            store.finish_recording(&one_page(recorder, g), [true; TIERS]);
            store.merge_and_persist(&PageSet::empty(mem_len)).unwrap();
        }
        let store =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        assert!(store.admit_recorder().is_none());
    }

    /// (c) Clones that end without a fault give their slots back, so the server records
    /// again; nothing is on disk.
    #[test]
    fn empty_recordings_do_not_use_up_the_slots() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let store =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        for _ in 0..RECORDING_CLONES {
            let recorder = store.admit_recorder().unwrap();
            store.finish_recording(&recorder, [true; TIERS]);
        }
        assert!(store.admit_recorder().is_some());
    }

    /// Servers that record at the same time sum their complete recordings in the sidecar,
    /// and a server adds each of its own recordings once however often it publishes.
    #[test]
    fn servers_recording_at_once_sum_their_counts() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let first =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        let second =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        for (g, store) in [&first, &second].into_iter().enumerate() {
            let recorder = store.admit_recorder().unwrap();
            store.finish_recording(&one_page(recorder, g as u64), [true; TIERS]);
        }
        first.merge_and_persist(&PageSet::empty(mem_len)).unwrap();
        second.merge_and_persist(&PageSet::empty(mem_len)).unwrap();
        first.merge_and_persist(&PageSet::empty(mem_len)).unwrap();
        let next =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        assert_eq!(next.min_tier_completed(), 2);
        assert_eq!(next.to_prefetch().len(), 2);
    }

    /// A publication skipped because the sidecar was busy is retried once it is free, not
    /// left for the shutdown drain.
    #[test]
    fn a_skipped_publication_is_retried() {
        use std::sync::atomic::Ordering::SeqCst;
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let store = Arc::new(
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap(),
        );
        let persistence = WorkingSetPersistence::new(Arc::clone(&store)).unwrap();
        let held = Flock::lock(
            File::options()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&store.lock_path)
                .unwrap(),
            FlockArg::LockExclusive,
        )
        .map_err(|(_, e)| e)
        .unwrap();
        let recorder = store.admit_recorder().unwrap();
        persistence.finish("vm-busy", one_page(recorder, 0), [true; TIERS]);
        assert!(persistence.drain(Duration::from_secs(10)));
        assert!(store.unpublished.load(SeqCst));
        assert!(!store.path.exists());
        drop(held);
        persistence.retry_if_unpublished("vm-busy");
        assert!(persistence.drain(Duration::from_secs(10)));
        assert!(!store.unpublished.load(SeqCst));
        let next =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        assert_eq!(next.min_tier_completed(), 1);
    }

    /// The two exit orders the clone's own retry misses: a recording finished at exit whose
    /// publication finds the sidecar busy, and a window-close publication still running when
    /// the handler made its exit retry. Either leaves the flag set with nothing queued once the
    /// last clone has gone; the shutdown drain publishes it once the sidecar is free.
    #[test]
    fn shutdown_publishes_what_a_busy_sidecar_skipped_after_the_last_exit() {
        use std::sync::atomic::Ordering::SeqCst;
        for retry_at_exit in [false, true] {
            let (_dir, mem, config, lock, mem_len) = bound_fixture();
            let store = Arc::new(
                WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED)
                    .unwrap(),
            );
            let persistence = WorkingSetPersistence::new(Arc::clone(&store)).unwrap();
            let held = Flock::lock(
                File::options()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&store.lock_path)
                    .unwrap(),
                FlockArg::LockExclusive,
            )
            .map_err(|(_, e)| e)
            .unwrap();
            let recorder = store.admit_recorder().unwrap();
            persistence.finish("vm-exit", one_page(recorder, 0), [true; TIERS]);
            if retry_at_exit {
                // The handler's exit retry, made while the publication is still in flight.
                persistence.retry_if_unpublished("vm-exit");
            }
            // The skip lands after the handler has gone; nothing prompts the writer again.
            let waited = std::time::Instant::now();
            while !store.unpublished.load(SeqCst) {
                assert!(waited.elapsed() < Duration::from_secs(10), "no skip");
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(held);
            assert!(persistence.drain_and_retry("shutdown", Duration::from_secs(10)));
            assert!(
                !store.unpublished.load(SeqCst),
                "retry_at_exit={retry_at_exit}"
            );
            let next =
                WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED)
                    .unwrap();
            assert_eq!(
                next.min_tier_completed(),
                1,
                "retry_at_exit={retry_at_exit}"
            );
        }
    }

    /// A count read from a sidecar is clamped to the bound, so a corrupt one cannot overflow
    /// the admission arithmetic.
    #[test]
    fn a_sidecar_count_is_clamped_to_the_bound() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let store =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        let mut set = one_page(store.recorder(), 0);
        set.tier_recordings = [u64::MAX; TIERS];
        write_set(&store.path, &set, &store.key, mem_len).unwrap();
        let next =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        assert_eq!(next.min_tier_completed(), RECORDING_CLONES);
        assert!(next.admit_recorder().is_none());
    }

    /// A publication reads the union and this server's per-tier counts in one critical
    /// section, the one `finish_recording_outcome` updates both in, so it never writes a count
    /// ahead of the pages it counts. An ordering contract, pinned in the source.
    #[test]
    fn a_publication_reads_the_pages_and_the_count_together() {
        let source = include_str!("working_set.rs");
        let inner = &source[source.find("fn merge_and_persist_inner(").unwrap()..];
        let inner = &inner[..inner.find("\n    }\n").unwrap()];
        assert!(inner.contains("self.merge_and_persist_with("), "{inner}");
        let merge = &source[source.find("fn merge_and_persist_with(").unwrap()..];
        let merge = &merge[..merge.find("\n    }\n").unwrap()];
        let block = &merge[merge
            .find("let (merged, local, dirty_version) = {")
            .expect("the union, counts, and dirty version are not read in one block")..];
        let block = &block[..block.find("\n        };").unwrap()];
        assert!(block.contains("self.known.lock()"), "{block}");
        assert!(block.contains("self.local_tier_completed"), "{block}");
        assert!(block.contains("self.dirty_version"), "{block}");
        assert_eq!(
            merge.matches("self.local_tier_completed").count(),
            1,
            "the counts are read outside the known lock"
        );
        let finish = &source[source.find("fn finish_recording_outcome(").unwrap()..];
        let finish = &finish[..finish.find("\n    }\n").unwrap()];
        let lock = finish.find("self.known.lock()").unwrap();
        assert!(
            lock < finish
                .find("self.local_tier_completed[tier].fetch_add")
                .unwrap()
        );
        assert!(lock < finish.find("self.dirty_version.fetch_add").unwrap());
    }

    /// A publication that fails (here: a directory stands where the sidecar goes, which root
    /// cannot write over either) is not retried every tick; only a busy sidecar is.
    #[test]
    fn a_failed_publication_is_not_retried() {
        use std::sync::atomic::Ordering::SeqCst;
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let store =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        std::fs::create_dir(&store.path).unwrap();
        std::fs::write(store.path.join("occupied"), b"").unwrap();
        let recorder = store.admit_recorder().unwrap();
        store.finish_recording(&one_page(recorder, 0), [true; TIERS]);
        let result = store.try_persist_known();
        assert!(result.is_err(), "{result:?}");
        assert!(!store.unpublished.load(SeqCst));
    }
    /// The set four long-held clones of one workload leave: a page first touched at 2.9 s
    /// and one at 91.9 s, each recorded four times, so the set is frozen.
    fn long_held_workloads_set(mem_len: u64) -> PageSet {
        let mut set = PageSet::empty(mem_len);
        set.insert_range_at(3 * GRANULE, GRANULE, 29);
        set.insert_range_at(11 * GRANULE, GRANULE, 919);
        set.tier_recordings = [RECORDING_CLONES; TIERS];
        set
    }

    /// A store opened for one workload (`--working-set-key`) neither loads another
    /// workload's recordings nor is frozen by them, and what it records stays out of the
    /// other's set. Before keys, every serve of a snapshot shared one set: long-held clones
    /// added pages they touched seconds and minutes in, and every 1 s clone replayed them.
    #[test]
    fn a_keyed_store_never_sees_another_workloads_recordings() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let shared =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        for _ in 0..RECORDING_CLONES {
            let mut recorder = shared
                .admit_recorder()
                .expect("the shared set is not frozen yet");
            recorder.insert_range_at(3 * GRANULE, GRANULE, 29);
            recorder.insert_range_at(11 * GRANULE, GRANULE, 919);
            shared.finish_recording(&recorder, [true; TIERS]);
        }
        shared.merge_and_persist(&PageSet::empty(mem_len)).unwrap();

        let start = WorkingSetKey::parse("start").unwrap();
        let keyed = WorkingSetStore::open(&mem, mem_len, &config, &lock, &start).unwrap();
        assert_eq!(
            keyed.to_prefetch(),
            PageSet::empty(mem_len),
            "a new key loaded another workload's recordings"
        );
        let mut recorder = keyed
            .admit_recorder()
            .expect("another workload's recordings froze a new key");
        recorder.insert_range_at(5 * GRANULE, GRANULE, 1);
        keyed.finish_recording(&recorder, [true; TIERS]);
        keyed.merge_and_persist(&PageSet::empty(mem_len)).unwrap();

        let mut expected = PageSet::empty(mem_len);
        expected.insert_range_at(5 * GRANULE, GRANULE, 1);
        expected.tier_recordings = [1; TIERS];
        assert_eq!(
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &start)
                .unwrap()
                .to_prefetch(),
            expected,
            "the key's own recording"
        );
        assert_eq!(
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED)
                .unwrap()
                .to_prefetch(),
            long_held_workloads_set(mem_len),
            "the keyed recording changed the shared set"
        );
    }

    /// No key is the sidecar and lock every release before keys used, so a store opened
    /// without one reads and writes exactly the files it did.
    #[test]
    fn the_unkeyed_working_set_keeps_its_file_names() {
        let (dir, mem, config, lock, mem_len) = bound_fixture();
        let store =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        assert_eq!(
            WorkingSetStore::path_for(&mem, &WorkingSetKey::UNKEYED),
            dir.path().join("memory.bin.working-set")
        );
        assert_eq!(
            store.sidecar_path(),
            dir.path().join("memory.bin.working-set")
        );
        assert_eq!(
            store.sidecar_lock_path(),
            dir.path().join("memory.bin.working-set.lock")
        );
        assert_eq!(store.workload().to_string(), "(none)");
    }

    /// A keyed set has a sidecar and a lock of its own, named for the key behind an `@` so no
    /// name of the unkeyed set's (`.lock`, `.<uuid>.tmp`) can be a keyed one's.
    #[test]
    fn a_keyed_working_set_has_files_of_its_own() {
        let (dir, mem, config, lock, mem_len) = bound_fixture();
        let start = WorkingSetKey::parse("start").unwrap();
        let store = WorkingSetStore::open(&mem, mem_len, &config, &lock, &start).unwrap();
        assert_eq!(
            WorkingSetStore::path_for(&mem, &start),
            dir.path().join("memory.bin.working-set@start")
        );
        assert_eq!(
            store.sidecar_path(),
            dir.path().join("memory.bin.working-set@start")
        );
        assert_eq!(
            store.sidecar_lock_path(),
            dir.path().join("memory.bin.working-set@start.lock")
        );
        assert_eq!(store.workload().to_string(), "start");
    }

    /// Serves of different keys publish without waiting on each other: each set has its own
    /// lock, and a publication that finds its lock busy is skipped.
    #[test]
    fn two_keys_publish_while_the_others_lock_is_held() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let stores = ["start", "render"].map(|name| {
            let key = WorkingSetKey::parse(name).unwrap();
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &key).unwrap()
        });
        for (held, publishing) in [(0, 1), (1, 0)] {
            let lock_file = File::options()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(stores[held].sidecar_lock_path())
                .unwrap();
            let guard = Flock::lock(lock_file, FlockArg::LockExclusiveNonblock)
                .map_err(|(_, err)| err)
                .unwrap();
            let recorder = stores[publishing].admit_recorder().unwrap();
            stores[publishing]
                .finish_recording(&one_page(recorder, publishing as u64), [true; TIERS]);
            let outcome = stores[publishing].try_persist_known().unwrap();
            assert!(
                outcome.is_some_and(|outcome| outcome.persisted),
                "{} waited on {}'s lock: {outcome:?}",
                stores[publishing].workload(),
                stores[held].workload()
            );
            drop(guard);
        }
    }

    /// A key names a file, so only `[a-z0-9][a-z0-9-]{0,62}` is accepted: nothing empty, no
    /// path separator, no dot, no upper case, nothing longer than 63 characters.
    #[test]
    fn a_key_from_the_environment_that_is_not_unicode_is_refused() {
        use std::os::unix::ffi::OsStringExt;
        let not_unicode = std::ffi::OsString::from_vec(vec![b's', 0xff]);
        let err = WorkingSetKey::from_env_value(Err(std::env::VarError::NotUnicode(not_unicode)));
        assert!(
            err.is_err(),
            "a non-UTF-8 {WORKING_SET_KEY_ENV} selected {:?} instead of failing",
            err.map(|k| k.to_string())
        );
        assert_eq!(
            WorkingSetKey::from_env_value(Err(std::env::VarError::NotPresent)).unwrap(),
            WorkingSetKey::UNKEYED
        );
        assert_eq!(
            WorkingSetKey::from_env_value(Ok("start".into()))
                .unwrap()
                .name(),
            Some("start")
        );
    }

    #[test]
    fn a_working_set_key_is_a_short_safe_name() {
        for refused in [
            "",
            "../x",
            "a/b",
            "A",
            "start.lock",
            "-start",
            "start@1",
            "s t",
        ] {
            let error = WorkingSetKey::parse(refused)
                .err()
                .unwrap_or_else(|| panic!("{refused:?} was accepted"));
            assert!(
                format!("{error:#}").contains("lowercase letters, digits and '-'"),
                "the refusal of {refused:?} must give the rule: {error:#}"
            );
        }
        assert!(
            WorkingSetKey::parse(&"a".repeat(64)).is_err(),
            "64 characters"
        );
        for accepted in ["start", "start-rate", "0", "a1-b2", &"a".repeat(63)] {
            let key = WorkingSetKey::parse(accepted).unwrap();
            assert_eq!(key.name(), Some(accepted));
        }
        assert_eq!(
            WorkingSetKey::from_arg(None).unwrap(),
            WorkingSetKey::UNKEYED
        );
        assert_eq!(
            WorkingSetKey::from_arg(Some("start")).unwrap().name(),
            Some("start")
        );
        assert!(WorkingSetKey::from_arg(Some("../x")).is_err());
    }

    #[test]
    fn covered_tiers_matches_tier_upper_bounds() {
        assert_eq!(
            covered_tiers(Duration::from_millis(499), false),
            [false; TIERS]
        );
        let mut t0 = [false; TIERS];
        t0[0] = true;
        assert_eq!(covered_tiers(Duration::from_millis(500), false), t0);
        assert_eq!(covered_tiers(Duration::from_millis(999), false), t0);
        let mut t01 = t0;
        t01[1] = true;
        assert_eq!(covered_tiers(Duration::from_secs(1), false), t01);
        let mut all_bounded = [true; TIERS];
        all_bounded[TIERS - 1] = false;
        assert_eq!(covered_tiers(Duration::from_secs(256), false), all_bounded);
        assert_eq!(covered_tiers(Duration::from_millis(1), true), [true; TIERS]);
    }

    /// Four 1 s recordings freeze tiers 0 and 1 (<=0.5 s and 0.5-1 s), so a fifth 1 s
    /// recording adds no page to them, while later unfrozen tiers still accept pages.
    #[test]
    fn short_recordings_freeze_the_tiers_they_cover() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let store =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        let one_sec = covered_tiers(Duration::from_secs(1), false);
        for g in 0..RECORDING_CLONES {
            let mut recorder = store.admit_recorder().unwrap();
            recorder.insert_range_at(g * GRANULE, GRANULE, 1); // tier 0
            recorder.insert_range_at((4 + g) * GRANULE, GRANULE, 8); // tier 1
            store.finish_recording(&recorder, one_sec);
        }
        store.merge_and_persist(&PageSet::empty(mem_len)).unwrap();

        // A fifth 1 s recording discovers a new tier-0 page and a new tier-1 page: neither
        // enters the frozen tiers.
        let mut fifth = store
            .admit_recorder()
            .expect("later tiers are not frozen yet");
        fifth.insert_range_at(8 * GRANULE, GRANULE, 2); // tier 0 (frozen)
        fifth.insert_range_at(9 * GRANULE, GRANULE, 9); // tier 1 (frozen)
        fifth.insert_range_at(10 * GRANULE, GRANULE, 15); // tier 2 (unfrozen)
        store.finish_recording(&fifth, one_sec);
        store.merge_and_persist(&PageSet::empty(mem_len)).unwrap();

        let reloaded =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        for (where_at, set) in [
            ("memory", store.to_prefetch()),
            ("disk", reloaded.to_prefetch()),
        ] {
            assert!(
                !set.contains(8),
                "{where_at}: fifth 1 s recording added a page to frozen tier 0"
            );
            assert!(
                !set.contains(9),
                "{where_at}: fifth 1 s recording added a page to frozen tier 1"
            );
            assert!(
                set.contains(10),
                "{where_at}: unfrozen tier 2 must still accept pages"
            );
        }
    }

    /// After short recordings freeze the early tiers, a long recording adds its late pages
    /// but adds nothing to a frozen early tier and cannot pull an unfrozen page's stamp into
    /// a frozen early tier.
    #[test]
    fn a_long_recording_adds_nothing_to_a_frozen_early_tier() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let store =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        let one_sec = covered_tiers(Duration::from_secs(1), false);
        for i in 0..RECORDING_CLONES {
            let mut recorder = store.admit_recorder().unwrap();
            recorder.insert_range_at(0, GRANULE, 1); // tier 0
            if i == 0 {
                recorder.insert_range_at(3 * GRANULE, GRANULE, 30); // tier 3 (unfrozen)
            }
            store.finish_recording(&recorder, one_sec);
        }
        store.merge_and_persist(&PageSet::empty(mem_len)).unwrap();

        let mut long = store
            .admit_recorder()
            .expect("late tiers are still unfrozen");
        long.insert_range_at(GRANULE, GRANULE, 2); // new page in frozen tier 0
        long.insert_range_at(2 * GRANULE, GRANULE, 30); // new page in unfrozen tier 3
        long.insert_range_at(3 * GRANULE, GRANULE, 2); // stamp move into frozen tier 0
        store.finish_recording(&long, [true; TIERS]);
        store.merge_and_persist(&PageSet::empty(mem_len)).unwrap();

        let reloaded =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        for (where_at, set) in [
            ("memory", store.to_prefetch()),
            ("disk", reloaded.to_prefetch()),
        ] {
            assert!(set.contains(0), "{where_at}: original tier-0 page lost");
            assert!(
                !set.contains(1),
                "{where_at}: long recording added a page to frozen tier 0"
            );
            assert!(
                set.contains(2),
                "{where_at}: long recording's unfrozen tier-3 page was dropped"
            );
            assert_eq!(
                set.first_touch(3),
                30,
                "{where_at}: long recording moved a page's stamp into frozen tier 0"
            );
        }
    }

    /// Two stores opened before a tier freezes: once the first publishes the freeze, the
    /// second's publication reads the freshly frozen tier under the flock, drops its own
    /// additions and stamp moves into that tier, and replaces its local frozen tier with the
    /// disk copy.
    #[test]
    fn two_stores_opened_before_the_freeze_add_nothing_after_it() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let first =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        let second =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        let one_sec = covered_tiers(Duration::from_secs(1), false);

        for _ in 0..RECORDING_CLONES {
            let mut recorder = first.admit_recorder().unwrap();
            recorder.insert_range_at(0, GRANULE, 1); // tier 0
            recorder.insert_range_at(4 * GRANULE, GRANULE, 30); // tier 3
            first.finish_recording(&recorder, one_sec);
        }
        first.merge_and_persist(&PageSet::empty(mem_len)).unwrap();

        // `second` still has an empty local view; its recording adds a new tier-0 page,
        // pulls granule 4 into tier 0, and adds an unfrozen tier-3 page.
        let mut recorder = second.admit_recorder().unwrap();
        recorder.insert_range_at(GRANULE, GRANULE, 2); // tier 0 (frozen on disk)
        recorder.insert_range_at(4 * GRANULE, GRANULE, 2); // stamp move into frozen tier 0
        recorder.insert_range_at(5 * GRANULE, GRANULE, 30); // tier 3 (unfrozen)
        second.finish_recording(&recorder, one_sec);
        second.merge_and_persist(&PageSet::empty(mem_len)).unwrap();

        let disk =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        for (where_at, set) in [
            ("disk", disk.to_prefetch()),
            ("second", second.to_prefetch()),
        ] {
            assert!(
                set.contains(0),
                "{where_at}: disk's frozen tier-0 page missing"
            );
            assert!(
                !set.contains(1),
                "{where_at}: second store added a page to a tier already frozen on disk"
            );
            assert_eq!(
                set.first_touch(4),
                30,
                "{where_at}: second store moved a stamp into a tier already frozen on disk"
            );
            assert!(
                set.contains(5),
                "{where_at}: second store's unfrozen tier-3 page was dropped"
            );
        }
    }

    /// A format-version 3 sidecar (single whole-set recording count) is refused with
    /// `Unusable::Version(3)` and dropped on load so the store re-records in v4.
    #[test]
    fn a_v3_sidecar_is_dropped_on_load() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let key = ImageKey::of_generation(&mem, &config).unwrap();
        let granules = mem_len.div_ceil(GRANULE);
        let words = (granules as usize).div_ceil(64);
        let mut v3 = Vec::new();
        v3.extend_from_slice(MAGIC);
        v3.extend_from_slice(&3u64.to_le_bytes());
        v3.extend_from_slice(&GRANULE.to_le_bytes());
        v3.extend_from_slice(&mem_len.to_le_bytes());
        v3.extend_from_slice(&granules.to_le_bytes());
        v3.extend_from_slice(&key.0);
        v3.extend_from_slice(&RECORDING_CLONES.to_le_bytes());
        let mut bitmap = vec![0u64; words];
        bitmap[0] = 1; // granule 0
        for w in bitmap {
            v3.extend_from_slice(&w.to_le_bytes());
        }
        v3.extend_from_slice(&1u16.to_le_bytes());

        assert_eq!(
            PageSet::decode_recorded(&v3, &key, mem_len),
            Err(Unusable::Version(3))
        );
        let sidecar = WorkingSetStore::path_for(&mem, &WorkingSetKey::UNKEYED);
        std::fs::write(&sidecar, &v3).unwrap();
        let store =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        assert!(store.to_prefetch().is_empty());
        assert!(store.admit_recorder().is_some());
    }

    /// Once the store already has pages to replay, a covering recording that faults no new
    /// pages still counts toward freezing its covered tiers; otherwise a workload whose first
    /// three clones found every page would never reach the fourth count.
    #[test]
    fn a_covering_recording_with_no_misses_still_counts_toward_freezing_its_tiers() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let store =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        let one_sec = covered_tiers(Duration::from_secs(1), false);
        for g in 0..(RECORDING_CLONES - 1) {
            let mut recorder = store.admit_recorder().unwrap();
            recorder.insert_range_at(g * GRANULE, GRANULE, 1);
            store.finish_recording(&recorder, one_sec);
        }
        // Fourth 1 s clone replayed everything and saw zero demand faults.
        let empty = store.admit_recorder().unwrap();
        store.finish_recording(&empty, one_sec);
        store.merge_and_persist(&PageSet::empty(mem_len)).unwrap();

        // Fifth 1 s clone must not add to frozen tier 0.
        let mut fifth = store.admit_recorder().unwrap();
        fifth.insert_range_at(10 * GRANULE, GRANULE, 1);
        store.finish_recording(&fifth, one_sec);
        assert!(
            !store.to_prefetch().contains(10),
            "tier 0 did not freeze after three faulting recordings and one zero-miss recording"
        );
    }

    /// After a transient write error leaves a dirty union only in memory (`unpublished` is
    /// false so the 10 s progress tick does not spam permanent errors), a subsequent
    /// recording finish that makes no new changes still prompts the worker to publish the
    /// dirty union once I/O recovers.
    #[test]
    fn a_later_no_op_recording_retries_a_dirty_union_after_write_error() {
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let store = Arc::new(
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap(),
        );
        let persistence = WorkingSetPersistence::new(Arc::clone(&store)).unwrap();
        let one_sec = covered_tiers(Duration::from_secs(1), false);

        // Block publication with a non-empty directory at `store.path` (fails rename even as
        // root) while 4 short recordings freeze tier 0 locally.
        std::fs::create_dir(&store.path).unwrap();
        std::fs::write(store.path.join("occupied"), b"").unwrap();
        for g in 0..RECORDING_CLONES {
            let mut recorder = store.admit_recorder().unwrap();
            recorder.insert_range_at(g * GRANULE, GRANULE, 1);
            persistence.finish("vm-fail", recorder, one_sec);
            assert!(persistence.drain(Duration::from_secs(10)));
        }
        assert!(
            !store.unpublished.load(std::sync::atomic::Ordering::SeqCst),
            "write errors must not set the lock-contention retry flag"
        );

        // I/O recovers. A fifth 1 s recording touches only frozen tier 0 (no-op locally).
        std::fs::remove_dir_all(&store.path).unwrap();
        let mut fifth = store.admit_recorder().unwrap();
        fifth.insert_range_at(10 * GRANULE, GRANULE, 1);
        persistence.finish("vm-retry", fifth, one_sec);
        assert!(persistence.drain(Duration::from_secs(10)));

        let reloaded =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        assert_eq!(
            reloaded.to_prefetch().len(),
            RECORDING_CLONES,
            "dirty union was not published on the next recording finish after write recovery"
        );
    }

    /// A failed write must not treat its unpersisted output as authoritative on disk: a
    /// concurrent clone's observation in a tier that is still open on disk must survive in
    /// memory, and the tier must not be frozen locally from a write that failed.
    #[test]
    fn a_failed_write_does_not_freeze_or_drop_concurrent_tier_pages() {
        use std::sync::atomic::Ordering::SeqCst;
        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let one_sec = covered_tiers(Duration::from_secs(1), false);

        // Open `stale` before disk reaches 3 recordings in tier 0.
        let stale =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        let writer =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        for g in 0..(RECORDING_CLONES - 1) {
            let mut recorder = writer.admit_recorder().unwrap();
            recorder.insert_range_at(g * GRANULE, GRANULE, 1);
            writer.finish_recording(&recorder, one_sec);
        }
        writer.merge_and_persist(&PageSet::empty(mem_len)).unwrap();

        // `stale` records 1 completion (would freeze tier 0 if persisted). While the write is
        // in flight, a second clone adds granule 5 to still-open tier 0, and the write fails.
        let mut first = stale.admit_recorder().unwrap();
        first.insert_range_at(4 * GRANULE, GRANULE, 1);
        stale.finish_recording(&first, one_sec);

        let err = stale.merge_and_persist_with(
            &PageSet::empty(mem_len),
            false,
            |_path, _set, _key, _len| {
                let mut concurrent = stale.admit_recorder().unwrap();
                concurrent.insert_range_at(5 * GRANULE, GRANULE, 1);
                stale.finish_recording(&concurrent, one_sec);
                anyhow::bail!("simulated write failure")
            },
        );
        assert!(err.is_err());
        assert!(
            stale.to_prefetch().contains(5),
            "failed write discarded a concurrent clone's page in an open tier"
        );
        assert!(
            stale.tier_completed[0].load(SeqCst) < RECORDING_CLONES,
            "failed write froze tier 0 locally even though disk still has 3 recordings"
        );
    }

    /// A serve that learns every tier froze from another serve's publication emits the
    /// freeze log once, matching the local-freeze transition.
    #[test]
    fn reconciling_a_remote_freeze_logs_the_freeze_once() {
        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
            type Writer = Captured;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let (_dir, mem, config, lock, mem_len) = bound_fixture();
        let peer =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        let writer =
            WorkingSetStore::open(&mem, mem_len, &config, &lock, &WorkingSetKey::UNKEYED).unwrap();
        for g in 0..RECORDING_CLONES {
            let recorder = writer.admit_recorder().unwrap();
            writer.finish_recording(&one_page(recorder, g), [true; TIERS]);
        }
        writer.merge_and_persist(&PageSet::empty(mem_len)).unwrap();

        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            peer.merge_and_persist(&PageSet::empty(mem_len)).unwrap();
            peer.merge_and_persist(&PageSet::empty(mem_len)).unwrap();
        });

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            log.matches("froze the recorded working set").count(),
            1,
            "expected one freeze log on remote-freeze reconciliation; captured: {log}"
        );
    }
}

#[cfg(test)]
#[path = "working_set_proof.rs"]
mod working_set_proof;
