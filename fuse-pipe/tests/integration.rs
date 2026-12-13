//! Integration tests for fuse-pipe filesystem operations.
//!
//! These tests verify FUSE operations work correctly through the in-process
//! fuse-pipe server/client stack. These tests do NOT require root.
//!
//! Root-requiring tests are in integration_root.rs.
//!
//! See `fuse-pipe/TESTING.md` for complete testing documentation.

mod common;

use std::fs;

use common::{cleanup, unique_paths, FuseMount};
use nix::unistd::{lseek, Whence};

#[test]
fn test_create_and_read_file() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);

    let test_file = fuse.mount_path().join("test.txt");
    fs::write(&test_file, "Hello, fuse-pipe!\n").expect("write file");
    let content = fs::read_to_string(&test_file).expect("read file");
    assert_eq!(content, "Hello, fuse-pipe!\n");
    fs::remove_file(&test_file).expect("remove file");

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

#[test]
fn test_create_directory() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);

    let test_dir = fuse.mount_path().join("testdir");
    fs::create_dir(&test_dir).expect("create dir");
    assert!(test_dir.is_dir());
    fs::remove_dir(&test_dir).expect("remove dir");

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

#[test]
fn test_list_directory() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);
    let mount = fuse.mount_path();

    fs::write(mount.join("a.txt"), "a").expect("write a");
    fs::write(mount.join("b.txt"), "b").expect("write b");
    fs::create_dir(mount.join("subdir")).expect("create subdir");

    let entries: Vec<_> = fs::read_dir(mount)
        .expect("read dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();

    assert!(entries.contains(&"a.txt".to_string()));
    assert!(entries.contains(&"b.txt".to_string()));
    assert!(entries.contains(&"subdir".to_string()));

    fs::remove_file(mount.join("a.txt")).expect("remove a");
    fs::remove_file(mount.join("b.txt")).expect("remove b");
    fs::remove_dir(mount.join("subdir")).expect("remove subdir");

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

/// Unlinking each batch of entries while reading on through the same open directory removes
/// every entry (#2547). busybox `rm -rf` does this, reading with musl's 2048-byte getdents64
/// buffer, so the kernel asks the server for one batch at a time from the last offset it saw.
#[test]
fn test_unlink_while_reading_directory_removes_every_entry() {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    const FILES: usize = 200;
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);
    let dir = fuse.mount_path().join("d");
    fs::create_dir(&dir).expect("create dir");
    for i in 1..=FILES {
        fs::write(dir.join(format!("f{i}")), i.to_string()).expect("write file");
    }

    let path = CString::new(dir.as_os_str().as_bytes()).unwrap();
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    assert!(fd >= 0, "open dir: {}", std::io::Error::last_os_error());

    // linux_dirent64 records are 8-byte aligned.
    let mut buf = vec![0u64; 2048 / 8];
    let mut batches = 0;
    let mut unlinked = 0;
    loop {
        let n = unsafe { libc::syscall(libc::SYS_getdents64, fd, buf.as_mut_ptr(), buf.len() * 8) };
        assert!(n >= 0, "getdents64: {}", std::io::Error::last_os_error());
        if n == 0 {
            break;
        }
        batches += 1;
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, n as usize) };
        let mut at = 0;
        while at < bytes.len() {
            let reclen = u16::from_ne_bytes([bytes[at + 16], bytes[at + 17]]) as usize;
            let name = CStr::from_bytes_until_nul(&bytes[at + 19..at + reclen]).unwrap();
            if name.to_bytes() != b"." && name.to_bytes() != b".." {
                let rc = unsafe { libc::unlinkat(fd, name.as_ptr(), 0) };
                assert_eq!(
                    rc,
                    0,
                    "unlink {name:?}: {}",
                    std::io::Error::last_os_error()
                );
                unlinked += 1;
            }
            at += reclen;
        }
    }
    unsafe { libc::close(fd) };

    let mut left: Vec<_> = fs::read_dir(&dir)
        .expect("read dir")
        .map(|e| e.expect("dir entry").file_name())
        .collect();
    left.sort();
    assert!(
        batches > 1,
        "{FILES} files fit one batch; the test needs more than one"
    );
    assert!(
        left.is_empty(),
        "{} of {FILES} files were never listed ({unlinked} unlinked in {batches} batches): {left:?}",
        left.len()
    );
    fs::remove_dir(&dir).expect("remove dir");

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

