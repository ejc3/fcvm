//! The `newc` archive the kernel unpacks as a guest's initramfs, written without cpio(1),
//! gzip or a shell. The kernel takes an uncompressed archive as it is.

/// What an entry of the archive is. Every entry is owned by root, which the guest's init is.
pub(crate) enum Entry<'a> {
    Dir,
    Program(&'a [u8]),
    File(&'a [u8]),
}

/// An archive of `entries` by path, which names a directory before what is in it. The same
/// entries give the same bytes: no time and no inode number of this host goes in.
pub(crate) fn newc(entries: &[(&str, Entry)]) -> Vec<u8> {
    let mut archive = Vec::new();
    for (index, (path, entry)) in entries.iter().enumerate() {
        let (mode, links, body): (u32, u32, &[u8]) = match entry {
            Entry::Dir => (libc::S_IFDIR | 0o755, 2, &[]),
            Entry::Program(body) => (libc::S_IFREG | 0o755, 1, body),
            Entry::File(body) => (libc::S_IFREG | 0o644, 1, body),
        };
        append(&mut archive, index as u32 + 1, path, mode, links, body);
    }
    append(&mut archive, 0, "TRAILER!!!", 0, 1, &[]);
    archive
}

fn append(archive: &mut Vec<u8>, inode: u32, path: &str, mode: u32, links: u32, body: &[u8]) {
    let size = u32::try_from(body.len()).expect("an initramfs file is under 4 GiB");
    archive.extend_from_slice(b"070701");
    // inode, mode, uid, gid, links, mtime, size, the file's and the device's major and minor,
    // the length of the name with its NUL, and a checksum that newc leaves 0
    let name_size = path.len() as u32 + 1;
    for field in [inode, mode, 0, 0, links, 0, size, 0, 0, 0, 0, name_size, 0] {
        archive.extend_from_slice(format!("{field:08X}").as_bytes());
    }
    archive.extend_from_slice(path.as_bytes());
    archive.push(0);
    pad(archive);
    archive.extend_from_slice(body);
    pad(archive);
}

/// The next header and a file's bytes start at a multiple of 4.
fn pad(archive: &mut Vec<u8>) {
    archive.resize(archive.len().next_multiple_of(4), 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    /// cpio(1) reads the archive and finds every file with its bytes and its mode, whatever
    /// the lengths of names and files are to a multiple of 4.
    #[test]
    fn cpio_unpacks_what_was_written() {
        let bodies: Vec<Vec<u8>> = (0..5).map(|n| vec![b'x'; n]).collect();
        let mut entries = vec![("bin", Entry::Dir), ("bin/tool", Entry::Program(b"#!tool"))];
        for (path, body) in ["a", "bb", "ccc", "dddd", "eeeee"].iter().zip(&bodies) {
            entries.push((*path, Entry::File(body)));
        }
        let archive = newc(&entries);
        assert_eq!(archive.len() % 4, 0);

        let dir = tempfile::tempdir().unwrap();
        let mut cpio = std::process::Command::new("cpio")
            .args(["-i", "-d", "-m", "--no-absolute-filenames", "--quiet"])
            .current_dir(dir.path())
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        cpio.stdin.take().unwrap().write_all(&archive).unwrap();
        let output = cpio.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && said.is_empty(), "{said}");
        let mode = |path: &str| {
            let meta = std::fs::metadata(dir.path().join(path)).unwrap();
            meta.permissions().mode() & 0o777
        };
        assert_eq!(
            std::fs::read(dir.path().join("bin/tool")).unwrap(),
            b"#!tool"
        );
        assert_eq!(
            (mode("bin"), mode("bin/tool"), mode("a")),
            (0o755, 0o755, 0o644)
        );
        for (path, body) in ["a", "bb", "ccc", "dddd", "eeeee"].iter().zip(&bodies) {
            assert_eq!(
                &std::fs::read(dir.path().join(path)).unwrap(),
                body,
                "{path}"
            );
        }
    }
}
