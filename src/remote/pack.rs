//! Makes the two objects of a snapshot.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{ensure, Context, Result};

use super::manifest::{
    packed_file, sha256, Chunk, Disk, Header, Manifest, Run, SmallFile, MAX_MANIFEST, PAGE, PIECE,
};

/// What a pack is made of.
pub struct Pack<'a> {
    /// The snapshot's archive, unpacked.
    pub dir: &'a Path,
    pub tag: &'a str,
    /// The memory that a starting VM uses, in the order in which it arrives.
    pub first: Vec<Run>,
    /// The pieces of its disks that it uses, in order: what `--record-disk-reads` writes.
    pub disk_reads: Option<&'a Path>,
    /// Where `data` and `manifest` go.
    pub out: &'a Path,
    /// The bytes of a chunk that a starting VM uses, and of any other.
    pub front_chunk: u64,
    pub chunk: u64,
    /// The snapshot's write set.
    pub written: Option<String>,
}

/// What came out, in bytes and counts.
#[derive(serde::Serialize)]
pub struct Packed {
    pub memory_bytes: u64,
    pub disk_bytes: u64,
    pub front_memory_bytes: u64,
    pub front_disk_bytes: u64,
    pub manifest_bytes: u64,
    pub chunks: usize,
}

/// The stretches of `file` that have data, in whole pages.
fn data_runs(file: &File, len: u64) -> Result<Vec<Run>> {
    let seek = |from: u64, whence| unsafe { libc::lseek(file.as_raw_fd(), from as i64, whence) };
    let mut runs: Vec<Run> = Vec::new();
    let mut at = 0;
    while at < len {
        let start = seek(at, libc::SEEK_DATA);
        if start < 0 {
            let error = std::io::Error::last_os_error();
            ensure!(error.raw_os_error() == Some(libc::ENXIO), "{error}");
            break;
        }
        let end = seek(start as u64, libc::SEEK_HOLE);
        ensure!(end > start, "no end of a stretch of data");
        let start = start as u64 / PAGE * PAGE;
        let end = (end as u64).next_multiple_of(PAGE).min(len);
        match runs.last_mut() {
            Some(last) if last.0 + last.1 >= start => last.1 = end - last.0,
            _ => runs.push((start, end - start)),
        }
        at = end;
    }
    Ok(runs)
}

/// A stretch without the pages of zeros that a file system keeps as data.
fn without_zeros(file: &File, runs: &[Run]) -> Result<Vec<Run>> {
    let mut kept: Vec<Run> = Vec::new();
    let mut buffer = vec![0; 4 << 20];
    for (start, len) in runs {
        let mut at = *start;
        while at < start + len {
            let part = (start + len - at).min(buffer.len() as u64);
            file.read_exact_at(&mut buffer[..part as usize], at)?;
            for (page, bytes) in buffer[..part as usize].chunks(PAGE as usize).enumerate() {
                if bytes.iter().all(|byte| *byte == 0) {
                    continue;
                }
                let (offset, len) = (at + page as u64 * PAGE, bytes.len() as u64);
                match kept.last_mut() {
                    Some(last) if last.0 + last.1 == offset => last.1 += len,
                    _ => kept.push((offset, len)),
                }
            }
            at += part;
        }
    }
    Ok(kept)
}

/// `runs` without the pages in `taken`.
fn minus(runs: &[Run], taken: &HashSet<u64>) -> Vec<Run> {
    let mut left: Vec<Run> = Vec::new();
    for (start, len) in runs {
        for at in (*start..start + len).step_by(PAGE as usize) {
            if taken.contains(&at) {
                continue;
            }
            match left.last_mut() {
                Some(last) if last.0 + last.1 == at && at != *start => last.1 += PAGE,
                _ => left.push((at, PAGE)),
            }
        }
    }
    left
}

struct Writer {
    out: BufWriter<File>,
    at: u64,
    chunks: Vec<Chunk>,
    runs: Vec<Vec<Run>>,
}

