//! `fcvm snapshot rehearse`: restore a startup snapshot once, take it again in place, and record
//! its write set.
//!
//! A startup snapshot is taken from a guest at its first Healthy. A snapshot of a guest that has
//! been through one restore starts faster and its VMs write fewer pages: 100 VMs of a Python
//! server at once were healthy after 351 ms in the median instead of 400 ms, on 24.1 MiB each
//! instead of 32.7 MiB, and a second rehearsal added nothing (365 against 354 ms). With a
//! recorded write set (`storage::write_set`) as well, it was 317 ms (2026-12-28, one x86 host
//! with 96 hardware threads, 512 MiB guests, medians of 3 to 4 rounds).
//!
//! 1. The rehearsal: a VM restored from the snapshot waits for Healthy, and its snapshot replaces
//!    the one it came from, as `podman prepare --force` replaces one. A failure before that leaves
//!    the old snapshot. VMs already running keep the memory file they mapped. A restore of this
//!    snapshot that starts while the new one is written waits for it on the generation lock.
//! 2. The recording: a File-backend clone of the new snapshot runs until its write set is
//!    recorded. Without it a set is recorded by the first clone to live
//!    [`crate::storage::write_set::RECORD_AFTER`], and until then each clone that claims the
//!    recording starts without one, so sandboxes that end sooner would never get a set.
//!
//! A rehearsed snapshot is its own diff parent ([`rehearsed`]), so nothing else marks it.

use anyhow::{bail, ensure, Context, Result};
use tracing::info;

use super::podman::{ExistingGeneration, PreparedRestore, PreparedTarget};
use crate::cli::{SnapshotRehearseArgs, SnapshotRunArgs};
use crate::storage::{SnapshotConfig, SnapshotKind, SnapshotManager};

/// Whether this generation was taken from a VM restored from the same name.
fn rehearsed(config: &SnapshotConfig) -> bool {
    config.parent_snapshot.as_deref() == Some(config.name.as_str())
}

/// Refuses a snapshot whose rehearsal would lose something it records, or whose restores have
/// nothing to gain from one.
fn refuse_unsuitable(config: &SnapshotConfig) -> Result<()> {
    let meta = &config.metadata;
    let content = config.content_key.as_deref().unwrap_or_default();
    let reasons = [
        (
            config.kind != SnapshotKind::Full || config.overlay_of.is_some(),
            "it has no memory image of its own",
        ),
        (
            !content.ends_with("-startup"),
            "it is not a startup snapshot of podman run, podman prepare or serve",
        ),
        (
            meta.hypervisor != crate::hypervisor::Backend::Firecracker
                || !meta.guest.runs_fc_agent(),
            "it is not of a Firecracker VM that runs fc-agent",
        ),
        // The rehearsal's VM publishes no port and mounts no directory, so its snapshot would
        // record none.
        (!meta.port_mappings.is_empty(), "it publishes ports"),
        (
            !meta.volumes.is_empty() || !meta.nfs_shares.is_empty(),
            "it mounts host directories, which the rehearsal's workload could write to",
        ),
        (meta.restore_hook.is_some(), "it records a restore hook"),
        (
            content.contains("-hostmetadata"),
            "its container may reach the host's metadata service",
        ),
        (
            meta.hugepages || meta.parked_gpus > 0,
            "its restores take no write set",
        ),
        (meta.balloon_mib.is_some(), "it has a balloon"),
        (meta.tty, "its container has a terminal"),
    ];
    match reasons.iter().find(|(unsuitable, _)| *unsuitable) {
        Some((_, why)) => bail!("snapshot '{}' cannot be rehearsed: {why}", config.name),
        None => Ok(()),
    }
}

/// The restore both steps make: the snapshot's own settings, no published port, no hook.
fn restore_args(args: &SnapshotRehearseArgs, config: &SnapshotConfig) -> SnapshotRunArgs {
    SnapshotRunArgs {
        pid: None,
        snapshot: Some(config.name.clone()),
        from: None,
        fetch_connections: 64,
        name: Some(format!("rehearse-{}", std::process::id())),
        rootless_stack: args.rootless_stack,
        host_loopback_ports: None,
        allow_host_metadata: false,
        exec: None,
        take_cached_disk: false,
        no_dirty_tracking: false,
        no_swap: false,
        confine: args.confine,
        vsock_dir: None,
        publish: vec![super::snapshot::PUBLISH_NONE.to_string()],
        publish_limit_per_source: None,
        map: vec![],
        ipv6_prefix: None,
        ipv6_address: None,
        host_ipv6: None,
        startup_snapshot_base_key: None,
        cpu: None,
        label: vec![],
        mem: None,
        balloon: None,
        firecracker_bin: None,
        firecracker_args: None,
        gpu: vec![],
        hugepages: None,
        non_blocking_output: false,
        on_restore: None,
        inherit_recorded_hook: false,
        write_set_probe: false,
        stop_after_write_set: false,
        memory_from: None,
        memory_base: None,
        prefault_map: false,
        record_disk_reads: None,
        guest_thp: config.metadata.guest_thp.clone(),
        health_check: None,
        prepare: None,
    }
}