#[test]
fn test_nested_file() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);

    let subdir = fuse.mount_path().join("nested");
    let subfile = subdir.join("file.txt");

    fs::create_dir(&subdir).expect("create subdir");
    fs::write(&subfile, "Nested content\n").expect("write nested file");

    let content = fs::read_to_string(&subfile).expect("read nested file");
    assert_eq!(content, "Nested content\n");

    fs::remove_file(&subfile).expect("remove file");
    fs::remove_dir(&subdir).expect("remove dir");

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

#[test]
fn test_file_metadata() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);

    let test_file = fuse.mount_path().join("meta.txt");
    let content = "Some content here";

    fs::write(&test_file, content).expect("write file");

    let meta = fs::metadata(&test_file).expect("get metadata");
    assert!(meta.is_file());
    assert_eq!(meta.len(), content.len() as u64);

    fs::remove_file(&test_file).expect("remove file");

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

#[test]
fn test_rename_across_directories() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);
    let mount = fuse.mount_path();

    let dir1 = mount.join("dir1");
    let dir2 = mount.join("dir2");
    fs::create_dir(&dir1).expect("create dir1");
    fs::create_dir(&dir2).expect("create dir2");

    let file1 = dir1.join("file.txt");
    let file2 = dir2.join("renamed.txt");
    fs::write(&file1, "rename me").expect("write file");

    fs::rename(&file1, &file2).expect("rename across dirs");

    assert!(!file1.exists(), "old path should not exist");
    let contents = fs::read_to_string(&file2).expect("read renamed");
    assert_eq!(contents, "rename me");

    fs::remove_file(&file2).expect("cleanup file");
    fs::remove_dir(&dir1).expect("cleanup dir1");
    fs::remove_dir(&dir2).expect("cleanup dir2");

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

#[test]
fn test_symlink_and_readlink() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);
    let mount = fuse.mount_path();

    let target = mount.join("target.txt");
    let link = mount.join("link.txt");

    fs::write(&target, "hello").expect("write target");
    std::os::unix::fs::symlink(&target, &link).expect("create symlink");

    let link_contents = fs::read_to_string(&link).expect("read via link");
    assert_eq!(link_contents, "hello");

    let link_target = fs::read_link(&link).expect("readlink");
    assert_eq!(link_target, target);

    fs::remove_file(&link).expect("remove link");
    fs::remove_file(&target).expect("remove target");

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

#[test]
fn test_hardlink_survives_source_removal() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    eprintln!("=== Hardlink test paths ===");
    eprintln!("data_dir: {:?}", data_dir);
    eprintln!("mount_dir: {:?}", mount_dir);

    // First check if the underlying data_dir filesystem supports hardlinks
    fs::create_dir_all(&data_dir).expect("create data_dir");
    let test_src = data_dir.join("hardlink_test.txt");
    let test_link = data_dir.join("hardlink_test_link.txt");
    fs::write(&test_src, "test").expect("write test file");
    match fs::hard_link(&test_src, &test_link) {
        Ok(()) => {
            eprintln!("Underlying FS supports hardlinks");
            fs::remove_file(&test_link).ok();
        }
        Err(e) => {
            eprintln!("Underlying FS does NOT support hardlinks: {}", e);
            eprintln!("Skipping test - this is expected on overlayfs/CI environments");
            fs::remove_file(&test_src).ok();
            cleanup(&data_dir, &mount_dir);
            return; // Skip test
        }
    }

    // Check linkat with AT_EMPTY_PATH (used by fuse-backend-rs passthrough)
    fs::remove_file(&test_src).ok();
    if !common::supports_at_empty_path(&data_dir) {
        cleanup(&data_dir, &mount_dir);
        return;
    }

    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);
    let mount = fuse.mount_path();

    let source = mount.join("source.txt");
    let link = mount.join("link.txt");
    fs::write(&source, "hardlink").expect("write source");
    if let Err(e) = fs::hard_link(&source, &link) {
        eprintln!("=== Hardlink failed ===");
        eprintln!("source: {:?} exists={}", source, source.exists());
        eprintln!("link: {:?}", link);
        eprintln!(
            "mount contents: {:?}",
            fs::read_dir(mount).ok().map(|d| d
                .filter_map(|e| e.ok())
                .map(|e| e.file_name())
                .collect::<Vec<_>>())
        );
        panic!("create hardlink failed: {}", e);
    }

    fs::remove_file(&source).expect("remove source");

    let content = fs::read_to_string(&link).expect("read hardlink");
    assert_eq!(content, "hardlink");

    fs::remove_file(&link).expect("cleanup");

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

