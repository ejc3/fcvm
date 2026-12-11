//! Write the guest's dirty page cache to its disks before a snapshot pause.
//!
//! A memory snapshot holds the guest's page cache, dirty pages included, and every clone
//! restored from it writes those pages to its own copy of the disks once they are older
//! than the guest's `vm.dirty_expire_centisecs` (30 s). A guest snapshotted 30 s after its
//! container started holds the container's start writes at about that age, so whether a
//! snapshot carries them depends on whether the guest's flusher ran in the last 5 s
//! before the pause. When it carries them, each clone of a ramp writes them back within a
//! few seconds of its restore, and the host's writes and dirty memory during the ramp grow
//! with the number of clones. Writing them once, in the source before the pause, leaves
//! each clone a clean page cache.
//!
//! Only block-device filesystems are written (`syncfs` on each, from
//! [`crate::mounts::block_filesystem_mount_points`]). A FUSE or NFS mount writes to the
//! host, not to a disk the clones copy, and a `sync(2)` would wait on a FUSE server that
//! does not answer. The write runs before the prepare freezes the container and closes the
//! network gate, so the source keeps serving while it runs. It is bounded: past
//! [`FLUSH_BUDGET`] the prepare goes on without it, as the snapshot is correct either way
//! and only its clones' writes depend on it.
//!
//! The writes run in a child process (`fc-agent --sync-filesystems`), not on a thread of
//! the one-shot. The host learns that the prepare finished when the one-shot exits, and a
//! process does not exit while one of its threads is inside `syncfs`: Tokio's runtime waits
//! for a `spawn_blocking` task at shutdown, and the kernel does not reap a thread group
//! while one of its threads is in an uninterruptible wait. A child that outlives the budget
//! is left to finish on its own, and init reaps it.

use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long the prepare waits for the writes before it goes on without them.
pub const FLUSH_BUDGET: Duration = Duration::from_secs(30);

/// What one flush did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Flushed {
    /// The filesystems `syncfs` returned for.
    pub synced: usize,
    /// The filesystems that could not be opened or synced, with the reason.
    pub failed: Vec<(String, String)>,
}

/// The argument that makes `fc-agent` sync the filesystems mounted at the arguments after
/// it and print what it did ([`print_flushed`]).
pub const SYNC_FILESYSTEMS_ARG: &str = "--sync-filesystems";

