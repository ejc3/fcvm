//! What an export that sent an image disk whole knows of its bytes afterwards, so the next export
//! of a snapshot of that image can leave them out (`snapshot export --without-image-disk`).
//!
//! An image disk is tens of GiB, no VM writes to it, and every snapshot of the image names it. The
//! export that reads it has its SHA-256 and the digest of its entry in the archive. They are kept
//! under what a write to the file changes or can change: its path, inode, change time,
//! modification time and length, where its data lies, and the bytes that `sampled_fingerprint`
//! reads. A change time cannot be set, and one that is not older than any filesystem's clock
//! granularity is not used, because a later write could leave it as it is. The boot of the host is
//! part of the key too: nothing syncs the file for this, so after a crash it can lack bytes under
//! the same times.
//!
//! Whatever is missing or differs, [`recall`] fails, and the disk has to be read.
//!
//! A store through a shared mapping can change a page that is already dirty and leave the change
//! time. Nothing maps an image disk that way. If something did, the archive would still have the
//! bytes that the snapshot was taken against, which are those of the earlier export, and only the
//! refusal of a whole export would be missing.

use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::storage::snapshot_archive::{EntryRecord, FileRuns};

/// A change to what is kept changes this.
const NAMESPACE: &str = "sent-image-disk-v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SentDisk {
    /// The SHA-256 of the file's bytes, which is what a snapshot records.
    pub sha256: String,
    /// The disk's entry in the archive.
    pub record: EntryRecord,
}

/// What [`remember`] and [`recall`] go by, taken of the open file and of the `runs` of its data. It
/// reads samples of the file, so who wants to know whether the file was cached asks before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key(String);

impl Key {
    pub fn of(file: &File, runs: &FileRuns) -> Result<Self> {
        let found = file.metadata().context("stat-ing the image disk")?;
        ensure!(
            crate::storage::pmem_store::is_settled(&found),
            "the image disk changed a moment ago"
        );
        let fingerprint = crate::utils::sampled_fingerprint(file, found.len())
            .context("reading samples of the image disk")?;
        let boot = crate::runtime_dir::Host::current()?.boot_id;
        Ok(Self(format!(
            "{NAMESPACE}:{boot}:{}:{}:{}.{:09}:{}.{:09}:{}:{}:{fingerprint}",
            found.dev(),
            found.ino(),
            found.ctime(),
            found.ctime_nsec(),
            found.mtime(),
            found.mtime_nsec(),
            found.len(),
            runs.digest(),
        )))
    }
}

/// Keep what an export found out about `file`, open from `path`. `before` is its key from before
/// the export read its first byte.
pub fn remember(path: &Path, file: &File, before: &Key, sent: &SentDisk) -> Result<()> {
    ensure!(
        Key::of(file, &FileRuns::of(file)?)? == *before,
        "the image disk changed while it was exported"
    );
    let sent = serde_json::to_string(sent).context("writing down the image disk's digests")?;
    crate::version_cache::derived_from_file(path, &before.0, |_| Ok(sent))?;
    Ok(())
}

/// What [`remember`] kept for `file`, open from `path`, if the file is unchanged since and its data
/// has the same `runs`.
pub fn recall(path: &Path, file: &File, runs: &FileRuns) -> Result<SentDisk> {
    let key = Key::of(file, runs)?;
    let kept = crate::version_cache::derived_from_file(path, &key.0, |_| {
        anyhow::bail!("no export on this host has read it as it is now")
    })?;
    serde_json::from_str(&kept).context("reading the image disk's digests")
}
