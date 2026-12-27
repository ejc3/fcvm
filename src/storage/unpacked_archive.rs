//! An archive from `snapshot export` that is already unpacked in a directory
//! (`fcvm snapshot import --input-dir`): `manifest.json`, `trailer.json`, and every file
//! under its name in the archive, whole.
//!
//! A packed archive is one stream per file, and each file's digest is computed in order, so
//! a file arrives no faster than one thread hashes. A caller that fetches the archive in
//! pieces it checks itself writes each piece to its place in these files, with any number of
//! threads. Nothing here computes a digest: the caller answers for the bytes. What is
//! checked is that the files are the trailer's, by name and length, and regular files.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};

use super::memory_runs::{MemoryRuns, MEMORY_RUNS_FILE};
use super::snapshot::{snapshot_disk_dir, SNAPSHOT_MEMORY_FILE};
use super::snapshot_archive::{
    parse_entry_name, parse_manifest, ArchiveEntry, ArchiveManifest, EntryData, EntryName, Trailer,
    ARCHIVE_VERSION, CHUNK, MANIFEST_NAME, TRAILER_NAME,
};

pub struct UnpackedArchive {
    dir: PathBuf,
    manifest: ArchiveManifest,
    /// The trailer's files, in the archive's order, with their names there.
    entries: Vec<(ArchiveEntry, String)>,
}

impl UnpackedArchive {
    /// With `memory_arrives` the memory image is not there: `memory.runs` is, in its place, and
    /// is the archive's file from here on.
    pub fn open(dir: &Path, memory_arrives: bool) -> Result<Self> {
        let read = |name: &str| {
            let path = dir.join(name);
            std::fs::read(&path).with_context(|| format!("reading {}", path.display()))
        };
        let manifest = parse_manifest(&read(MANIFEST_NAME)?)?;
        let trailer: Trailer =
            serde_json::from_slice(&read(TRAILER_NAME)?).context("parsing trailer.json")?;
        ensure!(
            trailer.archive_version == ARCHIVE_VERSION,
            "trailer.json says archive version {}, not {ARCHIVE_VERSION}",
            trailer.archive_version
        );
        let mut entries = Vec::new();
        let mut externals = 0;
        for mut record in trailer.entries {
            if record.name == MANIFEST_NAME {
                continue;
            }
            let mut name = parse_entry_name(&record.name)?;
            if memory_arrives && name == EntryName::Snapshot(SNAPSHOT_MEMORY_FILE.into()) {
                let relative = PathBuf::from(MEMORY_RUNS_FILE);
                record.name = format!("snapshot/{MEMORY_RUNS_FILE}");
                let path = dir.join(&record.name);
                let runs = MemoryRuns::read(&path)?;
                ensure!(
                    runs.image_len() == record.len,
                    "{} is of a memory image of {} bytes, and the archive's has {}",
                    path.display(),
                    runs.image_len(),
                    record.len
                );
                record.len = std::fs::metadata(&path)?.len();
                record.data_len = record.len;
                name = EntryName::Snapshot(relative);
            }
            if let EntryName::External(index) = name {
                ensure!(
                    index == externals,
                    "trailer.json lists external/{index} where external/{externals} belongs"
                );
                externals += 1;
            }
            let path = dir.join(&record.name);
            let found = std::fs::symlink_metadata(&path)
                .with_context(|| format!("the unpacked archive lacks {}", record.name))?;
            ensure!(
                found.is_file() && found.len() == record.len,
                "{} is not the archive's {}: a regular file of {} bytes",
                path.display(),
                record.name,
                record.len
            );
            entries.push((
                ArchiveEntry {
                    name,
                    len: record.len,
                    data_len: record.data_len,
                },
                record.name,
            ));
        }
        ensure!(
            externals == manifest.externals.len(),
            "the manifest lists {} external files and the trailer {externals}",
            manifest.externals.len()
        );
        Ok(Self {
            dir: dir.to_path_buf(),
            manifest,
            entries,
        })
    }

    pub fn manifest(&self) -> &ArchiveManifest {
        &self.manifest
    }

    /// The bytes of the archive's first file if it is `snapshot/<name>` and at most `limit`
    /// bytes long. It is not among [`UnpackedArchive::files`] from then on.
    pub fn take_first(&mut self, name: &str, limit: u64) -> Result<Vec<u8>> {
        let (entry, archived) = self.entries.first().context("the archive holds no files")?;
        ensure!(
            entry.name == EntryName::Snapshot(PathBuf::from(name)) && entry.len <= limit,
            "the archive's first file is {archived}, {} bytes long, and an export writes {name} \
             first (the limit is {limit})",
            entry.len
        );
        let path = self.dir.join(archived);
        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        self.entries.remove(0);
        Ok(bytes)
    }