#[test]
fn test_multi_reader_mount_basic_io() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 4);
    let mount = fuse.mount_path().to_path_buf();

    let handles: Vec<_> = (0..8)
        .map(|i| {
            let m = mount.clone();
            std::thread::spawn(move || {
                let path = m.join(format!("multi-{}.txt", i));
                let data = format!("payload-{}", i);
                fs::write(&path, data.as_bytes()).expect("write");
                let read_back = fs::read_to_string(&path).expect("read");
                assert!(read_back.starts_with("payload-"));
                fs::remove_file(&path).ok();
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

/// Test that RENAME_NOREPLACE returns EEXIST when destination exists.
#[test]
fn test_rename_noreplace_returns_eexist() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);
    let mount = fuse.mount_path();

    let src = mount.join("src.txt");
    let dst = mount.join("dst.txt");
    fs::write(&src, "source").expect("write src");
    fs::write(&dst, "destination").expect("write dst");

    // Use renameat2 with RENAME_NOREPLACE — should fail with EEXIST
    let src_name = std::ffi::CString::new(src.to_str().unwrap()).unwrap();
    let dst_name = std::ffi::CString::new(dst.to_str().unwrap()).unwrap();
    let ret = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            src_name.as_ptr(),
            libc::AT_FDCWD,
            dst_name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    assert_eq!(ret, -1, "renameat2 RENAME_NOREPLACE should fail");
    let err = std::io::Error::last_os_error();
    assert_eq!(
        err.raw_os_error(),
        Some(libc::EEXIST),
        "expected EEXIST, got {:?}",
        err
    );

    // Verify neither file was modified
    assert_eq!(fs::read_to_string(&src).unwrap(), "source");
    assert_eq!(fs::read_to_string(&dst).unwrap(), "destination");

    let _ = fs::remove_file(&src);
    let _ = fs::remove_file(&dst);

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}
/// A directory renamed onto a directory replaces it only when the target is empty or absent.
/// fcvm's name claim rests on this (`StateManager::claim_name`): a claim is a directory
/// holding the claimer's token, renamed onto the name's slot, and the slot of a name in use
/// holds its holder's token. The state directory is mapped into nested guests through this
/// filesystem, so the refusal has to come through it unchanged, with both directories as
/// they were.
#[test]
fn test_rename_directory_onto_directory_needs_an_empty_target() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);
    let mount = fuse.mount_path();

    let names = |dir: &std::path::Path| -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    let slot = mount.join("slot");
    fs::create_dir(&slot).expect("mkdir slot");
    fs::write(slot.join("holder"), "holder").expect("write the holder's token");
    let claim = mount.join(".claim.second");
    fs::create_dir(&claim).expect("mkdir claim");
    fs::write(claim.join("second"), "second").expect("write the claimer's token");

    // Onto a directory with an entry: refused, nothing moved.
    let refused = fs::rename(&claim, &slot).expect_err("renamed onto a non-empty directory");
    assert!(
        matches!(
            refused.raw_os_error(),
            Some(libc::ENOTEMPTY) | Some(libc::EEXIST)
        ),
        "expected ENOTEMPTY, got {refused:?}"
    );
    assert_eq!(names(&slot), ["holder"]);
    assert_eq!(names(&claim), ["second"]);
    assert_eq!(
        names(&data_dir.join("slot")),
        ["holder"],
        "on the host side"
    );

    // Onto an empty directory: it is replaced, and holds what the renamed one held.
    fs::remove_file(slot.join("holder")).expect("unlink the holder's token");
    fs::rename(&claim, &slot).expect("rename onto an empty directory");
    assert_eq!(names(&slot), ["second"]);
    assert!(
        !claim.exists(),
        "the renamed directory is still at its old name"
    );
    assert_eq!(
        names(&data_dir.join("slot")),
        ["second"],
        "on the host side"
    );
    assert_eq!(fs::read_to_string(slot.join("second")).unwrap(), "second");

    // Two claims at once: the one that renames second is refused by the first one's token.
    let third = mount.join(".claim.third");
    fs::create_dir(&third).expect("mkdir claim");
    fs::write(third.join("third"), "third").expect("write the claimer's token");
    let refused = fs::rename(&third, &slot).expect_err("renamed onto the winner's directory");
    assert!(
        matches!(
            refused.raw_os_error(),
            Some(libc::ENOTEMPTY) | Some(libc::EEXIST)
        ),
        "expected ENOTEMPTY, got {refused:?}"
    );

    // Onto no directory at all, after the holder released the name and removed its slot.
    fs::remove_file(slot.join("second")).expect("unlink the token");
    fs::remove_dir(&slot).expect("rmdir the empty slot");
    fs::rename(&third, &slot).expect("rename onto an absent directory");
    assert_eq!(names(&slot), ["third"]);

    // An empty slot is removed only while it is empty.
    let refused = fs::remove_dir(&slot).expect_err("removed a directory with an entry");
    assert_eq!(refused.raw_os_error(), Some(libc::ENOTEMPTY), "{refused:?}");

    let _ = fs::remove_dir_all(&slot);
    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

/// `RENAME_EXCHANGE` swaps two names atomically through the mount. fcvm publishes a VM's
/// state that way (`publish_state` in src/state/manager.rs): the new file is exchanged with
/// the published one, and the old one is unlinked from the temporary name.
#[test]
fn test_rename_exchange_swaps_two_names() {
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);
    let mount = fuse.mount_path();

    let state = mount.join("vm.json");
    let temp = mount.join("vm.json.tmp");
    fs::write(&state, "old state").expect("write state");
    fs::write(&temp, "new state").expect("write temp");
    let state_name = std::ffi::CString::new(state.to_str().unwrap()).unwrap();
    let temp_name = std::ffi::CString::new(temp.to_str().unwrap()).unwrap();
    // SAFETY: both are NUL-terminated paths that outlive the call.
    let ret = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            temp_name.as_ptr(),
            libc::AT_FDCWD,
            state_name.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    assert_eq!(
        ret,
        0,
        "renameat2 RENAME_EXCHANGE: {:?}",
        std::io::Error::last_os_error()
    );
    assert_eq!(fs::read_to_string(&state).unwrap(), "new state");
    assert_eq!(fs::read_to_string(&temp).unwrap(), "old state");
    assert_eq!(
        fs::read_to_string(data_dir.join("vm.json")).unwrap(),
        "new state",
        "on the host side"
    );
    assert_eq!(
        fs::read_to_string(data_dir.join("vm.json.tmp")).unwrap(),
        "old state",
        "on the host side"
    );

    // With nothing at the second name there is nothing to exchange with.
    fs::remove_file(&temp).expect("unlink the replaced state");
    // SAFETY: as above.
    let ret = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            temp_name.as_ptr(),
            libc::AT_FDCWD,
            state_name.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    assert_eq!(ret, -1, "exchanged with a name that does not exist");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ENOENT)
    );
    assert_eq!(fs::read_to_string(&state).unwrap(), "new state");

    let _ = fs::remove_file(&state);
    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

