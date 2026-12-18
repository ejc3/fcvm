//! The memory of a `podman prepare`'s VM: no dirty tracking, and the host's transparent huge
//! pages. Its snapshot restores as any other does, on 4 KiB pages with dirty tracking, and a
//! diff snapshot of such a clone holds the right content.

#![cfg(feature = "integration-slow")]

mod common;

use anyhow::{Context, Result};
use std::time::{Duration, Instant};

const MEM_MIB: u64 = 2048;
/// Random data the guest holds in memory (tmpfs) when the snapshot is taken.
const DATA_MIB: u64 = 256;

/// `GET /machine-config` of a running VMM: what it was told about its memory.
fn machine_config(vmm: u32) -> Result<serde_json::Value> {
    let socket = common::vmm_api_socket(vmm).context("the VMM has no --api-sock")?;
    let out = common::direct_curl()
        .args(["-sS", "--max-time", "10", "--unix-socket"])
        .arg(&socket)
        .arg("http://localhost/machine-config")
        .output()
        .context("running curl")?;
    anyhow::ensure!(
        out.status.success(),
        "GET /machine-config: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).context("parsing /machine-config")
}

/// The guest memory mapping of a VMM (its largest one), from /proc/<pid>/smaps.
#[derive(Debug)]
struct GuestMapping {
    size_kib: u64,
    /// With a host page.
    rss_kib: u64,
    /// In 2 MiB pages.
    anon_huge_kib: u64,
    /// MADV_HUGEPAGE: the `hg` flag.
    advised: bool,
    /// The kernel's own answer to whether a fault in the mapping may take a huge page.
    eligible: bool,
}

fn guest_mapping(vmm: u32) -> Result<GuestMapping> {
    let smaps = std::fs::read_to_string(format!("/proc/{vmm}/smaps"))
        .with_context(|| format!("reading /proc/{vmm}/smaps"))?;
    let kib = |value: &str| -> Result<u64> {
        let number = value.split_whitespace().next().context("an empty field")?;
        Ok(number.parse()?)
    };
    let mut mappings = Vec::new();
    let mut current = GuestMapping {
        size_kib: 0,
        rss_kib: 0,
        anon_huge_kib: 0,
        advised: false,
        eligible: false,
    };
    for line in smaps.lines() {
        if let Some(value) = line.strip_prefix("Size:") {
            current.size_kib = kib(value)?;
        } else if let Some(value) = line.strip_prefix("Rss:") {
            current.rss_kib = kib(value)?;
        } else if let Some(value) = line.strip_prefix("AnonHugePages:") {
            current.anon_huge_kib = kib(value)?;
        } else if let Some(value) = line.strip_prefix("THPeligible:") {
            current.eligible = kib(value)? == 1;
        } else if let Some(flags) = line.strip_prefix("VmFlags:") {
            // The last line of each mapping's block.
            mappings.push(GuestMapping {
                advised: flags.split_whitespace().any(|flag| flag == "hg"),
                ..current
            });
        }
    }
    mappings
        .into_iter()
        .max_by_key(|mapping| mapping.size_kib)
        .context("the VMM has no mapping")
}

/// How many faults that may take a huge page the host has served with small ones since it booted,
/// because it had no free 2 MiB block. One fault stands for one 2 MiB of the faulting mapping.
fn huge_page_refusals() -> Result<u64> {
    let vmstat = std::fs::read_to_string("/proc/vmstat").context("reading /proc/vmstat")?;
    let count = vmstat
        .lines()
        .find_map(|line| line.strip_prefix("thp_fault_fallback "))
        .context("/proc/vmstat has no thp_fault_fallback")?;
    Ok(count.trim().parse()?)
}

/// Wait until the guest of `prepare` answers an exec.
async fn wait_for_guest(prepare: &mut tokio::process::Child, pid: u32) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        if let Some(status) = prepare.try_wait()? {
            anyhow::bail!("the prepare ended before its guest answered: {status}");
        }
        match common::exec_in_container(pid, &["true"]).await {
            Ok(_) => return Ok(()),
            Err(error) if Instant::now() > deadline => {
                return Err(error.context(format!("VM {pid} never answered an exec")))
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
}

async fn guest_sha256(pid: u32, path: &str) -> Result<String> {
    let out = common::exec_in_vm(pid, &["sha256sum", path]).await?;
    Ok(out.split_whitespace().next().context("no sum")?.to_string())
}

/// `snapshot create --no-probe`: the probe restores the snapshot and waits until it is healthy,
/// which a snapshot taken before the prepare's health check passes never is.
async fn snapshot_create(pid: u32, tag: &str) -> Result<()> {
    let output = tokio::process::Command::new(common::find_fcvm_binary()?)
        .args(["snapshot", "create", "--no-probe", "--tag", tag, "--pid"])
        .arg(pid.to_string())
        .kill_on_drop(true)
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "snapshot create {tag}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Start a clone straight from snapshot `tag` and wait until it is healthy.
async fn restore(tag: &str, name: &str) -> Result<(tokio::process::Child, u32)> {
    let (child, pid) =
        common::spawn_fcvm(&["snapshot", "run", "--snapshot", tag, "--name", name]).await?;
    common::poll_health_by_pid(pid, 180)
        .await
        .with_context(|| format!("a clone of {tag}"))?;
    Ok((child, pid))
}

async fn stop((mut child, pid): (tokio::process::Child, u32)) {
    common::kill_process(pid).await;
    let _ = child.wait().await;
}

/// A prepare's VM runs without dirty tracking, on memory advised for transparent huge pages.
/// Its snapshot keeps zero pages as holes, its clone runs on 4 KiB pages with dirty tracking,
/// and a diff snapshot of that clone holds both the prepare's memory and the clone's writes.
///
/// `snapshot create` works on the prepare's own VM too. The first is a full snapshot and the
/// prepare's own then a diff on it, which without a dirty log takes every resident page.
#[tokio::test]
async fn test_prepare_runs_untracked_on_huge_pages_and_its_snapshot_restores() -> Result<()> {
    let mode = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled")
        .context("reading the host's transparent huge page mode")?;
    anyhow::ensure!(
        !mode.contains("[never]"),
        "this test needs a host whose transparent huge pages are madvise or always: {mode}"
    );
    check(false, false).await?;
    check(true, false).await
}

/// `--prefault-memory`: the guest has all of its memory on the host although it wrote little of
/// it, and its snapshot and clones are those of any other prepare.
#[tokio::test]
async fn test_prepare_with_prefaulted_memory_restores() -> Result<()> {
    check(false, true).await
}

/// `snapshot_first`: take a snapshot of the prepare's VM before the prepare takes its own.
/// `prefault`: pass `--prefault-memory`.
async fn check(snapshot_first: bool, prefault: bool) -> Result<()> {
    let (name, clone_name, tag, _) = common::unique_names("prepare-mem");
    let (early_tag, diff_tag) = (format!("{tag}-early"), format!("{tag}-diff"));
    let mem = MEM_MIB.to_string();
    let refusals_before = huge_page_refusals()?;
    let prefault_flag: &[&str] = if prefault {
        &["--prefault-memory"]
    } else {
        &[]
    };
    // Prepare refuses to run under the SnapshotDisabled lane's FCVM_NO_SNAPSHOT.
    let (mut prepare, pid, log) = common::spawn_fcvm_snapshots_enabled_with_env_and_log_path(
        &[
            &["podman", "prepare"][..],
            prefault_flag,
            &[
                "--name",
                &name,
                "--tag",
                &tag,
                // A pre-start snapshot of an earlier `podman run` would be restored instead.
                "--force",
                "--mem",
                &mem,
                "--no-record-working-set",
                "--ready-timeout",
                "600",
                // 404 until the test makes the file, so the VM waits for the test.
                "--health-check",
                "http://localhost/ready",
                common::TEST_IMAGE,
            ],
        ]
        .concat(),
        &[],
    )
    .await?;
    wait_for_guest(&mut prepare, pid)
        .await
        .with_context(|| format!("log {}", log.display()))?;
    let vmm = common::firecracker_child_of(pid).context("the prepare has no VMM")?;
    let mapping = guest_mapping(vmm)?;
    println!("  prepare, before the test writes: {mapping:?}");
    assert_eq!(
        mapping.rss_kib == mapping.size_kib,
        prefault,
        "all of the guest's memory is on the host: {mapping:?}"
    );

    // Data that stays, and as much again that is freed: pages that are not zero, in memory only.
    let write = format!(
        "head -c {DATA_MIB}M /dev/urandom > /dev/shm/kept && \
         head -c {DATA_MIB}M /dev/urandom > /dev/shm/freed && rm /dev/shm/freed"
    );
    common::exec_in_vm(pid, &[&write]).await?;
    let kept = guest_sha256(pid, "/dev/shm/kept").await?;

    let config = machine_config(vmm)?;
    assert_eq!(
        (&config["track_dirty_pages"], &config["huge_pages"]),
        (&false.into(), &"Transparent".into()),
        "the prepare's VM: {config}"
    );
    let mapping = guest_mapping(vmm)?;
    let refusals = huge_page_refusals()? - refusals_before;
    println!("  prepare: {mapping:?}, the host refused {refusals} huge pages");
    assert!(mapping.advised && mapping.eligible, "{mapping:?}");
    // The guest wrote 512 MiB. Half of that is in huge pages, but for those the host had no free
    // 2 MiB block for, each of which it counted.
    let missing = (DATA_MIB * 1024).saturating_sub(mapping.anon_huge_kib) / 2048;
    assert!(
        refusals >= missing,
        "{missing} huge pages are missing and the host refused {refusals}: {mapping:?}"
    );

    if snapshot_first {
        snapshot_create(pid, &early_tag).await?;
        // Written after that snapshot, so only the prepare's own holds it.
        common::exec_in_vm(pid, &["cp /dev/shm/kept /dev/shm/copy"]).await?;
    }
    // The file makes the VM healthy, and the prepare then pauses it, perhaps before this exec has
    // its exit status, which ends the exec with an error. The prepare ends only for a healthy VM,
    // so its own end shows that the file was made.
    let made = common::exec_in_container(pid, &["touch /usr/share/nginx/html/ready"]).await;
    let status = tokio::time::timeout(Duration::from_secs(600), prepare.wait())
        .await
        .with_context(|| format!("the prepare did not end within 600 s, the exec: {made:?}"))??;
    assert!(status.success(), "{status}, log {}", log.display());

    let memory = fcvm::paths::snapshot_dir().join(&tag).join("memory.bin");
    assert_eq!(std::fs::metadata(&memory)?.len(), MEM_MIB << 20);
    let stored = common::stored_pages(&memory)?;
    let (data, zero) = (stored.zero + stored.other, stored.zero);
    println!("  memory.bin: {data} pages of data, {zero} of them zeros (snapshot first: {snapshot_first})");
    assert!(data * 4 > DATA_MIB * 1024, "{data} pages of data");
    if !snapshot_first {
        // A full snapshot leaves 64 KiB and more of zeros as a hole, in a huge page too.
        assert!(
            stored.longest_zero_run < 16,
            "of {data} pages of data: {stored:?}"
        );
    }

    let clone = restore(&tag, &clone_name).await?;
    assert_eq!(guest_sha256(clone.1, "/dev/shm/kept").await?, kept);
    if snapshot_first {
        assert_eq!(guest_sha256(clone.1, "/dev/shm/copy").await?, kept);
    }
    let clone_vmm = common::firecracker_child_of(clone.1).context("the clone has no VMM")?;
    let config = machine_config(clone_vmm)?;
    assert_eq!(
        (&config["track_dirty_pages"], &config["huge_pages"]),
        (&true.into(), &"None".into()),
        "the clone: {config}"
    );
    let mapping = guest_mapping(clone_vmm)?;
    assert!(!mapping.advised, "the clone's memory: {mapping:?}");

    // The clone changes a part of the prepare's data and writes some of its own.
    common::exec_in_vm(
        clone.1,
        &[
            "dd if=/dev/urandom of=/dev/shm/kept bs=1M seek=100 count=20 conv=notrunc status=none \
             && head -c 50M /dev/urandom > /dev/shm/own",
        ],
    )
    .await?;
    let changed = guest_sha256(clone.1, "/dev/shm/kept").await?;
    let own = guest_sha256(clone.1, "/dev/shm/own").await?;
    assert_ne!(changed, kept);
    snapshot_create(clone.1, &diff_tag).await?;
    stop(clone).await;

    let second = restore(&diff_tag, &format!("{clone_name}-2")).await?;
    assert_eq!(guest_sha256(second.1, "/dev/shm/kept").await?, changed);
    assert_eq!(guest_sha256(second.1, "/dev/shm/own").await?, own);
    stop(second).await;

    for tag in [&diff_tag, &tag, &early_tag] {
        if common::snapshot_exists(tag) {
            common::delete_snapshot(tag).await?;
        }
    }
    Ok(())
}