    /// Whether another process is still filling one of the files. That can be one of the snapshot's
    /// disks or a storage image: every reader of those asks (`crate::storage::arrival`).
    pub fn has_arriving(&self) -> Result<bool> {
        let mut arriving = false;
        for (entry, path) in self.files() {
            if !crate::storage::arrival::is_incomplete(&path)? {
                continue;
            }
            let may = match &entry.name {
                EntryName::Snapshot(name) => {
                    name.parent() == Some(&snapshot_disk_dir(Path::new("")))
                }
                EntryName::External(index) => {
                    self.manifest.externals.get(*index).is_some_and(|external| {
                        crate::utils::is_overlay_storage_image(&external.path)
                    })
                }
            };
            ensure!(
                may,
                "{} is still arriving, and only a snapshot's disks and a storage image may",
                path.display()
            );
            arriving = true;
        }
        Ok(arriving)
    }

    /// Every file and where it is.
    pub fn files(&self) -> impl Iterator<Item = (&ArchiveEntry, PathBuf)> {
        self.entries
            .iter()
            .map(|(entry, name)| (entry, self.dir.join(name)))
    }
}

/// `trailer.json` without its record of the file `name`, for an archive that leaves it out.
pub(crate) fn without_entry(trailer: &[u8], name: &str) -> Result<Vec<u8>> {
    let mut parsed: Trailer = serde_json::from_slice(trailer).context("parsing trailer.json")?;
    let listed = parsed.entries.len();
    parsed.entries.retain(|entry| entry.name != name);
    if parsed.entries.len() == listed {
        return Ok(trailer.to_vec());
    }
    Ok(serde_json::to_vec(&parsed)?)
}

/// The bytes of one unpacked file, as an archive's reader gives them.
pub struct UnpackedData {
    file: File,
    offset: u64,
    bytes: Vec<u8>,
}

impl UnpackedData {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            file: File::open(path).with_context(|| format!("opening {}", path.display()))?,
            offset: 0,
            bytes: vec![0; CHUNK],
        })
    }
}

impl EntryData for UnpackedData {
    fn next_run(&mut self) -> Result<Option<(u64, &[u8])>> {
        let count = self.file.read_at(&mut self.bytes, self.offset)?;
        let at = self.offset;
        self.offset += count as u64;
        Ok((count > 0).then_some((at, &self.bytes[..count])))
    }

    fn copy_to_with(
        &mut self,
        file: &File,
        mut piece: impl FnMut(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        file.set_len(self.file.metadata()?.len())?;
        while let Some((offset, bytes)) = self.next_run()? {
            file.write_all_at(bytes, offset)?;
            piece(offset, bytes)?;
        }
        Ok(())
    }
}

/// Unpack `archive` into the new directory `dir`, as a caller of `--input-dir` does. It runs in
/// this process, because a `tar` that a test forks holds every file another test has open.
#[cfg(test)]
pub(crate) fn unpack(archive: &[u8], dir: &Path) {
    use super::snapshot_archive::{ArchiveReader, EntryRecord};

    let mut reader = ArchiveReader::new(archive).unwrap();
    let mut entries = Vec::new();
    while let Some(entry) = reader.next_entry().unwrap() {
        let name = match &entry.name {
            EntryName::Snapshot(relative) => format!("snapshot/{}", relative.display()),
            EntryName::External(index) => format!("external/{index}"),
        };
        let path = dir.join(&name);
        crate::paths::ensure_dir(path.parent().unwrap()).unwrap();
        let file = File::create_new(&path).unwrap();
        reader.copy_to_with(&file, |_, _| Ok(())).unwrap();
        entries.push(EntryRecord {
            name,
            len: entry.len,
            data_len: entry.data_len,
            sha256: "not read by an import from a directory".to_owned(),
        });
    }
    let write = |name: &str, json: Vec<u8>| std::fs::write(dir.join(name), json).unwrap();
    write(
        MANIFEST_NAME,
        serde_json::to_vec(reader.manifest()).unwrap(),
    );
    let trailer = Trailer {
        archive_version: ARCHIVE_VERSION,
        entries,
    };
    write(TRAILER_NAME, serde_json::to_vec(&trailer).unwrap());
}