#[test]
fn test_lseek_supports_negative_offsets() {
    common::increase_ulimit();

    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, 1);
    let mount = fuse.mount_path();

    let path = mount.join("seek-file");
    fs::write(&path, b"abcdef").expect("write seek file");

    let file = fs::OpenOptions::new()
        .read(true)
        .open(&path)
        .expect("open for lseek");

    let pos = lseek(&file, -2, Whence::SeekEnd).expect("lseek");
    assert_eq!(pos, 4, "should allow negative offsets relative to SEEK_END");

    // Must drop file handle before unmounting to avoid hanging
    drop(file);
    let _ = fs::remove_file(&path);

    drop(fuse);
    cleanup(&data_dir, &mount_dir);
}

/// Bytes of this process's anonymous mappings that are commit-accounted
/// (`ac` in smaps VmFlags), the ones `fork()` checks one at a time.
fn accounted_anonymous_bytes() -> u64 {
    let smaps = fs::read_to_string("/proc/self/smaps").expect("read /proc/self/smaps");
    let (mut total, mut anonymous, mut size) = (0, false, 0);
    for line in smaps.lines() {
        let mut fields = line.split_whitespace();
        let first = fields.next().unwrap_or("");
        if first.contains('-') && first.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            // "start-end perms offset dev inode [path]": anonymous has no path.
            anonymous = fields.nth(4).is_none();
        } else if first == "Size:" {
            size = fields.next().and_then(|kb| kb.parse::<u64>().ok()).unwrap() * 1024;
        } else if first == "VmFlags:" && anonymous && fields.any(|flag| flag == "ac") {
            total += size;
        }
    }
    total
}