impl Writer {
    fn chunk(
        &mut self,
        file: &File,
        disk: Option<usize>,
        runs: Vec<Run>,
        front: bool,
    ) -> Result<()> {
        let len: u64 = runs.iter().map(|run| run.1).sum();
        if len == 0 {
            return Ok(());
        }
        let mut bytes = vec![0; len as usize];
        let mut rest = &mut bytes[..];
        for (at, len) in &runs {
            let (these, after) = rest.split_at_mut(*len as usize);
            file.read_exact_at(these, *at)?;
            rest = after;
        }
        self.out.write_all(&bytes)?;
        self.chunks.push(Chunk {
            at: self.at,
            len: u32::try_from(len)?,
            sha256: sha256(&bytes),
            disk,
            runs: runs.len(),
            front,
        });
        self.runs.push(runs);
        self.at += len;
        Ok(())
    }

    /// Chunks of at most `size` bytes.
    fn chunks(&mut self, file: &File, runs: &[Run], size: u64, front: bool) -> Result<()> {
        let mut these: Vec<Run> = Vec::new();
        let mut room = size;
        for (at, len) in runs {
            let (mut at, mut len) = (*at, *len);
            while len > 0 {
                let part = len.min(room);
                match these.last_mut() {
                    Some(last) if last.0 + last.1 == at => last.1 += part,
                    _ => these.push((at, part)),
                }
                (at, len, room) = (at + part, len - part, room - part);
                // A frame of fcvm's protocol has at most 65,536 runs.
                if room == 0 || these.len() == 1 << 16 {
                    self.chunk(file, None, std::mem::take(&mut these), front)?;
                    room = size;
                }
            }
        }
        self.chunk(file, None, these, front)
    }
}

fn lines(path: Option<&Path>) -> Result<Vec<serde_json::Value>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let file = File::open(path).with_context(|| path.display().to_string())?;
    let lines = BufReader::new(file).lines();
    lines
        .map(|line| Ok(serde_json::from_str(&line?)?))
        .collect()
}

/// Every file under `dir`, as names in the archive.
fn files_under(dir: &Path, prefix: &str, names: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if entry.file_type()?.is_dir() {
            files_under(&entry.path(), &format!("{name}/"), names)?;
        } else {
            names.push(name);
        }
    }
    names.sort();
    Ok(())
}

/// How the memory near the recorded pages follows them: what is in the same granule of this
/// size, in chunks of that size.
const NEAR: [(u64, u64); 2] = [(64 << 10, 1 << 20), (2 << 20, 4 << 20)];

/// The parts of `runs` in a granule that has one of the pages in `of`, and the others.
fn by_nearness(runs: &[Run], of: &HashSet<u64>, granule: u64) -> (Vec<Run>, Vec<Run>) {
    let granules: HashSet<u64> = of.iter().map(|page| page / granule).collect();
    let (mut near, mut far): (Vec<Run>, Vec<Run>) = Default::default();
    for (mut at, len) in runs.iter().copied() {
        let end = at + len;
        while at < end {
            let part = (end - at).min(granule - at % granule);
            let these = match granules.contains(&(at / granule)) {
                true => &mut near,
                false => &mut far,
            };
            match these.last_mut() {
                Some(last) if last.0 + last.1 == at => last.1 += part,
                _ => these.push((at, part)),
            }
            at += part;
        }
    }
    (near, far)
}

