//! A restored clone keeps the journald it was snapshotted with, and that journald
//! works (#2210).
//!
//! The restore used to run `systemctl restart systemd-journald`, on the premise that a
//! snapshot taken while journald writes leaves a corrupted journal. It does not: once
//! journald has closed the file, `journalctl --verify` passes on a clone restored from
//! a source that was logging about 100 lines a second. What fails is `journalctl
//! --verify` run while journald writes, which reads the online file under a writer and
//! fails the same way in a VM that was never snapshotted
//! (`Data object references invalid entry`, at an entry appended after its first
//! pass). The restart rotated the journal on every restore and took the restored
//! guest's CPU in its first second.
//!
//! The test restores a clone from a source whose journal is being written, and
//! requires of the clone: the same journald invocation as the source's at the
//! snapshot, active, no failed unit, a line logged after the restore readable, a
//! journal that verifies once journald has archived it, and, after journald's next
//! watchdog ping (the watchdog would kill a journald stuck on its file), the same
//! invocation still active and taking lines.

#![cfg(feature = "integration-slow")]

mod common;

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

const TAG: &str = "fcvm-journal-2210";
const WRITER_PID: &str = "/run/fcvm-journal-2210-writer.pid";

/// Hang guard for one wait on journald's watchdog ping. journald pings between half
/// and three quarters of its 3 minute `WatchdogSec`, so the ping is due within 135 s.
const WATCHDOG_PING_GUARD: Duration = Duration::from_secs(300);

/// Run `script` in the guest (not the container) and parse its `KEY=value` lines.
async fn guest_values(pid: u32, script: &str) -> Result<HashMap<String, String>> {
    let out = common::exec_in_vm(pid, &[script]).await?;
    Ok(out
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect())
}

fn value<'a>(values: &'a HashMap<String, String>, key: &str) -> Result<&'a str> {
    values
        .get(key)
        .map(String::as_str)
        .with_context(|| format!("the guest printed no {key}= line: {values:?}"))
}

/// What the clone's journald looks like, after logging `marker` and syncing.
fn journald_state_script(marker: &str) -> String {
    format!(
        "logger -t {TAG} {marker}; journalctl --sync; \
         echo INVOCATION=$(systemctl show -p InvocationID --value systemd-journald); \
         echo ACTIVE=$(systemctl is-active systemd-journald); \
         echo FAILED=$(systemctl --failed --no-legend --plain | grep -c journald); \
         echo FOUND=$(journalctl -t {TAG} -o cat --no-pager | grep -c -x {marker}); \
         echo WATCHDOG=$(systemctl show -p WatchdogTimestampMonotonic --value systemd-journald)"
    )
}

fn assert_journald_works(values: &HashMap<String, String>, invocation: &str) -> Result<()> {
    assert_eq!(
        value(values, "INVOCATION")?,
        invocation,
        "the restored clone's journald is not the one its snapshot holds: the restore \
         restarted it ({values:?})"
    );
    assert_eq!(value(values, "ACTIVE")?, "active", "{values:?}");
    assert_eq!(value(values, "FAILED")?, "0", "{values:?}");
    assert_eq!(
        value(values, "FOUND")?,
        "1",
        "a line logged in the clone is not in its journal ({values:?})"
    );
    Ok(())
}