/// How many of fuser's reader threads (`fuser-N`) are blocked in read(2) on
/// their FUSE fd. A reader maps its request buffer before its first read.
fn readers_blocked_in_read() -> usize {
    let mut blocked = 0;
    for task in fs::read_dir("/proc/self/task").expect("read /proc/self/task") {
        let task = task.expect("task entry").path();
        let comm = fs::read_to_string(task.join("comm")).unwrap_or_default();
        if !comm.starts_with("fuser-") {
            continue;
        }
        let syscall = fs::read_to_string(task.join("syscall")).unwrap_or_default();
        let number = syscall
            .split_whitespace()
            .next()
            .and_then(|n| n.parse::<i64>().ok());
        if number == Some(libc::SYS_read) {
            blocked += 1;
        }
    }
    blocked
}

/// fc-agent starts a tty exec with fork(). Under vm.overcommit_memory=0,
/// fork() refuses with ENOMEM to copy any one commit-accounted mapping larger
/// than RAM plus swap. fuser gave each reader a 16 MiB heap buffer, adjacent
/// buffers merge into one mapping, and 62 of the guest's 64 side by side
/// exceed a 1 GiB guest's 1,007,956 kB MemTotal: every tty exec then failed
/// with "cannot run "podman": Out of memory (os error 12)" (chaos fuzz, seed
/// 1, op 8 ExecTty). The readers' buffers must not be commit-accounted.
#[test]
fn reader_buffers_are_not_commit_accounted() {
    // fc-agent's default (fc-agent/src/fuse/mod.rs DEFAULT_NUM_READERS).
    const READERS: usize = 64;
    const BUFFER: u64 = 16 << 20;
    common::increase_ulimit();

    let before = accounted_anonymous_bytes();
    let (data_dir, mount_dir) = unique_paths("fuse-integ");
    let fuse = FuseMount::new(&data_dir, &mount_dir, READERS);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while readers_blocked_in_read() < READERS {
        assert!(
            std::time::Instant::now() < deadline,
            "only {} of {READERS} readers reached read(2) within 30 s",
            readers_blocked_in_read()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let grew = accounted_anonymous_bytes().saturating_sub(before);

    drop(fuse);
    cleanup(&data_dir, &mount_dir);

    // Each reader also has a 2 MiB accounted stack, so the readers alone
    // account at least 128 MiB either way. Their buffers would add 1 GiB.
    // vm.overcommit_memory=2 ignores MAP_NORESERVE; this host's value is in the message.
    let overcommit = fs::read_to_string("/proc/sys/vm/overcommit_memory").unwrap_or_default();
    assert!(
        grew < READERS as u64 * BUFFER,
        "a {READERS}-reader mount added {} MiB of commit-accounted anonymous memory \
         (vm.overcommit_memory={}); its read buffers are accounted, which fork() checks",
        grew >> 20,
        overcommit.trim()
    );
}