pub fn pack(args: Pack) -> Result<Packed> {
    // A directory of its own: beside the files of another pack a manifest could describe data
    // that is not its own.
    // It holds a VM's memory, which other users of this host must not read.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(args.out)
        .with_context(|| format!("making {}", args.out.display()))?;
    let create = |name: &str| {
        let mut options = File::options();
        options.write(true).create_new(true).mode(0o600);
        options.open(args.out.join(name))
    };
    let mut names = Vec::new();
    files_under(args.dir, "", &mut names)?;
    let memory = "snapshot/memory.bin";
    let (disks, small): (Vec<_>, Vec<_>) = names
        .into_iter()
        .filter(|name| name != memory)
        .partition(|name| name.starts_with("snapshot/disk/") || name.starts_with("external/"));

    let mut writer = Writer {
        out: BufWriter::new(create("data")?),
        at: 0,
        chunks: Vec::new(),
        runs: Vec::new(),
    };
    let image = File::open(args.dir.join(memory))?;
    let image_len = image.metadata()?.len();
    let runs = without_zeros(&image, &data_runs(&image, image_len)?)?;

    let mut listed = HashSet::new();
    let mut first = Vec::new();
    let has = |page: u64| {
        let after = runs.partition_point(|run| run.0 <= page);
        after > 0 && page < runs[after - 1].0 + runs[after - 1].1
    };
    for (start, len) in &args.first {
        for page in (*start..start + len).step_by(PAGE as usize) {
            if has(page) && listed.insert(page) {
                first.push((page, PAGE));
            }
        }
    }
    writer.chunks(&image, &first, args.front_chunk, true)?;
    let front_memory = writer.at;

    let mut open = Vec::new();
    for name in &disks {
        let file = File::open(args.dir.join(name))?;
        let len = file.metadata()?.len();
        let runs = without_zeros(&file, &data_runs(&file, len)?)?;
        // The data of each piece.
        let mut pieces = vec![Vec::new(); len.div_ceil(PIECE) as usize];
        for (mut at, len) in runs {
            let end = at + len;
            while at < end {
                let part = (end - at).min(PIECE - at % PIECE);
                pieces[(at / PIECE) as usize].push((at, part));
                at += part;
            }
        }
        open.push((file, len, pieces));
    }
    let mut used = HashSet::new();
    for line in lines(args.disk_reads)? {
        let name = line["disk"].as_str().context("no disk")?;
        let disk = disks.iter().position(|disk| disk == name);
        let disk = disk.with_context(|| format!("no disk {name}"))?;
        let offset = line["offset"].as_u64().context("no offset")?;
        let piece = (offset / PIECE) as usize;
        if used.insert((disk, piece)) {
            // The recording may be of an earlier snapshot, with a larger disk.
            let runs = open[disk].2.get(piece).cloned();
            let runs = runs.with_context(|| format!("{name} has no byte {offset}"))?;
            writer.chunk(&open[disk].0, Some(disk), runs, true)?;
        }
    }
    let front = writer.at;
    // Then what is near those pages. The kernel gives a VM other pages than it gave the
    // recorded ones, but mostly neighbours of them.
    let mut rest = minus(&runs, &listed);
    for (granule, chunk) in NEAR {
        let (near, far) = by_nearness(&rest, &listed, granule);
        writer.chunks(&image, &near, chunk.min(args.chunk), false)?;
        rest = far;
    }
    writer.chunks(&image, &rest, args.chunk, false)?;
    for (disk, (file, _, pieces)) in open.iter().enumerate() {
        let mut these: Vec<Run> = Vec::new();
        for (piece, runs) in pieces.iter().enumerate() {
            if used.contains(&(disk, piece)) {
                continue;
            }
            let len: u64 = these.iter().chain(runs).map(|run| run.1).sum();
            if len > args.chunk {
                writer.chunk(file, Some(disk), std::mem::take(&mut these), false)?;
            }
            these.extend(runs);
        }
        writer.chunk(file, Some(disk), these, false)?;
    }
    writer.out.flush()?;

    let mut kept = Vec::new();
    let mut files = Vec::new();
    for name in small {
        let bytes = std::fs::read(args.dir.join(&name)).with_context(|| name.clone())?;
        if let Some(bytes) = packed_file(&name, &bytes)? {
            files.push(bytes.into_owned());
            kept.push(name);
        }
    }
    let manifest = Manifest {
        header: Header {
            tag: args.tag.to_string(),
            image_len,
            data_len: writer.at,
            chunks: writer.chunks,
            disks: disks
                .iter()
                .zip(&open)
                .map(|(name, disk)| Disk {
                    name: name.clone(),
                    len: disk.1,
                })
                .collect(),
            memory_runs: runs.len(),
            files: kept
                .into_iter()
                .zip(&files)
                .map(|(name, bytes)| SmallFile {
                    name,
                    len: bytes.len() as u64,
                })
                .collect(),
            written: args.written,
        },
        runs: writer.runs,
        memory: runs,
        files,
    };
    let bytes = manifest.to_bytes()?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST,
        "the manifest would have {} bytes, and a fetch takes up to {MAX_MANIFEST}",
        bytes.len()
    );
    create("manifest")?.write_all(&bytes)?;
    let memory: u64 = manifest.memory.iter().map(|run| run.1).sum();
    Ok(Packed {
        memory_bytes: memory,
        disk_bytes: writer.at - memory,
        front_memory_bytes: front_memory,
        front_disk_bytes: front - front_memory,
        manifest_bytes: bytes.len() as u64,
        chunks: manifest.header.chunks.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_pages_come_first_and_every_page_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("in");
        std::fs::create_dir_all(root.join("snapshot/disk")).unwrap();
        let page = |byte: u8| vec![byte; PAGE as usize];
        // Pages 0, 1, 3 and 4 have data.
        let image = [page(1), page(2), page(0), page(4), page(5)].concat();
        std::fs::write(root.join("snapshot/memory.bin"), &image).unwrap();
        let mut disk = vec![0; 2 * PIECE as usize];
        disk[PIECE as usize..][..PAGE as usize].fill(7);
        std::fs::write(root.join("snapshot/disk/disk.raw"), &disk).unwrap();
        let out = dir.path().join("out");
        let args = || Pack {
            dir: &root,
            tag: "t",
            // The third page has no data.
            first: vec![(4 * PAGE, PAGE), (0, PAGE), (2 * PAGE, PAGE)],
            disk_reads: None,
            out: &out,
            front_chunk: 1 << 20,
            chunk: PAGE,
            written: None,
        };
        pack(args()).unwrap();
        // It does not write over a pack that is there.
        assert!(pack(args()).is_err());
        // It is a VM's memory, which is for nobody else on this host.
        for (name, allowed) in [("out", 0o700), ("out/data", 0o600), ("out/manifest", 0o600)] {
            let about = std::fs::metadata(dir.path().join(name)).unwrap();
            let mode = std::os::unix::fs::PermissionsExt::mode(&about.permissions());
            assert_eq!(mode & 0o777, allowed, "{name}");
        }
        let bytes = std::fs::read(dir.path().join("out/manifest")).unwrap();
        let manifest = Manifest::parse(&bytes).unwrap();
        let page = PAGE;
        assert_eq!(manifest.memory, [(0, 2 * page), (3 * page, 2 * page)]);
        assert_eq!(
            manifest.runs,
            [
                vec![(4 * page, page), (0, page)],
                vec![(page, page)],
                vec![(3 * page, page)],
                vec![(PIECE, page)],
            ]
        );
        assert_eq!(manifest.header.chunks[3].disk, Some(0));
        let data = std::fs::read(dir.path().join("out/data")).unwrap();
        assert_eq!(data[..page as usize], image[4 * page as usize..]);
    }

    #[test]
    fn a_recorded_read_past_the_disk_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("in");
        std::fs::create_dir_all(root.join("snapshot/disk")).unwrap();
        std::fs::write(root.join("snapshot/memory.bin"), vec![1; PAGE as usize]).unwrap();
        std::fs::write(root.join("snapshot/disk/disk.raw"), vec![1; PAGE as usize]).unwrap();
        let reads = dir.path().join("reads");
        // Of an earlier snapshot with a larger disk.
        let line = format!(r#"{{"disk":"snapshot/disk/disk.raw","offset":{PIECE}}}"#);
        std::fs::write(&reads, line).unwrap();
        let packed = pack(Pack {
            dir: &root,
            tag: "t",
            first: vec![],
            disk_reads: Some(&reads),
            out: &dir.path().join("out"),
            front_chunk: 1 << 20,
            chunk: PAGE,
            written: None,
        });
        let said = format!("{:#}", packed.err().unwrap());
        assert!(
            said.contains(&format!("disk.raw has no byte {PIECE}")),
            "{said}"
        );
    }

    #[test]
    fn what_is_near_a_listed_page_comes_before_the_rest() {
        let granule = 16 * PAGE;
        let runs = [(0, 20 * PAGE), (40 * PAGE, PAGE), (100 * PAGE, PAGE)];
        let of = HashSet::from([17 * PAGE, 47 * PAGE]);
        let (near, far) = by_nearness(&runs, &of, granule);
        assert_eq!(near, [(16 * PAGE, 4 * PAGE), (40 * PAGE, PAGE)]);
        assert_eq!(far, [(0, 16 * PAGE), (100 * PAGE, PAGE)]);
    }
}