#[tokio::test]
async fn a_restored_clone_keeps_a_working_journald_and_a_journal_that_verifies() -> Result<()> {
    let (source_name, clone_name, snapshot_name, _) = common::unique_names("journald");
    let (mut source_child, source_pid) = common::spawn_fcvm_with_logs(
        &[
            "podman",
            "run",
            "--name",
            &source_name,
            "--network",
            "rootless",
            common::TEST_IMAGE,
        ],
        &source_name,
    )
    .await?;

    // The source: a writer logging about 100 lines a second, the line it wrote first
    // in the journal, and journald's invocation id, then the snapshot.
    let snapshotted: Result<String> = async {
        common::poll_health_by_pid(source_pid, 180).await?;
        let started = guest_values(
            source_pid,
            &format!(
                "logger -t {TAG} writer-started; \
                 setsid -f sh -c 'echo $$ > {WRITER_PID}; \
                 while :; do logger -t {TAG} writing; sleep 0.01; done' \
                 </dev/null >/dev/null 2>&1; \
                 journalctl --sync; \
                 echo STARTED=$(journalctl -t {TAG} -o cat --no-pager | grep -c -x writer-started); \
                 echo INVOCATION=$(systemctl show -p InvocationID --value systemd-journald)"
            ),
        )
        .await?;
        anyhow::ensure!(
            value(&started, "STARTED")? == "1",
            "the writer's first line is not in the source's journal: {started:?}"
        );
        let invocation = value(&started, "INVOCATION")?.to_string();
        anyhow::ensure!(!invocation.is_empty(), "no journald invocation id: {started:?}");
        common::create_snapshot_by_pid(source_pid, &snapshot_name).await?;
        Ok(invocation)
    }
    .await;
    common::kill_process(source_pid).await;
    let _ = source_child.wait().await;
    let invocation = match snapshotted {
        Ok(invocation) => invocation,
        Err(error) => {
            let _ = common::delete_snapshot(&snapshot_name).await;
            return Err(error);
        }
    };

    let (mut clone_child, clone_pid) = common::spawn_fcvm_with_logs(
        &[
            "snapshot",
            "run",
            "--snapshot",
            &snapshot_name,
            "--name",
            &clone_name,
        ],
        &clone_name,
    )
    .await?;
    let checked: Result<()> = async {
        common::poll_health_by_pid(clone_pid, 180).await?;

        let restored = guest_values(clone_pid, &journald_state_script("after-restore")).await?;
        println!("  clone after the restore: {restored:?}");
        assert_journald_works(&restored, &invocation)?;

        // The journal itself, read once journald has closed it: the writer (its whole
        // process group) stopped, and `journalctl --rotate`, which returns once journald
        // has archived the online file, so the read cannot race an append. The archived
        // file holds every entry the snapshot held and those the clone wrote after.
        let verify = common::exec_in_vm(
            clone_pid,
            &[&format!(
                "kill -TERM -$(cat {WRITER_PID}); journalctl --rotate; \
                 echo ARCHIVED=$(ls /var/log/journal/*/system@*.journal | wc -l); \
                 journalctl --verify --file='/var/log/journal/*/system@*.journal' \
                 >/tmp/fcvm-journal-verify 2>&1; v=$?; \
                 grep -v '^PASS' /tmp/fcvm-journal-verify; echo VERIFY=$v"
            )],
        )
        .await?;
        println!("  clone journalctl --verify of the archived journal:\n{verify}");
        assert!(
            !verify.lines().any(|line| line == "ARCHIVED=0"),
            "journalctl --rotate archived no journal file, so nothing was verified:\n{verify}"
        );
        assert!(
            verify.lines().any(|line| line == "VERIFY=0"),
            "the restored clone's archived journal fails journalctl --verify:\n{verify}"
        );

        // journald's next watchdog ping after the restore: a journald stuck on its
        // journal file would make none, and systemd would kill it at 3 minutes.
        let before = value(&restored, "WATCHDOG")?.to_string();
        let fcvm = common::find_fcvm_binary()?;
        let wait = tokio::process::Command::new(&fcvm)
            .args([
                "exec",
                "--pid",
                &clone_pid.to_string(),
                "--vm",
                "--",
                "sh",
                "-c",
            ])
            .arg(format!(
                "until [ \"$(systemctl show -p WatchdogTimestampMonotonic --value \
                 systemd-journald)\" != '{before}' ]; do sleep 1; done"
            ))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output();
        let pinged = tokio::time::timeout(WATCHDOG_PING_GUARD, wait)
            .await
            .with_context(|| {
                format!(
                    "the restored clone's journald made no watchdog ping in {:?} \
                     (WatchdogTimestampMonotonic stayed {before})",
                    WATCHDOG_PING_GUARD
                )
            })??;
        anyhow::ensure!(
            pinged.status.success(),
            "waiting for journald's watchdog ping failed: {}",
            String::from_utf8_lossy(&pinged.stderr)
        );

        let later = guest_values(clone_pid, &journald_state_script("after-watchdog")).await?;
        println!("  clone after journald's watchdog ping: {later:?}");
        assert_journald_works(&later, &invocation)?;
        Ok(())
    }
    .await;
    common::kill_process(clone_pid).await;
    let _ = clone_child.wait().await;
    let _ = common::delete_snapshot(&snapshot_name).await;
    checked
}