/// `syncfs` each filesystem mounted at `points`, in order.
pub fn sync_filesystems(points: &[String]) -> Flushed {
    let mut flushed = Flushed::default();
    for point in points {
        let result = std::fs::File::open(Path::new(point)).and_then(|dir| {
            // SAFETY: syncfs takes a descriptor this function owns for the call.
            if unsafe { libc::syncfs(dir.as_raw_fd()) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
        match result {
            Ok(()) => flushed.synced += 1,
            Err(error) => flushed.failed.push((point.clone(), error.to_string())),
        }
    }
    flushed
}

/// What `fc-agent --sync-filesystems` prints: a `failed` line per filesystem that could not
/// be synced (mount point and reason, tab-separated), then `synced <count>`.
pub fn print_flushed(flushed: &Flushed) -> String {
    let mut out = String::new();
    for (point, error) in &flushed.failed {
        out.push_str(&format!("failed {point}\t{error}\n"));
    }
    out.push_str(&format!("synced {}\n", flushed.synced));
    out
}

/// Reads what [`print_flushed`] printed. `None` when the `synced` line is missing.
pub fn parse_flushed(out: &str) -> Option<Flushed> {
    let mut flushed = Flushed::default();
    let mut synced = None;
    for line in out.lines() {
        if let Some(count) = line.strip_prefix("synced ") {
            synced = count.trim().parse().ok();
        } else if let Some(rest) = line.strip_prefix("failed ") {
            let (point, error) = rest.split_once('\t').unwrap_or((rest, ""));
            flushed.failed.push((point.to_string(), error.to_string()));
        }
    }
    flushed.synced = synced?;
    Some(flushed)
}

/// The `Dirty` line of a /proc/meminfo listing, in KiB.
pub fn dirty_kib(meminfo: &str) -> Option<u64> {
    meminfo.lines().find_map(|line| {
        line.strip_prefix("Dirty:")?
            .trim()
            .strip_suffix("kB")?
            .trim()
            .parse()
            .ok()
    })
}

fn read_dirty_kib() -> Option<u64> {
    dirty_kib(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

/// Write the page cache of every block-device filesystem to its disk, waiting at most
/// `budget`. Logs what it wrote and never fails: a snapshot taken without it is correct.
pub async fn flush_dirty_page_cache(budget: Duration) {
    let points = match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(listing) => crate::mounts::block_filesystem_mount_points(&listing),
        Err(error) => {
            eprintln!(
                "[fc-agent] snapshot prepare: not writing the page cache back: \
                 /proc/self/mountinfo: {error}"
            );
            return;
        }
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            eprintln!(
                "[fc-agent] snapshot prepare: not writing the page cache back: \
                 cannot find this executable: {error}"
            );
            return;
        }
    };
    let mut command = tokio::process::Command::new(exe);
    command.arg(SYNC_FILESYSTEMS_ARG).args(&points);
    flush_with(budget, command).await;
}

/// Run `command`, which writes the page cache back and prints [`print_flushed`]'s report,
/// waiting at most `budget` for it, and log the result. Past the budget the child is left
/// running and nothing here waits for it again. Returns the report of a write-back that
/// finished in time.
pub async fn flush_with(budget: Duration, mut command: tokio::process::Command) -> Option<Flushed> {
    use tokio::io::AsyncReadExt;
    let started = Instant::now();
    let before = read_dirty_kib();
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(false);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!(
                "[fc-agent] snapshot prepare: the page cache write-back did not start: {error}"
            );
            return None;
        }
    };
    let mut stdout = child.stdout.take();
    let finished = async {
        let mut out = String::new();
        if let Some(stdout) = stdout.as_mut() {
            stdout.read_to_string(&mut out).await?;
        }
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((out, status))
    };
    match tokio::time::timeout(budget, finished).await {
        Ok(Ok((out, status))) => match parse_flushed(&out) {
            Some(flushed) if status.success() => {
                for (point, error) in &flushed.failed {
                    eprintln!("[fc-agent] snapshot prepare: syncfs {point}: {error}");
                }
                eprintln!(
                    "[fc-agent] snapshot prepare wrote the page cache back: filesystems={} \
                     failed={} dirty_kib_before={} dirty_kib_after={} elapsed_ms={}",
                    flushed.synced,
                    flushed.failed.len(),
                    before.map_or("?".to_string(), |v| v.to_string()),
                    read_dirty_kib().map_or("?".to_string(), |v| v.to_string()),
                    started.elapsed().as_millis()
                );
                Some(flushed)
            }
            _ => {
                eprintln!(
                    "[fc-agent] snapshot prepare: the page cache write-back failed: {status}, \
                     printed {out:?}"
                );
                None
            }
        },
        Ok(Err(error)) => {
            eprintln!("[fc-agent] snapshot prepare: the page cache write-back failed: {error}");
            None
        }
        Err(_) => {
            eprintln!(
                "[fc-agent] snapshot prepare: the page cache write-back took longer than \
                 {budget:?}; snapshotting without waiting for it (dirty_kib_before={})",
                before.map_or("?".to_string(), |v| v.to_string())
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_is_read_in_kib() {
        let meminfo = "MemFree:           28076 kB\nDirty:              1268 kB\n\
                       Writeback:             0 kB\n";
        assert_eq!(dirty_kib(meminfo), Some(1268));
        assert_eq!(dirty_kib("MemFree: 1 kB\n"), None);
        assert_eq!(dirty_kib("Dirty: lots kB\n"), None);
    }

    /// A filesystem that cannot be opened is reported and does not stop the others.
    #[test]
    fn a_missing_mount_point_is_reported_and_the_rest_are_synced() {
        let dir = tempfile::tempdir().unwrap();
        let points = vec![
            "/nonexistent/fc-agent-flush-test".to_string(),
            dir.path().display().to_string(),
        ];
        let flushed = sync_filesystems(&points);
        assert_eq!(flushed.synced, 1);
        assert_eq!(flushed.failed.len(), 1);
        assert_eq!(flushed.failed[0].0, points[0]);
    }

    #[test]
    fn the_sync_report_reads_back() {
        let flushed = Flushed {
            synced: 2,
            failed: vec![(
                "/mnt/a b".to_string(),
                "Permission denied (os error 13)".to_string(),
            )],
        };
        assert_eq!(parse_flushed(&print_flushed(&flushed)), Some(flushed));
        assert_eq!(parse_flushed("failed /x\tno\n"), None);
    }

    /// A write-back that finishes in time is read back from the child's report.
    #[tokio::test]
    async fn a_write_back_in_time_is_reported() {
        let mut command = tokio::process::Command::new("printf");
        command.arg("failed /data\\tRead-only file system\\nsynced 2\\n");
        assert_eq!(
            flush_with(Duration::from_secs(30), command).await,
            Some(Flushed {
                synced: 2,
                failed: vec![("/data".to_string(), "Read-only file system".to_string())],
            })
        );
    }

    /// A write-back that outlives its budget does not keep the one-shot from exiting: the
    /// host learns the prepare finished only when the one-shot's process exits, and a
    /// runtime that still owned the writes would wait for them at shutdown, with the
    /// container frozen and the gate closed.
    #[test]
    fn a_write_back_past_its_budget_does_not_hold_the_one_shot_open() {
        let started = Instant::now();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut command = tokio::process::Command::new("sleep");
            command.arg("5");
            assert_eq!(flush_with(Duration::from_millis(200), command).await, None);
        });
        drop(runtime);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "the one-shot's runtime took {elapsed:?} to shut down after a 200 ms budget"
        );
    }

    /// The prepare writes the page cache back before anything else it does, so the
    /// container is still running and the gate still open while the writes run, and
    /// a snapshot never carries dirty pages for every clone to write back.
    #[test]
    fn the_prepare_writes_the_page_cache_back_before_its_boundary() {
        let source = include_str!("snapshot_network.rs");
        let start = source
            .find("pub async fn prepare_snapshot_network(")
            .expect("prepare_snapshot_network is gone");
        let body = &source[start..start + source[start..].find("\n}\n").unwrap()];
        let flushed = body
            .find("crate::snapshot_flush::flush_dirty_page_cache(crate::snapshot_flush::FLUSH_BUDGET).await;")
            .expect("the prepare no longer writes the page cache back");
        let boundary = body
            .find("prepare_snapshot_network_in(")
            .expect("the prepare no longer runs its boundary");
        assert!(flushed < boundary, "flushed={flushed} boundary={boundary}");
    }
}
