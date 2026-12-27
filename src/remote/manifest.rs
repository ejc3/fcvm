//! The manifest: what the bytes of the data object are.
//!
//! The bytes `FCVMPK01`, the length of the JSON as a little-endian 64-bit number, the JSON
//! ([`Header`]), the runs of all chunks as pairs of 64-bit numbers (offset in the image or the
//! disk, and length), the runs of the memory image in the same form, then the small files.

use std::borrow::Cow;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::storage::snapshot::SNAPSHOT_MEMORY_FILE;
use crate::storage::snapshot_archive::TRAILER_NAME;
use crate::storage::unpacked_archive::without_entry;

const MAGIC: &[u8; 8] = b"FCVMPK01";
/// The unit in which a disk arrives (fcvm's DESIGN.md, "A disk can arrive after the import").
pub const PIECE: u64 = 4 << 20;
pub const PAGE: u64 = 4096;
/// More than this is not read. A snapshot of 10 GB has a manifest of 1.5 MB.
pub const MAX_MANIFEST: u64 = 256 << 20;

/// What of the file `name` of an archive belongs in a pack, and in what a fetch writes of one:
/// nothing of the recorded working set, which is for a memory server and whose order the packed
/// memory already has, and a trailer that does not list it. Packs from before held both.
pub fn packed_file<'a>(name: &str, bytes: &'a [u8]) -> Result<Option<Cow<'a, [u8]>>> {
    let sidecar = crate::uffd::WorkingSetStore::path_for(
        Path::new(SNAPSHOT_MEMORY_FILE),
        &crate::uffd::WorkingSetKey::UNKEYED,
    );
    let sidecar = format!("snapshot/{}", sidecar.display());
    Ok(match name {
        _ if name == sidecar => None,
        TRAILER_NAME => Some(without_entry(bytes, &sidecar)?.into()),
        _ => Some(bytes.into()),
    })
}

/// A run of bytes: offset and length.
pub type Run = (u64, u64);

#[derive(Serialize, Deserialize)]
pub struct Header {
    /// The snapshot's tag.
    pub tag: String,
    pub image_len: u64,
    pub data_len: u64,
    pub chunks: Vec<Chunk>,
    pub disks: Vec<Disk>,
    /// Runs in the memory's own list.
    pub memory_runs: usize,
    pub files: Vec<SmallFile>,
    /// The snapshot's write set (`storage::write_set`), for the VMs of a hold.
    pub written: Option<String>,
}

/// Bytes of the data object that are fetched and checked together.
#[derive(Clone, Serialize, Deserialize)]
pub struct Chunk {
    pub at: u64,
    pub len: u32,
    pub sha256: String,
    /// The disk these bytes belong to, or the memory.
    pub disk: Option<usize>,
    /// How many of the list of runs are this chunk's, after those of the chunks before it.
    pub runs: usize,
    /// Whether a starting VM uses it.
    pub front: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Disk {
    /// Its name in the archive.
    pub name: String,
    pub len: u64,
}

#[derive(Serialize, Deserialize)]
pub struct SmallFile {
    pub name: String,
    pub len: u64,
}

pub struct Manifest {
    pub header: Header,
    /// The runs of each chunk.
    pub runs: Vec<Vec<Run>>,
    pub memory: Vec<Run>,
    pub files: Vec<Vec<u8>>,
}

pub fn words(runs: &[Run]) -> impl Iterator<Item = u8> + '_ {
    runs.iter()
        .flat_map(|(at, len)| [*at, *len])
        .flat_map(u64::to_le_bytes)
}

impl Manifest {
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let json = serde_json::to_vec(&self.header)?;
        let mut bytes = MAGIC.to_vec();
        bytes.extend((json.len() as u64).to_le_bytes());
        bytes.extend(json);
        self.runs.iter().for_each(|runs| bytes.extend(words(runs)));
        bytes.extend(words(&self.memory));
        self.files.iter().for_each(|file| bytes.extend(file));
        Ok(bytes)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let rest = bytes.strip_prefix(MAGIC).context("not a manifest")?;
        let (len, rest) = rest.split_first_chunk::<8>().context("cut short")?;
        let len = u64::from_le_bytes(*len) as usize;
        let (json, mut rest) = rest.split_at_checked(len).context("cut short")?;
        let header: Header = serde_json::from_slice(json)?;
        let mut take = |count: usize| -> Result<Vec<Run>> {
            let len = count.checked_mul(16).context("too many runs")?;
            let (these, after) = rest.split_at_checked(len).context("cut short")?;
            rest = after;
            let (words, _) = these.as_chunks::<8>();
            let words: Vec<u64> = words.iter().map(|word| u64::from_le_bytes(*word)).collect();
            Ok(words.chunks(2).map(|run| (run[0], run[1])).collect())
        };
        let counts = header.chunks.iter().map(|chunk| chunk.runs);
        let runs = counts.map(&mut take).collect::<Result<Vec<_>>>()?;
        let memory = take(header.memory_runs)?;
        let mut files = Vec::new();
        for file in &header.files {
            let (these, after) = rest
                .split_at_checked(file.len as usize)
                .context("cut short")?;
            files.push(these.to_vec());
            rest = after;
        }
        ensure!(rest.is_empty(), "bytes after the last file");
        for (chunk, runs) in header.chunks.iter().zip(&runs) {
            let len: u64 = runs.iter().map(|run| run.1).sum();
            ensure!(len == u64::from(chunk.len), "a chunk's runs miss bytes");
        }
        Ok(Self {
            header,
            runs,
            memory,
            files,
        })
    }

    /// `memory.runs`, which the import wants in place of the memory image.
    pub fn memory_list(&self) -> Vec<u8> {
        let mut list = b"FCVMRUN1".to_vec();
        list.extend(self.header.image_len.to_le_bytes());
        list.extend(words(&self.memory));
        list
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn sha256(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manifest_reads_back_and_one_that_is_cut_does_not() {
        let mut manifest = Manifest {
            header: Header {
                tag: "wiki".into(),
                image_len: 1 << 30,
                data_len: 12288,
                chunks: vec![Chunk {
                    at: 0,
                    len: 12288,
                    sha256: sha256(b""),
                    disk: None,
                    runs: 2,
                    front: true,
                }],
                disks: vec![],
                memory_runs: 1,
                files: vec![SmallFile {
                    name: "manifest.json".into(),
                    len: 2,
                }],
                written: None,
            },
            runs: vec![vec![(4096, 4096), (16384, 8192)]],
            memory: vec![(4096, 20480)],
            files: vec![b"{}".to_vec()],
        };
        let bytes = manifest.to_bytes().unwrap();
        let read = Manifest::parse(&bytes).unwrap();
        assert_eq!(read.runs, manifest.runs);
        assert_eq!(read.memory, manifest.memory);
        assert_eq!(read.files, manifest.files);
        assert!(Manifest::parse(&bytes[..bytes.len() - 1]).is_err());
        // So many runs that their bytes are none in 64 bits.
        manifest.header.memory_runs = 1 << 60;
        manifest.memory.clear();
        assert!(Manifest::parse(&manifest.to_bytes().unwrap()).is_err());
    }
}