/// Whether a restore of the installed generation would still record its write set.
fn lacks_write_set(config: &SnapshotConfig) -> Result<bool> {
    let dir = crate::paths::snapshot_dir().join(&config.name);
    let target = crate::storage::write_set::Target::at_restore(
        &dir,
        &config.memory_path,
        &dir.join("config.json"),
    )?;
    Ok(target.recorded().is_none() && !target.marked_unrecordable())
}

async fn load(name: &str) -> Result<SnapshotConfig> {
    let lock =
        super::common::acquire_snapshot_dir_lock(&crate::paths::snapshot_dir().join(name), false)
            .await?;
    let loaded = SnapshotManager::new(crate::paths::snapshot_dir())
        .load_snapshot_with_generation(name)
        .await
        .with_context(|| format!("loading snapshot '{name}'"));
    drop(lock);
    Ok(loaded?.0)
}

pub async fn cmd(args: SnapshotRehearseArgs) -> Result<()> {
    crate::storage::snapshot::validate_snapshot_name(&args.snapshot)?;
    let started = std::time::Instant::now();
    let mut config = load(&args.snapshot).await?;
    refuse_unsuitable(&config)?;
    if rehearsed(&config) {
        info!(snapshot = %config.name, "already taken again after a restore");
    } else {
        let target = PreparedTarget {
            name: config.name.clone(),
            content_key: config.content_key().to_string(),
            snapshot_type: config.snapshot_type,
            publish_installed: false,
            existing: ExistingGeneration::Replace,
            guest_thp: config.metadata.guest_thp.clone(),
            free_at_start: None,
        };
        let mut run = restore_args(&args, &config);
        run.prepare = Some(PreparedRestore {
            target,
            ready_timeout: std::time::Duration::from_secs(args.ready_timeout),
        });
        let attempt = super::snapshot::cmd_snapshot_run_attempt(run).await;
        attempt
            .result
            .with_context(|| format!("rehearsing snapshot '{}'", config.name))?;
        // Holds the new generation's lock, which the recording's restore takes shared too.
        drop(attempt.prepared);
        config = load(&args.snapshot).await?;
        ensure!(
            rehearsed(&config),
            "snapshot '{}' was replaced by another process while it was rehearsed",
            config.name
        );
        info!(
            snapshot = %config.name,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "took the snapshot again after a restore"
        );
    }
    if !lacks_write_set(&config)? {
        info!(snapshot = %config.name, "its write set was recorded before");
        return Ok(());
    }
    let mut run = restore_args(&args, &config);
    run.stop_after_write_set = true;
    let recording = super::snapshot::cmd_snapshot_run_attempt(run);
    tokio::pin!(recording);
    let attempt = tokio::select! {
        attempt = &mut recording => attempt,
        _ = tokio::time::sleep(std::time::Duration::from_secs(args.ready_timeout)) => {
            // Its own teardown, not a dropped future.
            super::common::request_process_shutdown();
            let _ = recording.await;
            bail!("the VM that records the write set was not done after {} s", args.ready_timeout);
        }
    };
    attempt
        .result
        .context("recording the snapshot's write set")?;
    info!(
        snapshot = %config.name,
        recorded = !lacks_write_set(&config)?,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "rehearsed the snapshot"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn startup_snapshot() -> SnapshotConfig {
        let mut vm = crate::state::VmState::new("vm-example".into(), "example".into(), 2, 512);
        vm.config.source_vsock_socket_path = Some("/run/example/vsock.sock".into());
        let mut config = crate::commands::common::build_snapshot_config(
            &vm,
            "snap",
            crate::storage::SnapshotType::System,
            std::path::Path::new("/snapshots/snap"),
            Vec::new(),
            Vec::new(),
            None,
        )
        .unwrap();
        config.name = "0123456789ab-startup".to_string();
        config.content_key = Some(config.name.clone());
        config
    }

    #[test]
    fn a_snapshot_is_rehearsed_once_it_is_its_own_parent() {
        let mut config = startup_snapshot();
        config.parent_snapshot = Some("0123456789ab".to_string());
        assert!(!rehearsed(&config));
        config.parent_snapshot = Some(config.name.clone());
        assert!(rehearsed(&config));
    }

    /// Everything the rehearsal's own VM leaves out, so that its snapshot would lose it, is
    /// refused, and a plain startup snapshot is not.
    #[test]
    fn a_rehearsal_refuses_what_its_snapshot_would_lose() {
        refuse_unsuitable(&startup_snapshot()).unwrap();
        type Change = fn(&mut SnapshotConfig);
        let changes: [(Change, &str); 8] = [
            (|c| c.kind = SnapshotKind::DiskOnly, "no memory image"),
            (|c| c.content_key = None, "not a startup snapshot"),
            (
                |c| c.content_key = Some("0123456789ab-hostmetadata-startup".into()),
                "metadata service",
            ),
            (
                |c| {
                    c.metadata.port_mappings =
                        vec![crate::network::PortMapping::parse("8080:80").unwrap()]
                },
                "publishes ports",
            ),
            (
                |c| c.metadata.restore_hook = Some("true".into()),
                "restore hook",
            ),
            (|c| c.metadata.hugepages = true, "write set"),
            (|c| c.metadata.balloon_mib = Some(64), "balloon"),
            (|c| c.metadata.tty = true, "terminal"),
        ];
        for (change, why) in changes {
            let mut config = startup_snapshot();
            change(&mut config);
            let error = refuse_unsuitable(&config).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
    }
}
