use anyhow::{Context, Result};
use tokio::time::{sleep, Duration};

use crate::{
    bootplan, container, exec, lock_test, mmds, mounts, network, output, proxy, restore_nudge,
    system, thp,
};

/// Deadline for a warm start's restore-readiness publication. Generous: the
/// watcher's own work (exec rebind, egress reconnect) is sub-second, so this
/// only has to exceed a slow host's restore, and its job is to convert an
/// indefinite stall into a diagnosable failure.
const WARM_START_READINESS_TIMEOUT: Duration = Duration::from_secs(120);

/// Start the exec server and wait, up to 5 s, for it to listen.
async fn start_exec_server(
    rebind: &std::sync::Arc<tokio::sync::Notify>,
    rebind_needed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    rebind_done: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    rebind_done_notify: &std::sync::Arc<tokio::sync::Notify>,
) {
    let (exec_ready_tx, exec_ready_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(exec::run_server(
        exec_ready_tx,
        rebind.clone(),
        rebind_needed.clone(),
        rebind_done.clone(),
        rebind_done_notify.clone(),
    ));
    match tokio::time::timeout(Duration::from_secs(5), exec_ready_rx).await {
        Ok(Ok(())) => eprintln!("[fc-agent] exec server is ready"),
        Ok(Err(_)) => eprintln!("[fc-agent] WARNING: exec server ready signal dropped"),
        Err(_) => eprintln!("[fc-agent] WARNING: exec server did not become ready within 5s"),
    }
}

/// Main agent logic — fetches plan, runs container, triggers shutdown.
pub async fn run() -> Result<()> {
    // Route fd 1/2 through the wedge-proof console pipe (writer thread →
    // /dev/console). Bypasses journald, so the console output path does not
    // depend on it, and guarantees a dead console can only LOSE log lines, never
    // block a thread on a full tty buffer. See fc-agent/src/console.rs.
    crate::console::init();

    // What iptables writes for the snapshot gate, learned off the boot path so
    // a restore can verify the gate and gate UDP without starting a process.
    crate::snapshot_network::learn_gate_template_in_background();

    // Periodic guest vitals. A plain OS thread, not a tokio task: a wedged
    // procfs read must not be able to starve the runtime that serves execs.
    // The `[fcvm-vitals]` prefix routes these to the per-VM debug file and NOT
    // the job log (src/firecracker/vm.rs classifies console lines), which is
    // what lets this run for every VM without flooding a runner.
    //
    // Every 10s the compact line. Every second, while the guest is piled up,
    // the line that names the threads (`vitals::Pileup`): the first of a
    // pile-up on the console, the rest to the host on the output connection,
    // or to the console at the pace the console carries them
    // (`vitals::PileupOut`). The thread has its own name so that it does not
    // count itself as `fc-agent`.
    let sampler = std::thread::Builder::new()
        .name("fcvm-vitals".to_string())
        .spawn(|| {
            let start = std::time::Instant::now();
            let mut pileup = crate::vitals::Pileup::default();
            let mut out = crate::vitals::PileupOut::default();
            let mut sinks = crate::vitals::AgentSinks { start };
            let (mut tick, mut previous) = (0u64, None);
            loop {
                if crate::vitals::sample_due(previous, tick) {
                    eprintln!("[fcvm-vitals] {}", crate::vitals::sample_line());
                }
                out.settle(&mut sinks);
                if let Some(line) = pileup.tick(tick) {
                    let text = format!("[fcvm-vitals] pileup {}", line.text);
                    out.route(line.first, &text, &mut sinks);
                }
                // To the next deadline still ahead, so a slow scan neither
                // stretches the cadence nor is followed by a burst of scans.
                previous = Some(tick);
                tick = crate::vitals::next_tick(tick, start.elapsed());
                let next = start + std::time::Duration::from_secs(tick);
                std::thread::sleep(next.saturating_duration_since(std::time::Instant::now()));
            }
        });
    if let Err(error) = sampler {
        eprintln!("[fc-agent] guest vitals sampler did not start: {error}");
    }

    eprintln!("[fc-agent] run_agent starting");

    system::raise_resource_limits();
    system::raise_cgroup_pids_limit();
    system::create_kvm_device();
    // The exec commands of an agent that died: their sessions' connections closed with it
    // and the host took them for ended, but nothing killed them (#2305). Before any exec
    // opens, so every record is the dead agent's.
    crate::exec_record::end_recorded_sessions(std::path::Path::new(crate::exec_record::DIR));
    // An agent that systemd started after the one that launched this boot's container died
    // (#2158) takes that container over. It does not repeat the boot: the resolvers and the
    // IPv6 address of the boot command line are the source's in a restored clone, whose
    // restore replaced them (#2139).
    let launched = container::LaunchRecord::load(std::path::Path::new(container::LAUNCH_RECORD));
    if launched.is_none() {
        // A restored clone whose agent died before it launched the container: the boot
        // cannot be repeated in it (`container::RESTORED_MARK`). The VM ends now rather than
        // waiting for a boot plan nobody serves.
        anyhow::ensure!(
            !container::restored(std::path::Path::new(container::RESTORED_MARK)),
            "the agent that died had not launched the container of this restored clone, and \
             a restored clone cannot repeat the boot"
        );
        network::configure_dns_from_cmdline();
        network::configure_ipv6_from_cmdline();
    }

    // Exec server rebind signal — shared by restore-epoch watcher.
    // After vsock transport reset, the listener's AsyncFd epoll becomes stale.
    // We use BOTH Notify (to wake the select loop) and AtomicBool (to persist the signal).
    // tokio::select! can lose Notify permits when accept() and notified() are both Ready
    // simultaneously — the AtomicBool flag catches this race.
    let exec_rebind = std::sync::Arc::new(tokio::sync::Notify::new());
    let exec_rebind_needed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    // Exec rebind confirmation — exec server signals after re_register() completes.
    // handle_clone_restore waits on this before reconnecting output, ensuring exec is
    // ready before the host starts health-checking via exec.
    let exec_rebind_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let exec_rebind_done_notify = std::sync::Arc::new(tokio::sync::Notify::new());

    // An fc-agent that starts while a snapshot's boundary is owed: the agent before it died
    // between a prepare and its resume, and systemd started this one. The gate the prepare
    // closed is still closed, and behind its egress half the boot plan below cannot be
    // fetched over MMDS, so without this the source stayed gated for good. The host's
    // resume one-shot is what opens the gate (only the host knows this guest is a source
    // and not a clone that has not been told of its restore yet), it arrives over exec,
    // and the host runs it again until it lands. So exec opens now, for that command
    // alone (`exec::serve_only_the_boundary_resume`), and for every command at its usual
    // place below.
    let exec_opened_for_an_owed_boundary = crate::snapshot_network::source_boundary_is_owed();
    if exec_opened_for_an_owed_boundary {
        eprintln!(
            "[fc-agent] WARNING: a snapshot's boundary is owed its resume and the agent that \
             served it is gone; serving the host's resume before the boot plan"
        );
        crate::snapshot_network::note_the_agent_restarted_in_a_boundary().await;
        exec::serve_only_the_boundary_resume();
        start_exec_server(
            &exec_rebind,
            &exec_rebind_needed,
            &exec_rebind_done,
            &exec_rebind_done_notify,
        )
        .await;
    }

    // Select the boot-plan transport (MMDS for Firecracker, vsock for VMMs without a
    // metadata service like Cloud Hypervisor) from the kernel command line.
    let transport = bootplan::detect_transport();

    if let Some(record) = launched {
        return take_over(
            record,
            exec_opened_for_an_owed_boundary,
            &exec_rebind,
            &exec_rebind_needed,
            &exec_rebind_done,
            &exec_rebind_done_notify,
        )
        .await;
    }

    // Fetch the container plan with retry. A failure is printed in full once and then
    // counted (`bootplan::RetryLog`): every byte of it is a console byte.
    let fetch_started = std::time::Instant::now();
    let mut retries = bootplan::RetryLog::default();
    let mut plan = loop {
        match bootplan::fetch_plan(transport, retries.verbose()).await {
            Ok(p) => {
                eprintln!("[fc-agent] received container plan successfully");
                break p;
            }
            Err(e) => {
                for line in retries.failed(&format!("{e:#}"), fetch_started.elapsed()) {
                    eprintln!("{line}");
                }
                sleep(Duration::from_millis(500)).await;
            }
        }
    };

    system::save_proxy_settings(&plan);

    // Before the container and its services start: every connection's MSS follows
    // from the MTU eth0 has when it opens.
    if let Some(mtu) = plan.guest_mtu {
        network::apply_guest_mtu(mtu);
    }

    // Before the first connection, so that none meets a full table.
    network::widen_connection_table();
    network::spread_receive_work();

    // The kernel's own mode first, so a later restore can ask for it back.
    thp::record_boot_default();
    if let Some(mode) = plan.transparent_hugepage.as_deref() {
        if let Err(error) = thp::apply(mode) {
            eprintln!("[fc-agent] FATAL: {error:#}; the container will not start");
            system::shutdown_vm(1).await;
        }
    }

    // For each eligible published TCP port, make a loopback-only guest service
    // reachable. The caller cannot tell which address the service will bind —
    // Chromium accepts --remote-debugging-address=0.0.0.0 and binds 127.0.0.1
    // anyway. Installed once, here, before the container starts; setup fails
    // closed and the reserved egress-proxy port is excluded.
    // Before anything can accept a connection: make the host's health-check
    // address resolve to the bridge, not to whichever ARP reply arrives first.
    network::pin_namespace_neighbour().await;

    network::publish_to_loopback(&plan.published_guest_ports);
    network::publish_as_loopback_client(&plan.loopback_client_guest_ports);

    if !plan.forward_localhost.is_empty() {
        network::setup_localhost_forwarding(&plan.forward_localhost);
    }

    let egress_gen_rx = start_egress_proxy(
        plan.egress_proxy,
        proxy::GatewayAtStart::Route {
            to: proxy::GatewayRoute::of(plan.gateway_through_egress_proxy, plan.guest_tcp_direct),
        },
    )
    .await?;

    if let Err(e) = bootplan::sync_clock_from_host().await {
        eprintln!("{}", crate::console::warning("clock sync failed", &e));
        eprintln!("[fc-agent] continuing anyway (will rely on chronyd)");
    }

    let (output, vsock_reset) = start_output(plan.tty)?;

    // Pending until the cache handshake proves this is a cold start or the
    // restore watcher completes every restore phase. The state owns the only
    // explicit output reconnect edge of a restore, so a failed restore cannot race an
    // independent WarmStart reconnect below. (The reconnect listener above serves a
    // resumed snapshot source, which restores nothing.)
    let restore_status = crate::restore::RestoreStatus::new(output.clone());

    // Shared flag: set by restore-epoch watcher, checked by notify_cache_ready_and_wait.
    // Breaks the 30s poll loop when POLLHUP is not delivered after snapshot restore.
    let restore_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    // The NFS shares the boot mounts, with their mount IDs, for the restore to remount.
    let nfs_mounts = mounts::NfsMountRecords::default();

    spawn_restore_watcher(
        transport,
        crate::restore::RestoreSignals {
            restore_status: restore_status.clone(),
            restore_flag: restore_flag.clone(),
            exec_rebind: exec_rebind.clone(),
            exec_rebind_needed: exec_rebind_needed.clone(),
            exec_rebind_done: exec_rebind_done.clone(),
            exec_rebind_done_notify: exec_rebind_done_notify.clone(),
            egress_gen_rx: egress_gen_rx.clone(),
            vsock_reset,
            restore_nudge: restore_nudge(transport),
            nfs_mounts: nfs_mounts.clone(),
        },
    );

    // Name the overlay driver in storage.conf before any podman process runs.
    // Podman records the driver in its database the first time it runs, and
    // mount_overlay_image() later rewrites storage.conf with the same driver, so a
    // podman command exec'd before that rewrite still matches it.
    container::write_early_storage_conf();

    // Mount filesystems. Mount failures are fatal: the container would otherwise
    // start with a plain empty directory bind-mounted where the volume should be,
    // write into the ephemeral rootfs, and the VM would still report healthy.
    // Propagating the error makes main() report container exit 1 and shut down.
    //
    // Every mount fc-agent makes before the container starts goes into this record: a
    // FUSE volume once its mount is ready, after every volume of its level has started,
    // and every other mount right after it is made. The record is checked after the
    // last one.
    let mut mount_record = mounts::MountRecord::default();
    let mounted_fuse_paths = if !plan.volumes.is_empty() {
        eprintln!("[fc-agent] mounting {} FUSE volume(s)", plan.volumes.len());
        let paths = mounts::mount_fuse_volumes(&plan.volumes, &mut mount_record)
            .context("mounting FUSE volumes")?;
        eprintln!("[fc-agent] FUSE volumes mounted successfully");
        paths
    } else {
        Vec::new()
    };
    let has_shared_volume = mounted_fuse_paths.iter().any(|p| p == "/mnt/shared");

    // Start chronyd for ongoing NTP time sync, OFF the boot critical path.
    // Nothing below depends on the daemon being up, and the setup costs a
    // process spawn plus a command-socket round trip — awaiting it inline made
    // every cold boot wait for chrony before it could mount disks and launch
    // the container. The task logs its own outcome, including the loud failure.
    //
    // The handle is KEPT, not dropped. Fire-and-forget is exactly what AGENTS.md
    // forbids ("DON'T: Use fire-and-forget without lifecycle management"), and the
    // hazard here is concrete: this task writes /etc/chrony.conf, signals an old
    // daemon and waits on a command socket. Dropping the handle means shutdown can
    // tear the VM down mid-sequence, leaving a half-written config for the next
    // boot to read. Awaited (bounded) at shutdown below.
    let chronyd_task = tokio::spawn(start_chronyd(plan.ntp_servers.clone()));

    // The NVIDIA driver image mounts with the extra disks, read-only, at a
    // path of its own. It is not in plan.extra_disks, so the container does
    // not get it as a volume; CDI gives the container the files it needs.
    let mut boot_disks = plan.extra_disks.clone();
    if let Some(driver) = &plan.gpu_driver {
        boot_disks.push(crate::types::ExtraDiskMount {
            device: driver.device.clone(),
            mount_path: crate::gpu::DRIVER_ROOT.to_string(),
            read_only: true,
        });
    }
    let mounted_disk_paths = if !boot_disks.is_empty() {
        eprintln!("[fc-agent] mounting {} extra disk(s)", boot_disks.len());
        let paths = mounts::mount_extra_disks(&boot_disks, &mut mount_record)
            .context("mounting extra disks")?;
        eprintln!("[fc-agent] extra disks mounted successfully");
        paths
    } else {
        Vec::new()
    };

    // Load the NVIDIA driver now, before the pre-start snapshot, so a restore
    // that attaches a GPU only probes it. Not fatal: the attach loads what is
    // not loaded and fails closed there.
    if plan.gpu_driver.is_some() {
        let started = std::time::Instant::now();
        match crate::gpu::preload(std::path::Path::new(crate::gpu::DRIVER_ROOT)).await {
            Ok(()) => eprintln!(
                "[fc-agent] gpu: NVIDIA driver loaded at boot in {:.0} ms",
                started.elapsed().as_secs_f64() * 1000.0
            ),
            Err(error) => eprintln!(
                "[fc-agent] WARNING: gpu: the NVIDIA driver did not load at boot ({error:#}); \
                 a restore that attaches a GPU loads it then"
            ),
        }
    }

    // pmem mounts are guest kernel state carried in the snapshot, as extra disks
    // are, so a restore does not mount them again.
    let mounted_pmem_paths = if !plan.pmem_mounts.is_empty() {
        eprintln!(
            "[fc-agent] mounting {} pmem device(s)",
            plan.pmem_mounts.len()
        );
        let paths = mounts::mount_pmem_devices(&plan.pmem_mounts, &mut mount_record)
            .context("mounting pmem devices")?;
        eprintln!("[fc-agent] pmem devices mounted with DAX");
        paths
    } else {
        Vec::new()
    };

    if !plan.nfs_mounts.is_empty() {
        eprintln!("[fc-agent] mounting {} NFS share(s)", plan.nfs_mounts.len());
        mounts::mount_nfs_shares(&plan.nfs_mounts, Some(&mut mount_record))
            .context("mounting NFS shares")?;
        eprintln!("[fc-agent] NFS shares mounted successfully");
    }
    *nfs_mounts.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(mounts::record_nfs_mounts(&plan.nfs_mounts).context("recording the NFS mounts")?);

    // Start lock test watcher if shared volume exists
    if has_shared_volume {
        let clone_id = system::get_clone_id().await;
        eprintln!(
            "[fc-agent] starting lock test watcher (clone_id={})",
            clone_id
        );
        tokio::spawn(async move {
            lock_test::watch_for_lock_test(clone_id).await;
        });
    }

    // Disk-only clone detection: a reflink of an already-provisioned rootfs carries
    // the provisioned marker. When present, this boot must preserve the captured
    // storage + container (skip the wipe, skip re-import, re-mount the loopback,
    // start the existing container) and only regenerate per-machine identity.
    let provisioned = container::is_provisioned();
    if provisioned {
        eprintln!("[fc-agent] provisioned marker present — disk-only clone cold boot");
    }

    // Set up btrfs storage if kernel supports it (avoids overlay idmap issues).
    // Skip for overlay mode — it manages its own storage.
    // For btrfs/archive/pull: creates loopback btrfs if kernel supports it.
    // For a clone, setup_btrfs_storage_if_available mounts the existing loopback
    // instead of reformatting it (guarded by the provisioned marker).
    match plan.image_mode.as_deref() {
        Some("overlay") => {
            // The image store is its own device; the root still holds the container's
            // writable layer, so a btrfs root is grown to its disk.
            container::grow_btrfs_root();
            eprintln!("[fc-agent] skipping btrfs loopback setup (image_mode=overlay)");
        }
        _ => {
            // Btrfs, archive, and pull modes all use btrfs loopback on rootfs.
            // The btrfs kernel module must be available (CONFIG_BTRFS_FS=y in btrfs profile).
            container::setup_btrfs_storage_if_available(&mut mount_record)
                .context("setting up container storage")?;
        }
    }

    // If --user is specified with a non-root UID, create the VM user BEFORE image import
    // so podman load runs as the target user (rootless podman has separate storage).
    // uid 0 is root — no user mapping needed, podman runs as root directly.
    let user_info = if let Some(ref user_spec) = plan.user {
        let uid: u32 = user_spec
            .split(':')
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if uid == 0 {
            eprintln!("[fc-agent] --user 0 (root), skipping user mapping");
            None
        } else {
            // Username comes from USER env var, which the host resolves from /etc/passwd
            // for the given UID (matching podman --userns=keep-id behavior).
            let desired_name = plan
                .env
                .get("USER")
                .map(|s| s.as_str())
                .unwrap_or("fcvm-user");
            let subuid_range = plan
                .subuid_start
                .zip(plan.subuid_count)
                .or_else(|| plan.subuid_start.map(|s| (s, 65536)));
            let subgid_range = plan
                .subgid_start
                .zip(plan.subgid_count)
                .or_else(|| plan.subgid_start.map(|s| (s, 65536)));
            let (username, _uid, runtime_dir) = container::create_vm_user(
                user_spec,
                desired_name,
                subuid_range,
                subgid_range,
                provisioned,
            );
            let gid: u32 = user_spec
                .split(':')
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(100);
            let (sub_start, sub_count) = container::resolve_subuid_range(subuid_range);
            let (sub_gid_start, sub_gid_count) =
                container::resolve_subgid_range(subgid_range, subuid_range);
            let store_user = container::StoreUser {
                uid,
                gid,
                sub_start,
                sub_count,
                sub_gid_start,
                sub_gid_count,
            };
            Some((username, runtime_dir, store_user))
        }
    } else {
        None
    };

    // Build the command prefix for running commands as the target user
    let cmd_prefix: Vec<String> = match &user_info {
        Some((username, runtime_dir, _)) => container::run_as_user_prefix(username, runtime_dir),
        None => vec![],
    };

    // Store prefix globally so exec server and health checks can use it
    container::set_podman_cmd_prefix(cmd_prefix.clone());

    // Open exec only now, with the rebind signal for vsock transport reset
    // recovery. A host exec (a user's, or the health monitor's `podman inspect`
    // for an image with a HEALTHCHECK) can arrive as soon as the server accepts
    // connections, so no podman command can start before storage setup, the
    // container user and the command prefix are done. Overlay
    // image mode rewrites storage.conf after this point, in mount_overlay_image(),
    // with the driver write_early_storage_conf() already named. The host's exec
    // client retries until the server listens.
    if exec_opened_for_an_owed_boundary {
        // Already listening, for the boundary's resume alone until here.
        exec::serve_everything();
    } else {
        start_exec_server(
            &exec_rebind,
            &exec_rebind_needed,
            &exec_rebind_done,
            &exec_rebind_done_notify,
        )
        .await;
    }

    // Prepare image based on delivery mode. A clone already has the image in
    // captured storage; re-importing is wasteful (and the host no longer ships
    // an image device), so skip straight to the launch using the recorded name.
    // Exception: overlay mode serves the image from a read-only additionalImageStore
    // device whose MOUNT doesn't survive a reboot — re-mount it (no re-import).
    let image_ref = if provisioned {
        if let (Some("overlay"), Some(device)) = (plan.image_mode.as_deref(), &plan.image_device) {
            eprintln!("[fc-agent] re-mounting overlay image store (provisioned re-boot)");
            let username = user_info.as_ref().map(|(name, _, _)| name.as_str());
            let store_user = user_info.as_ref().map(|(_, _, store_user)| *store_user);
            container::mount_overlay_image(
                device,
                &plan.image,
                username,
                store_user,
                &mut mount_record,
            )?
        } else {
            eprintln!("[fc-agent] skipping image import (clone — image already in storage)");
            plan.image.clone()
        }
    } else {
        let image_ref = match (plan.image_mode.as_deref(), &plan.image_device) {
            (Some("overlay"), Some(device)) => {
                let username = user_info.as_ref().map(|(name, _, _)| name.as_str());
                let store_user = user_info.as_ref().map(|(_, _, store_user)| *store_user);
                container::mount_overlay_image(
                    device,
                    &plan.image,
                    username,
                    store_user,
                    &mut mount_record,
                )?
            }
            (Some("btrfs"), Some(device)) => {
                // Btrfs loopback was created in Phase 1 (setup_btrfs_storage_if_available).
                // Load the Docker archive from the block device into btrfs storage.
                container::import_image(device, &plan.image, &output, &cmd_prefix).await?
            }
            (Some("archive"), Some(device)) => {
                container::import_image(device, &plan.image, &output, &cmd_prefix).await?
            }
            (None, None) => {
                // Remote image — pull from registry
                container::pull_image(&plan).await?
            }
            (Some(mode), _) => {
                anyhow::bail!("unknown image_mode: {}", mode);
            }
            (None, Some(_)) => {
                anyhow::bail!("image_device set but image_mode is missing");
            }
        };
        // Storage + image are now in place; mark the disk provisioned so a
        // disk-only snapshot of this VM cold-boots clones without redoing it.
        // The marker deliberately does NOT assert the container exists — a capture
        // taken before `podman run` creates it is still valid (the clone's
        // existing_container_id probe falls back to a fresh `podman run` from the
        // preserved image, which is the correct degradation).
        container::write_provisioned_marker();
        image_ref
    };

    // fc-agent mounts nothing more before the container starts. A mount can cover one
    // made before it through a symlink in the guest, such as Ubuntu's /var/run -> /run,
    // which the host's check of the guest paths compares as text and cannot see: a pmem
    // device over an extra disk, or an NFS share over a pmem device. Checked before the
    // cache-ready handshake so no snapshot captures a covered mount. A restored clone
    // remounts its NFS shares after this check by design: the restore reproduces the
    // mounts this check passed. The check consumes the record, closing the descriptors
    // that hold its mounts, so the plain umount of the extra disks at shutdown works.
    mount_record
        .check_none_covered()
        .context("checking that no mount fc-agent made covers an earlier one")?;

    // Notify host for cache snapshot. notify_cache_ready_and_wait logs the
    // digest itself, then quiesces the console BEFORE the notification so the
    // host's pre-start snapshot pause can never capture the UART mid-transmit.
    // If the console cannot be proven quiet it returns Failed WITHOUT sending
    // cache-ready — the host never pauses us and the VM continues cold.
    let mut restored = false;
    // The image's HEALTHCHECK, which the agent runs. None until the inspect says.
    let mut image_healthcheck = None;
    // The image's environment, for the restore hook's process. Unknown when
    // the inspect fails.
    let mut exec_session = container::ExecSession::of(&plan, None);
    match container::get_image_facts(&image_ref, &cmd_prefix).await {
        Ok(facts) => {
            image_healthcheck = Some(facts.healthcheck.clone());
            exec_session = container::ExecSession::of(&plan, Some(&facts));
            let cache_result = container::notify_cache_ready_and_wait(&facts.digest, &restore_flag);
            match cache_result {
                container::CacheResult::ColdStart => {
                    eprintln!("[fc-agent] cache ready: cold start (cache-ack received)");
                    // A cold verdict can still arrive after a snapshot boundary
                    // severed our established vsock connections (the VMM queues
                    // a transport reset at snapshot SAVE, processed when the
                    // resumed source runs again). The output writer detects its
                    // dead connection natively and reconnects; requesting the
                    // reconnect here is harmless when no boundary was crossed
                    // (it just cycles the connection). No egress wait needed.
                    restore_status
                        .succeed()
                        .context("publishing cold-start output readiness")?;
                }
                container::CacheResult::WarmStart => {
                    eprintln!("[fc-agent] cache ready: warm start (snapshot restore detected)");
                    restored = true;
                    // The watcher publishes Succeeded only after exec and egress are
                    // ready, and requests output reconnect before waking this wait.
                    // Failed is terminal and propagates to main(), which shuts the clone
                    // down without ever publishing host-visible readiness.
                    //
                    // Bounded: the watcher publishes NEITHER verdict if it never
                    // observes a restore epoch (e.g. every MMDS fetch fails, which
                    // mmds.rs logs and retries forever). Without a deadline this
                    // await never returns, so the guest neither starts the container
                    // nor reports a failure — the host just sees silence until its
                    // own health timeout. Fail closed inside the guest instead, so
                    // the reason reaches the serial console.
                    tokio::time::timeout(
                        WARM_START_READINESS_TIMEOUT,
                        restore_status.wait_for_output_readiness(),
                    )
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "warm-start restore readiness was not published within {:?}: \
                             the restore watcher never observed a restore epoch",
                            WARM_START_READINESS_TIMEOUT
                        )
                    })
                    .context("waiting for warm-start restore readiness")??;
                }
                container::CacheResult::Doomed => {
                    // The host answered "cache-doomed": this VM produced the
                    // pre-start snapshot and is being replaced by a restore of
                    // it. Launching the container here would race the
                    // replacement clone's startup against shared volumes and
                    // double-run container startup. Park; the host tears this
                    // VMM down momentarily (and the health deadline reaps us
                    // if it somehow does not).
                    eprintln!("[fc-agent] cache ready: doomed (VM being replaced); parking");
                    std::future::pending::<()>().await;
                    unreachable!("std::future::pending never resolves");
                }
                container::CacheResult::Failed => {
                    eprintln!("[fc-agent] WARNING: cache-ready handshake failed, continuing");
                }
            }
        }
        Err(e) => {
            eprintln!(
                "{}",
                crate::console::warning("failed to inspect the image", &e)
            );
        }
    }
    crate::gpu::check_gpu_restore(plan.await_gpu_restore, restored)?;

    // VM-level setup: hostname and sysctl (runs as root before container starts).
    // When using --user, the container runs as non-root and can't do these.
    // With --network=host, the container shares the VM's hostname.
    if let Some(hostname) = plan.env.get("WWW_HOSTNAME") {
        if !hostname.is_empty() {
            let _ = std::process::Command::new("hostname")
                .arg(hostname)
                .output();
            eprintln!("[fc-agent] set hostname to {}", hostname);
        }
    }
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    for sysctl in guest_sysctls(&cmdline) {
        let _ = std::process::Command::new("sysctl")
            .args(["-w", sysctl])
            .output();
    }

    // Add host identity IPv6 to loopback and eth0 (requires root, can't do from
    // rootless container). Pass the address via HOST_IPV6 env var in the Plan.
    //
    // In routed mode, only add to lo — adding to eth0 causes the kernel to use it
    // as source address for outbound IPv6, but the bridge can't deliver replies
    // because NDP for the fbwhoami address isn't configured on the namespace side.
    //
    // A restore that ran before this point (a snapshot taken before the container
    // launched) has set the restoring host's address, which wins over the plan's,
    // and one that runs beside it waits (`network::add_boot_host_identity`). Routed
    // mode (a /128 guest_ipv6 in the boot param) holds it on lo only, the other
    // modes on lo and eth0 (`network::host_identity_devices`).
    if let Some(ipv6) = plan.env.get("HOST_IPV6").filter(|ipv6| !ipv6.is_empty()) {
        crate::network::add_boot_host_identity(ipv6);
    }

    // The container is given the identity the guest holds, which a restore of a
    // snapshot taken before the launch moved to the restoring host's.
    crate::network::reconcile_host_ipv6_env(&mut plan.env);

    // A clone shares its source's machine-id / SSH host keys via the reflinked
    // disk. Regenerate them so concurrent clones have distinct identities.
    if provisioned {
        container::regenerate_identity();
    }

    // Test-only hold before the launch, where a restored clone of a snapshot taken before
    // the launch has no launch record yet (#2305).
    failpoint::hit_async("launch.pre_container_start").await;

    // Nothing of the workload starts in the middle of a snapshot boundary.
    crate::snapshot_network::hold_the_container_start_through_a_boundary().await;

    // A check that was not read would leave the container unchecked and reported
    // healthy, so an inspect that failed above is tried again and must answer.
    let image_healthcheck = match image_healthcheck {
        Some(healthcheck) => healthcheck,
        None => {
            container::get_image_facts(&image_ref, &cmd_prefix)
                .await
                .context("reading the image's HEALTHCHECK")?
                .healthcheck
        }
    };

    eprintln!("[fc-agent] launching container: {}", image_ref);
    system::wait_for_cgroup_controllers().await;

    // Build podman args (pass user info if available for rootless setup).
    // On a clone the container already exists — start it (preserving its
    // captured writable layer) instead of `podman run`-ing a fresh one.
    let user_ref = user_info
        .as_ref()
        .map(|(username, runtime_dir, _)| (username.as_str(), runtime_dir.as_str()));
    // Taken before the args: an attach still loading the driver finishes first, and
    // from here a GPU attached by a later restore cannot reach this container.
    let gpu_devices = crate::gpu::launch_devices().await;
    container::begin_container_launch(container::ContainerRuntime {
        session: exec_session,
        ..container::ContainerRuntime::new(
            user_ref.map(|(_, runtime_dir)| runtime_dir),
            container::podman_user_ids(plan.user.as_deref()),
        )
    });
    let captured = if provisioned {
        container::existing_container_id(&cmd_prefix)
    } else {
        None
    };
    let podman_args = if let Some(id) = captured {
        eprintln!("[fc-agent] starting captured fcvm-container (clone cold boot)");
        // `podman run` leaves the id in the id file; `podman start` writes none.
        container::record_captured_container(id);
        container::build_start_args(&plan, user_ref)
    } else {
        container::build_podman_args(&plan, &image_ref, user_ref, &gpu_devices)
    };

    // Bound before podman starts, so its READY=1 always has somewhere to go.
    let start_notify =
        container::StartNotify::bind(container::podman_user_ids(plan.user.as_deref()))?;

    // What the boot mounted, unmounted before the VM powers off.
    let mounted = container::MountedPaths {
        fuse: mounted_fuse_paths,
        pmem: mounted_pmem_paths,
        disks: mounted_disk_paths,
        // A run with a user binds the store over its device and a layer list over the
        // store's own; the binds come off first, the last one made first.
        image_store: match (plan.image_mode.as_deref(), user_info.is_some()) {
            (Some("overlay"), true) => vec![
                container::image_store_layers_path(),
                container::IMAGE_STORE_PATH.to_string(),
                container::IMAGE_STORE_RAW_PATH.to_string(),
            ],
            (Some("overlay"), false) => vec![container::IMAGE_STORE_PATH.to_string()],
            _ => Vec::new(),
        },
    };
    let record = container::LaunchRecord {
        plan: plan.clone(),
        runtime_dir: user_ref.map(|(_, runtime_dir)| runtime_dir.to_string()),
        session: exec_session,
        healthcheck: image_healthcheck.clone(),
        captured: container::captured_container_id().map(str::to_string),
        mounted: mounted.clone(),
    };

    // TTY mode: never returns
    if plan.tty {
        eprintln!("[fc-agent] TTY mode enabled, using PTY");
        container::run_tty(
            &podman_args,
            &plan,
            &mounted.fuse,
            start_notify,
            image_healthcheck.clone(),
            record,
        )
        .await;
    }

    // Non-TTY mode: async
    let exit_code = container::run_async(
        &podman_args,
        &output,
        plan.non_blocking_output,
        start_notify,
        image_healthcheck,
        record,
    )
    .await?;

    finish(exit_code, output, mounted, Some(chronyd_task)).await
}

/// Tell the host the container exited, unmount what the boot mounted, and power off.
async fn finish(
    exit_code: i32,
    output: output::OutputHandle,
    mounted: container::MountedPaths,
    chronyd_task: Option<tokio::task::JoinHandle<()>>,
) -> ! {
    let container::MountedPaths {
        fuse: mounted_fuse_paths,
        pmem: mounted_pmem_paths,
        disks: mounted_disk_paths,
        image_store,
    } = mounted;

    // Test-only: the container is gone and the VM still runs; an agent killed here leaves
    // its successor nothing to wait for but the recorded exit code.
    failpoint::hit_async("finish.pre_exit_notify").await;
    crate::vsock::notify_container_exit(exit_code);

    mounts::unmount_paths(&mounted_fuse_paths, "FUSE volume");
    if !mounted_fuse_paths.is_empty() {
        sleep(Duration::from_millis(100)).await;
    }
    // The pmem devices mounted after the extra disks, so they unmount before them.
    mounts::unmount_paths(&mounted_pmem_paths, "pmem device");
    mounts::unmount_disks(&mounted_disk_paths);
    mounts::unmount_paths(&image_store, "image store");

    // Let chronyd setup finish before the VM goes away, so it cannot be killed
    // between writing the config and starting the daemon.
    //
    // Bounded, and the bound is not a guess: `start_chronyd` already bounds its own
    // waits (CHRONYD_READY_TIMEOUT), so a task still running here is one whose
    // internal deadline has not yet expired. A short grace covers the ordinary case —
    // it is nearly always finished long before the container exits — without letting
    // a wedged setup hold the VM open, which would trade a boot-path stall for a
    // shutdown-path stall and defeat the point of moving it off the critical path.
    if let Some(chronyd_task) = chronyd_task {
        match tokio::time::timeout(Duration::from_secs(5), chronyd_task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("[fc-agent] chronyd setup task panicked: {e}"),
            Err(_) => eprintln!(
                "[fc-agent] chronyd setup still running after 5s at shutdown; abandoning it. \
                 The guest may boot next time with a partially written /etc/chrony.conf."
            ),
        }
    }

    // Shutdown output writer
    output.shutdown().await;

    system::shutdown_vm(exit_code).await
}

/// Why the container `plan` describes cannot be taken over by an agent that did not launch
/// it, if it cannot.
fn take_over_refusal(plan: &crate::types::Plan) -> Option<String> {
    if plan.tty {
        return Some("the container's terminal was the agent that died, and went with it".into());
    }
    // The container's FUSE volumes were served by the agent that died: what the container
    // mounted is a connection the kernel aborted, and nothing can mount it again inside the
    // container. The VM ends as it did before an agent could take a container over.
    if !plan.volumes.is_empty() {
        return Some(format!(
            "the container's FUSE volumes ({}) were served by the agent that died and cannot \
             be served again",
            plan.volumes
                .iter()
                .map(|volume| volume.guest_path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    None
}

/// Take over the container an agent of this boot launched and then died with it running
/// (#2158): `KillMode=process` leaves the container, its conmon and podman's client
/// running, and everything the boot set up in the guest's kernel (addresses, routes,
/// neighbours, firewall rules, mounts) stays. What went with the agent is its own: the exec
/// server, the output connection, the egress proxy, the localhost forwarders, the restore
/// watcher, and the FUSE servers of the container's volumes. This starts the rest again
/// and waits for the container as the agent that launched it did.
///
/// Nothing here comes from a boot plan, which a restored clone is not served: what the
/// launch needs is in its record, the plan included.
async fn take_over(
    record: container::LaunchRecord,
    exec_opened_for_an_owed_boundary: bool,
    exec_rebind: &std::sync::Arc<tokio::sync::Notify>,
    exec_rebind_needed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    exec_rebind_done: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    exec_rebind_done_notify: &std::sync::Arc<tokio::sync::Notify>,
) -> Result<()> {
    eprintln!(
        "[fc-agent] WARNING: the agent that launched the container is gone; taking the \
         container over"
    );
    let plan = &record.plan;
    if let Some(refusal) = take_over_refusal(plan) {
        if exec_opened_for_an_owed_boundary {
            // The VM ends below, and a source's create is still asking for its resume.
            // Served first, as a booting agent's container start waits for it, the create
            // gets its answer at once rather than asking a VM that is gone for 150 s.
            crate::snapshot_network::hold_the_container_start_through_a_boundary().await;
            // The gate is open before the resume has finished, and its reply goes out
            // after: the power-off below must not cut it off.
            if !exec::wait_for_the_boundary_resumes(Duration::from_secs(60)).await {
                eprintln!(
                    "[fc-agent] WARNING: the boundary's resume did not finish within 60 s; \
                     powering off without its reply"
                );
            }
        }
        anyhow::bail!(refusal);
    }
    // The restore the agent that died was running cannot be taken up again: its steps
    // were that agent's, and the clone stays unpublished. The VM ends now rather than when
    // the host stops waiting for the restore's acknowledgement.
    anyhow::ensure!(
        !crate::snapshot_network::restore_is_under_way(),
        "the agent that died was restoring this clone, and the restore cannot be taken up again"
    );
    // Before exec opens: from here a snapshot's prepare refuses this guest, so it is never
    // restored, and this agent runs no restore watcher.
    container::mark_taken_over(std::path::Path::new(container::TAKEN_OVER_MARK))
        .context("marking the guest taken over")?;
    container::restore_podman_cmd_prefix().context("reading the podman command prefix")?;

    if !plan.forward_localhost.is_empty() {
        network::setup_localhost_forwarding(&plan.forward_localhost);
    }
    // The gateway route the kernel holds stays: a restore since the boot may have set it
    // for the restoring namespace's stack, and this plan is the boot's.
    start_egress_proxy(
        plan.egress_proxy,
        proxy::GatewayAtStart::Keep {
            plan: proxy::GatewayRoute::of(plan.gateway_through_egress_proxy, plan.guest_tcp_direct),
        },
    )
    .await?;
    let (output, _vsock_reset) = start_output(plan.tty)?;
    // No restore is pending: the output may go out now.
    crate::restore::RestoreStatus::new(output.clone())
        .succeed()
        .context("publishing output readiness")?;

    if exec_opened_for_an_owed_boundary {
        // Exec serves the boundary's resume alone until the boundary is over, as it holds
        // a booting agent's container start.
        crate::snapshot_network::hold_the_container_start_through_a_boundary().await;
        exec::serve_everything();
    } else {
        start_exec_server(
            exec_rebind,
            exec_rebind_needed,
            exec_rebind_done,
            exec_rebind_done_notify,
        )
        .await;
    }

    let exit_code = container::take_over(&record, &output).await?;
    finish(exit_code, output, record.mounted, None).await
}

/// Start the vsock egress proxy when the plan asks for it, and wait for its first
/// connection, so the egress path works before the container starts and the health check
/// reports it healthy.
// Egress proxy watch channel — proxy increments after each successful vsock connect.
// Waiters use wait_for(|&v| v > captured) to detect reconnection.
// No Notify needed: the proxy detects transport reset natively via Interest::ERROR
// on the vsock fd (EPOLLERR fires instantly after snapshot restore).
async fn start_egress_proxy(
    enabled: bool,
    gateway: proxy::GatewayAtStart,
) -> Result<Option<tokio::sync::watch::Receiver<u64>>> {
    Ok(if enabled {
        let (gen_tx, gen_rx) = tokio::sync::watch::channel(0u64);
        eprintln!("[fc-agent] starting vsock egress proxy");
        tokio::spawn(proxy::run_egress_proxy(gen_tx, gateway));

        // Wait for initial vsock connection — ensures egress path is operational
        // before the container starts and health check reports "healthy".
        proxy::wait_for_egress_gen(&gen_rx, 0, proxy::FIRST_CONNECT_LIMIT, "vsock connected")
            .await
            .context("waiting for initial egress proxy readiness")?;
        Some(gen_rx)
    } else {
        None
    })
}

/// The output connection to the host, with its restore progress sink and the listeners
/// through which the host's snapshot boundary reconnects it and holds the console quiet.
fn start_output(tty: bool) -> Result<(output::OutputHandle, output::ResetWatch)> {
    // Create output channel — the writer task handles all vsock writes. The
    // reset watch surfaces EPOLLERR on the output connection (vsock transport
    // reset = snapshot restore) to the restore-epoch watcher.
    let (output, output_writer, vsock_reset) = output::create();
    tokio::spawn(output_writer);
    // A restore's progress lines travel on this connection instead of the serial console
    // (`console` module doc). A TTY VM's host has no output listener, so its lines stay
    // on the console.
    if !tty {
        crate::console::set_progress_sink(std::sync::Arc::new(output::ProgressOverOutput::new(
            output.clone(),
            &vsock_reset,
        )));
    }
    // How the host's resume of a snapshotted source asks for the output to reconnect.
    output::spawn_reconnect_listener(output.clone())
        .context("starting the output reconnect listener")?;
    // How the host's snapshot boundary holds the console quiet across its pause.
    crate::console::spawn_source_gate_listener().context("starting the console gate listener")?;
    Ok((output, vsock_reset))
}

/// Cloud Hypervisor raises no vsock transport reset on restore, so the host connects to
/// this port right after it resumes a clone (`restore_nudge`).
fn restore_nudge(transport: bootplan::Transport) -> Option<tokio::sync::watch::Receiver<u64>> {
    if transport != bootplan::Transport::Vsock {
        return None;
    }
    match restore_nudge::spawn() {
        Ok(rx) => Some(rx),
        Err(e) => {
            eprintln!("[fc-agent] WARNING: restore nudge listener not started: {e:#}");
            None
        }
    }
}

/// Start the restore-epoch watcher for the active transport: Firecracker polls MMDS,
/// Cloud Hypervisor polls the host's boot-plan vsock port (#632 P2). Both call
/// handle_clone_restore identically when a restore-epoch appears.
fn spawn_restore_watcher(transport: bootplan::Transport, signals: crate::restore::RestoreSignals) {
    tokio::spawn(async move {
        eprintln!("[fc-agent] starting restore-epoch watcher ({transport:?})");
        mmds::watch_restore_epoch(signals, transport).await;
    });
}

/// Config file fc-agent writes and hands to chronyd with an explicit `-f`.
///
/// The `-f` is not cosmetic: chronyd's compiled-in default on this rootfs is
/// `/etc/chrony/chrony.conf` (the file `rootfs-config.toml` ships), so a config
/// written anywhere else is read by nobody — and takes `makestep 1 -1` with it,
/// the one directive that lets the clock be stepped at ANY time and therefore
/// the one that matters after a snapshot restore.
const CHRONY_CONF: &str = "/etc/chrony.conf";

/// The distro config shipped in the rootfs (see `rootfs-config.toml`), used when
/// the host did not supply its own servers. fc-agent copies its `server`/`pool`
/// directives rather than restating them, so changing the servers stays a
/// rootfs-config change.
const ROOTFS_CHRONY_CONF: &str = "/etc/chrony/chrony.conf";

/// Used only if the rootfs config carries no `server`/`pool` directive at all.
const FALLBACK_NTP_SOURCE: &str = "pool pool.ntp.org iburst";

/// Where chronyd keeps the frequency it settled on.
const CHRONY_DRIFT: &str = "/var/lib/chrony/drift";

/// Bound on waiting for chronyd to answer a command AND report an NTP source.
///
/// The wait ends when a real command round trip reports a source, so this only
/// bounds a daemon that never comes up — or one whose pool never resolves, which
/// is equally worth an error. Generous because this runs off the critical path:
/// nothing waits on it, so the only cost of patience is a later log line, while
/// impatience would mean crying wolf about a guest whose pool was just slow.
const CHRONYD_READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Bound on waiting for a pre-existing chronyd to exit after SIGTERM, before
/// escalating to SIGKILL.
const CHRONYD_TERM_TIMEOUT: Duration = Duration::from_secs(2);

/// Start chronyd for ongoing NTP time sync.
///
/// Spawned as its own task by [`run`], never awaited: nothing in the boot
/// sequence depends on the daemon, so this work belongs off the critical path.
///
/// Both waits inside are real signals, not delays. Replacing the daemon systemd
/// may have started waits on a pidfd for that process to actually exit; the
/// daemon's readiness waits on its command socket actually answering. The previous
/// fixed 500ms + 1s pair cost every cold boot 1.5s AND failed silently: when the
/// command socket took longer than the guess, every configuration step was
/// discarded with no error, leaving a VM with ZERO NTP sources and a clock free
/// to drift — worst exactly after a snapshot restore, where chrony is the
/// correction.
async fn start_chronyd(host_servers: Vec<String>) {
    // The HOST's own servers win when it has any. They arrive already resolved to
    // addresses (see `host_ntp_servers` in vm_config.rs), which is what makes them
    // usable here: a guest on a restricted network typically cannot reach the
    // public pool the rootfs names, and often cannot resolve it either.
    let (mut sources, origin): (Vec<String>, String) = if host_servers.is_empty() {
        (rootfs_ntp_sources().await, ROOTFS_CHRONY_CONF.to_string())
    } else {
        (
            host_servers
                .iter()
                .map(|addr| format!("server {addr} iburst"))
                .collect(),
            "the host's NTP servers, via the boot plan".to_string(),
        )
    };
    if sources.is_empty() {
        eprintln!(
            "[fc-agent] WARNING: no server/pool directive in {ROOTFS_CHRONY_CONF}; \
             falling back to '{FALLBACK_NTP_SOURCE}'"
        );
        sources.push(FALLBACK_NTP_SOURCE.to_string());
    }

    // `makestep 1 -1`: step the clock at ANY update, not just the first few. A
    // restored VM can resume hours off; slewing that back would take days.
    let named_sources = sources.iter().any(|source| {
        source
            .split_whitespace()
            .nth(1)
            .is_some_and(|name| name.parse::<std::net::IpAddr>().is_err())
    });
    let config = format!(
        "# Written by fc-agent at boot; chronyd is started with -f on this path.\n\
         # NTP sources from {origin}.\n\
         {}\n\
         makestep 1 -1\n\
         driftfile {CHRONY_DRIFT}\n\
         cmdallow 127.0.0.1\n",
        sources.join("\n")
    );

    // The swap takes the lifecycle; the readiness wait below does not, because
    // a restore must never queue behind it.
    if !CHRONYD_LIFECYCLE
        .boot_swap(&GuestChronyd, &config, named_sources)
        .await
    {
        return;
    }

    // Positive verification. Waiting for a command to be answered proves the daemon is
    // up; counting its sources proves the config we wrote was actually loaded.
    // Zero sources is a REAL failure — the clock will drift with nothing to
    // correct it — so it is reported as an error rather than passed over.
    match wait_for_chrony_sources().await {
        Ok(count) => eprintln!("[fc-agent] chronyd started with {count} NTP source(s)"),
        Err(e) => eprintln!("[fc-agent] ERROR: chronyd is not usable: {e}"),
    }
}

/// Start chronyd on [`CHRONY_CONF`]. Returns whether the daemon was spawned.
///
/// chronyd daemonizes: the command returns as soon as the daemon is spawned,
/// which is BEFORE the daemon has bound its command socket.
async fn spawn_chronyd() -> bool {
    match tokio::process::Command::new("/usr/sbin/chronyd")
        .args(["-f", CHRONY_CONF, "-u", "root"])
        .output()
        .await
    {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            eprintln!(
                "[fc-agent] ERROR: chronyd failed to start ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
            false
        }
        Err(e) => {
            eprintln!("[fc-agent] ERROR: failed to exec chronyd: {e}");
            false
        }
    }
}

/// What changing the running chronyd does to the guest. [`GuestChronyd`] does
/// it; a test stands in for it to hold one step open.
trait ChronydSystem: Sync {
    /// Write [`CHRONY_CONF`] and the directories chronyd needs.
    async fn write_config(&self, config: &str) -> std::io::Result<()>;
    /// Stop systemd's chrony unit and end every chronyd still running.
    async fn stop_systemd_chronyd(&self);
    /// SIGKILL every running chronyd and zero the kernel's frequency correction.
    async fn kill_chronyds_for_restore(&self);
    /// Start chronyd on [`CHRONY_CONF`]. Returns whether it was spawned.
    async fn spawn_chronyd(&self) -> bool;
    /// Make the running chronyd drop its measurements and the correction it was making.
    /// Returns whether it did.
    async fn forget_measurements(&self) -> bool;
    /// Have the running chronyd measure its sources now, resolving their names again when
    /// `named_sources`. Returns how many it has, None when that is none or it does not say.
    async fn measure_again(&self, named_sources: bool) -> Option<usize>;
}

/// [`ChronydSystem`] on this guest.
struct GuestChronyd;

impl ChronydSystem for GuestChronyd {
    async fn write_config(&self, config: &str) -> std::io::Result<()> {
        let _ = tokio::fs::create_dir_all("/var/lib/chrony").await;
        let _ = tokio::fs::create_dir_all("/var/run/chrony").await;
        tokio::fs::write(CHRONY_CONF, config).await
    }

    async fn stop_systemd_chronyd(&self) {
        stop_running_chronyd().await;
    }

    async fn kill_chronyds_for_restore(&self) {
        kill_chronyds_for_restore().await;
    }

    async fn spawn_chronyd(&self) -> bool {
        spawn_chronyd().await
    }

    async fn forget_measurements(&self) -> bool {
        crate::chronyd::forget_measurements(
            std::path::Path::new(crate::chronyd::COMMAND_SOCKET),
            std::path::Path::new(CHRONY_DRIFT),
        )
        .await
        .inspect_err(|e| eprintln!("[fc-agent] chronyd: not keeping the snapshot's daemon: {e:#}"))
        .is_ok()
    }

    async fn measure_again(&self, named_sources: bool) -> Option<usize> {
        let measure = async {
            let commands = crate::chronyd::Commands::connect(std::path::Path::new(
                crate::chronyd::COMMAND_SOCKET,
            ))?;
            let sources = commands.sources().await?;
            anyhow::ensure!(sources > 0, "it has no NTP source with an address");
            if named_sources {
                commands.refresh().await?;
            }
            commands.measure().await?;
            Ok::<_, anyhow::Error>(sources)
        };
        measure
            .await
            .inspect_err(|e| {
                eprintln!("[fc-agent] chronyd: not keeping the snapshot's daemon: {e:#}")
            })
            .ok()
    }
}

/// Serializes every change to which chronyd runs: the boot setup replacing
/// systemd's daemon, and a restore keeping or replacing the snapshot's.
///
/// A restore keeps the daemon when it is one fc-agent started and it answers
/// ([`crate::chronyd`]); every other daemon it kills, and starts one of its own.
///
/// The lock is held only across steps that end in milliseconds: writing the
/// config, killing with SIGKILL, starting chronyd, a command to it (bounded), and from
/// a restore's reset or kill to its clock step. The boot's stop of systemd's chrony unit runs without it.
/// That stop waits for systemd's chronyd to exit, and a chronyd waiting on a DNS
/// lookup (its helper resolving the rootfs's pool name with no nameserver
/// answering) took 20 s to exit after SIGTERM; with the lock held across it, the
/// first restore of a snapshot taken during the stop waited the rest of those
/// 20 s before stepping its clock (#1937). A restore's SIGKILL ends that chronyd,
/// so the stop then returns at once.
///
/// What the lock still guarantees:
/// - no daemon starts between a restore's kill and its clock step, because the
///   restore holds the lock across both;
/// - one daemon at a time: every daemon fc-agent starts, it starts under the lock
///   after systemd's unit is stopped ([`Self::systemd_gone`]), and the boot's stop
///   ends daemons only before that, so it never ends one of ours;
/// - one starter: a restore that lands after the boot wrote its config starts the
///   daemon, and the boot, which records the restore count when it writes the
///   config, starts none once that count has moved. A restore's restart that
///   waited for the unit starts none once a later restore (of a clone of this
///   clone) has moved the count again.
struct ChronydLifecycle {
    state: std::sync::Arc<tokio::sync::Mutex<LifecycleState>>,
    /// Set once the boot setup has stopped systemd's chrony unit and ended every
    /// chronyd it left running.
    systemd_gone: tokio::sync::watch::Sender<bool>,
}

#[derive(Default)]
struct LifecycleState {
    /// The boot setup has written [`CHRONY_CONF`]; until it has, a restore
    /// leaves starting the daemon to it.
    config_written: bool,
    /// The config names a source rather than giving its address.
    named_sources: bool,
    /// Restores this guest has gone through.
    restores: u64,
    /// The chronyd that runs is the one fc-agent started, and the only one.
    ours: bool,
    /// The last restore holds the wall clock, so nothing starts a chronyd.
    clock_held: bool,
}

static CHRONYD_LIFECYCLE: std::sync::LazyLock<ChronydLifecycle> =
    std::sync::LazyLock::new(ChronydLifecycle::new);

/// The snapshot's chronyd, gone or with nothing left of what it measured. Holds the
/// lifecycle so no daemon can start between that and the restore's clock step;
/// [`resume_chronyd_after_restore`] consumes it once the step is done.
pub(crate) struct RetiredChronyd {
    state: tokio::sync::OwnedMutexGuard<LifecycleState>,
    /// This restore's number in [`LifecycleState::restores`].
    restore: u64,
}

impl RetiredChronyd {
    /// The restore has stepped the clock. A daemon that was kept drops what it may have
    /// measured across the step.
    pub(crate) async fn clock_stepped(&mut self) {
        CHRONYD_LIFECYCLE.clock_stepped(&GuestChronyd, self).await
    }
}

/// How a restored clone came by its chronyd.
#[derive(Debug, PartialEq, Eq)]
enum Resumed {
    /// The snapshot's daemon, measuring this many sources again.
    Kept(usize),
    /// A daemon started now.
    Started,
    /// Another step owns the start, or the start failed.
    NotStarted,
}

/// A retired chronyd of a lifecycle of its own, for tests of what holds one.
#[cfg(test)]
pub(crate) async fn retired_chronyd_for_test() -> RetiredChronyd {
    RetiredChronyd {
        state: ChronydLifecycle::new().state.lock_owned().await,
        restore: 1,
    }
}

impl ChronydLifecycle {
    fn new() -> Self {
        Self {
            state: std::sync::Arc::new(tokio::sync::Mutex::new(LifecycleState::default())),
            systemd_gone: tokio::sync::watch::Sender::new(false),
        }
    }

    /// The boot's half: write the config, replace systemd's chronyd with ours.
    /// Returns whether it started the daemon.
    async fn boot_swap(
        &self,
        system: &impl ChronydSystem,
        config: &str,
        named_sources: bool,
    ) -> bool {
        let restores = {
            let mut state = self.state.lock().await;
            if let Err(e) = system.write_config(config).await {
                eprintln!("[fc-agent] ERROR: cannot write {CHRONY_CONF}: {e}; no NTP time sync");
                return false;
            }
            state.config_written = true;
            state.named_sources = named_sources;
            state.restores
        };

        // The rootfs enables chrony.service, so systemd starts its own chronyd as the
        // _chrony user, which cannot send UDP in this VM. Replace it, and wait for it
        // to be GONE, because the replacement binds the same command socket.
        system.stop_systemd_chronyd().await;
        self.systemd_gone.send_replace(true);

        let mut state = self.state.lock().await;
        if state.restores != restores {
            eprintln!(
                "[fc-agent] chronyd: a restore landed while systemd's chronyd was being \
                 stopped; the restore starts the daemon"
            );
            return false;
        }
        if state.clock_held {
            eprintln!("[fc-agent] chronyd: not started, this clone's wall clock is held");
            return false;
        }
        state.ours = system.spawn_chronyd().await;
        state.ours
    }

    /// The restore's first half, before the clock step: our daemon drops what it knows of
    /// the clock, or every chronyd is ended. A restore that holds the wall clock
    /// (`hold_clock`) takes no step and ends every chronyd: one that was kept would measure
    /// again and correct the clock.
    async fn retire_for_restore(
        &self,
        system: &impl ChronydSystem,
        hold_clock: bool,
    ) -> RetiredChronyd {
        let mut state = self.state.clone().lock_owned().await;
        state.restores += 1;
        state.clock_held = hold_clock;
        let restore = state.restores;
        let mut retired = RetiredChronyd { state, restore };
        if hold_clock {
            retired.state.ours = false;
            system.kill_chronyds_for_restore().await;
        } else {
            Self::forget_or_kill(system, &mut retired).await;
        }
        retired
    }

    async fn forget_or_kill(system: &impl ChronydSystem, retired: &mut RetiredChronyd) {
        if !(retired.state.ours && system.forget_measurements().await) {
            retired.state.ours = false;
            system.kill_chronyds_for_restore().await;
        }
    }

    /// Between the restore's halves, right after the clock step.
    async fn clock_stepped(&self, system: &impl ChronydSystem, retired: &mut RetiredChronyd) {
        if retired.state.ours {
            Self::forget_or_kill(system, retired).await;
        }
    }

    /// The restore's second half, after the clock step: the kept daemon measures again,
    /// or a new one is started.
    async fn resume_after_restore(
        &self,
        system: &impl ChronydSystem,
        retired: RetiredChronyd,
        epoch: &str,
    ) -> Resumed {
        let RetiredChronyd { mut state, restore } = retired;
        if state.ours {
            if let Some(sources) = system.measure_again(state.named_sources).await {
                return Resumed::Kept(sources);
            }
            state.ours = false;
            system.kill_chronyds_for_restore().await;
        }
        if !state.config_written {
            eprintln!(
                "[fc-agent] chronyd: the boot setup has not run yet in this clone; it starts the daemon"
            );
            return Resumed::NotStarted;
        }
        if !*self.systemd_gone.borrow() {
            // The boot is still stopping systemd's unit. The restore's kill ended
            // its chronyd, so the stop returns now, but a daemon started before it
            // has returned could meet systemd's on the command socket.
            drop(state);
            eprintln!(
                "[fc-agent] chronyd: waiting for the boot setup to stop systemd's chrony \
                 unit (epoch={epoch})"
            );
            let mut gone = self.systemd_gone.subscribe();
            if gone.wait_for(|gone| *gone).await.is_err() {
                return Resumed::NotStarted;
            }
            state = self.state.clone().lock_owned().await;
            if state.restores != restore {
                eprintln!("[fc-agent] chronyd: a later restore starts the daemon (epoch={epoch})");
                return Resumed::NotStarted;
            }
        }
        state.ours = system.spawn_chronyd().await;
        if state.ours {
            Resumed::Started
        } else {
            Resumed::NotStarted
        }
    }
}

/// Make the chronyd a restored clone inherited from its snapshot forget what it knew of the
/// clock, before the restore steps it, or kill it.
///
/// The step happens behind chronyd's back, and chronyd notices an unannounced
/// forward jump only when it exceeds 10 s beyond what it expected
/// (`JUMP_DETECT_THRESHOLD` in chrony's sched.c); a clone restored within
/// seconds of its snapshot is under that. Such a daemon keeps what it was doing
/// in the snapshot. A source VM falls behind by the length of every pause a
/// snapshot takes, so its chronyd is often correcting that lag when the next
/// snapshot is taken, and the clone then applied the leftover correction to a
/// clock the restore had already set to the host's: as a step when the
/// restore's `chronyc makestep` ran (+2.19 s seen on x86_64), otherwise as a
/// slew at chronyd's maximum rate (+146 ms after 2 s on arm64).
///
/// `reset sources` cancels that correction and drops the measurements behind it
/// ([`crate::chronyd`]). It is sent before the step, because chronyd takes the step for
/// time in which its correction ran, and again after it ([`RetiredChronyd::clock_stepped`]).
///
/// A daemon that cannot be told, or that fc-agent did not start, is killed.
/// SIGKILL, not SIGTERM: on SIGTERM chronyd writes its frequency estimate to
/// the drift file, which the next daemon loads, and that estimate comes from the
/// measurements the step invalidated. A killed daemon also leaves the kernel's
/// frequency correction where its slew put it, so this zeroes it: the next
/// daemon takes the drift file's frequency, or the kernel's when there is none.
///
/// With `hold_clock` (`snapshot run --hold-wall-clock`) it is always killed.
pub(crate) async fn retire_chronyd_for_restore(hold_clock: bool) -> RetiredChronyd {
    CHRONYD_LIFECYCLE
        .retire_for_restore(&GuestChronyd, hold_clock)
        .await
}

/// SIGKILL every running chronyd and zero the kernel's frequency correction
/// ([`retire_chronyd_for_restore`]).
async fn kill_chronyds_for_restore() {
    let survivors = end_chronyds(
        running_chronyd_pids(),
        &[libc::SIGKILL],
        std::path::Path::new(CHRONYD_PIDFILE),
    )
    .await;
    for pid in survivors {
        eprintln!(
            "[fc-agent] WARNING: chronyd pid {pid} survived SIGKILL for \
             {CHRONYD_TERM_TIMEOUT:?}; it may still act on the snapshot's measurements"
        );
    }
    reset_kernel_frequency();
}

/// Have the clone's chronyd measure its sources, once the restore has stepped the clock, or
/// start a fresh one. Either takes all its measurements against the stepped clock.
///
/// The lines it logs name the restore's epoch: a snapshot taken while this task still
/// waits for sources carries the task into every clone, where it finishes and logs for the
/// restore that started it, not for the clone's own.
pub(crate) async fn resume_chronyd_after_restore(retired: RetiredChronyd, epoch: String) {
    match CHRONYD_LIFECYCLE
        .resume_after_restore(&GuestChronyd, retired, &epoch)
        .await
    {
        Resumed::Started => {}
        Resumed::NotStarted => return,
        Resumed::Kept(count) => {
            eprintln!(
                "[fc-agent] chronyd kept across the restore (epoch={epoch}) with {count} NTP \
                 source(s)"
            );
            return;
        }
    }
    match wait_for_chrony_sources().await {
        Ok(count) => eprintln!(
            "[fc-agent] chronyd restarted after restore (epoch={epoch}) with {count} NTP source(s)"
        ),
        Err(e) => {
            eprintln!("[fc-agent] ERROR: chronyd is not usable after restore (epoch={epoch}): {e}")
        }
    }
}

/// Zero the kernel's frequency correction: no frequency offset, nominal tick.
fn reset_kernel_frequency() {
    // SAFETY: sysconf has no preconditions.
    let user_hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if user_hz <= 0 {
        eprintln!("[fc-agent] WARNING: sysconf(_SC_CLK_TCK) failed; kernel frequency not reset");
        return;
    }
    // SAFETY: timex is plain data; all-zero is a valid value for every field.
    let mut timex: libc::timex = unsafe { std::mem::zeroed() };
    timex.modes = (libc::ADJ_FREQUENCY | libc::ADJ_TICK) as _;
    timex.freq = 0;
    timex.tick = (1_000_000 / user_hz) as _;
    // SAFETY: `timex` is initialized and outlives the call.
    if unsafe { libc::adjtimex(&mut timex) } < 0 {
        eprintln!(
            "[fc-agent] WARNING: failed to reset the kernel frequency: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// The `server`/`pool` directives from the rootfs's chrony config.
///
/// Copied verbatim so their options (`iburst`, …) and address syntax survive
/// unchanged — which also sidesteps having to re-render addresses that chronyd's
/// parser is picky about.
async fn rootfs_ntp_sources() -> Vec<String> {
    let Ok(content) = tokio::fs::read_to_string(ROOTFS_CHRONY_CONF).await else {
        return Vec::new();
    };
    content
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("server ") || line.starts_with("pool "))
        .map(str::to_string)
        .collect()
}

/// Stop systemd's chrony unit, then terminate any chronyd still running and wait
/// until each one has actually exited.
///
/// Stopping the UNIT first is what makes this race-free. `chrony.service` is
/// enabled in the rootfs, so systemd starts its own chronyd concurrently with
/// fc-agent; killing by PID alone would lose to the ordering where systemd has
/// not spawned it yet, and the unit would come up moments later and fight ours
/// for the command socket. `systemctl stop` is authoritative over both a running
/// service and a queued start job. Failure is fine and expected in a guest whose
/// systemd is not up yet — the PID sweep below is the backstop either way.
///
/// The per-process wait is a pidfd — readable exactly when that process dies —
/// rather than a fixed delay, which was simultaneously too long for the common
/// case (the daemon exits in ~1ms) and unreliable under load. Signals go through
/// `pidfd_send_signal` so a PID recycled between the /proc scan and the signal
/// can never be hit: the pidfd pins the process it was opened for.
async fn stop_running_chronyd() {
    let started = std::time::Instant::now();
    let _ = tokio::process::Command::new("systemctl")
        .args(["stop", "chrony"])
        .output()
        .await;
    eprintln!(
        "[fc-agent] chronyd: systemctl stop chrony returned after {} ms",
        started.elapsed().as_millis()
    );

    // SIGKILL cannot be caught; a process that has not exited after it is wedged
    // in the kernel (uninterruptible), and the new daemon reports the conflict.
    end_chronyds(
        running_chronyd_pids(),
        &[libc::SIGTERM, libc::SIGKILL],
        std::path::Path::new(CHRONYD_PIDFILE),
    )
    .await;
}

/// chronyd's pid file. [`CHRONY_CONF`] sets no `pidfile`, so this is the
/// compiled-in default.
const CHRONYD_PIDFILE: &str = "/run/chrony/chronyd.pid";

/// End each of `pids`: send `signals` in turn, waiting up to
/// [`CHRONYD_TERM_TIMEOUT`] after each for the process to exit. Returns the PIDs
/// that had not exited after the last signal.
async fn end_chronyds(
    pids: Vec<libc::pid_t>,
    signals: &[libc::c_int],
    pidfile: &std::path::Path,
) -> Vec<libc::pid_t> {
    let mut exited = Vec::new();
    let mut survivors = Vec::new();
    for pid in pids {
        // Already gone between the scan and the open: nothing to wait for.
        let Some(pidfd) = PidFd::open(pid) else {
            continue;
        };
        let mut gone = false;
        for (i, &signal) in signals.iter().enumerate() {
            if i > 0 {
                eprintln!(
                    "[fc-agent] chronyd pid {pid} did not exit within \
                     {CHRONYD_TERM_TIMEOUT:?} of signal {}; sending signal {signal}",
                    signals[i - 1]
                );
            }
            // A failed send means the pinned process is already gone.
            if !pidfd.send_signal(signal) || pidfd.wait_for_exit(CHRONYD_TERM_TIMEOUT).await {
                gone = true;
                break;
            }
        }
        if gone {
            exited.push(pid);
        } else {
            survivors.push(pid);
        }
    }
    remove_pidfile_naming(pidfile, &exited);
    survivors
}

/// Remove chronyd's pid file when it names one of `exited`.
///
/// chronyd refuses to start while its pid file names a PID for which `getsid()`
/// succeeds (`check_pidfile` in chrony's main.c), and `getsid()` succeeds on a
/// zombie. A chronyd ended with SIGKILL leaves its pid file behind, and its pidfd
/// reads as exited once it is a zombie, not once it is reaped. chronyd
/// daemonizes, so its parent is PID 1, and the zombie lasts until systemd reaps
/// it. A successor started in that window refused with "Another chronyd may
/// already be running", and a restored VM then ran no chronyd at all. A pid file
/// naming a process seen to exit is stale whether or not it has been reaped.
fn remove_pidfile_naming(pidfile: &std::path::Path, exited: &[libc::pid_t]) {
    let Ok(content) = std::fs::read_to_string(pidfile) else {
        return;
    };
    let Ok(pid) = content.trim().parse::<libc::pid_t>() else {
        return;
    };
    if !exited.contains(&pid) {
        return;
    }
    match std::fs::remove_file(pidfile) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => eprintln!(
            "[fc-agent] WARNING: cannot remove {} naming the ended chronyd {pid}: {e}; \
             a chronyd started before PID 1 reaps it refuses to run",
            pidfile.display()
        ),
    }
}

/// PIDs of all running `chronyd` processes, from `/proc/<pid>/comm`.
fn running_chronyd_pids() -> Vec<libc::pid_t> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<libc::pid_t>() else {
            continue;
        };
        if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
            if comm.trim() == "chronyd" {
                pids.push(pid);
            }
        }
    }
    pids
}

/// A pidfd: a handle to a specific process that is immune to PID reuse and
/// becomes readable when that process exits.
struct PidFd(std::os::fd::OwnedFd);

impl PidFd {
    /// Open a pidfd for `pid`, or `None` if the process is already gone.
    fn open(pid: libc::pid_t) -> Option<Self> {
        // SAFETY: pidfd_open takes a pid and flags and returns a new fd or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            return None;
        }
        // SAFETY: pidfd_open returned a fresh, owned fd.
        Some(Self(unsafe {
            <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd as std::os::fd::RawFd)
        }))
    }

    /// Signal the pinned process. Returns false if it is already gone.
    fn send_signal(&self, signal: libc::c_int) -> bool {
        use std::os::fd::AsRawFd;
        // SAFETY: the fd is a live pidfd owned by self; a null siginfo means
        // "behave like kill()".
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        rc == 0
    }

    /// Wait until the pinned process exits, bounded by `timeout`.
    ///
    /// Returns true if it exited. A pidfd becomes readable on exit, so this is
    /// an epoll wakeup rather than a poll loop.
    async fn wait_for_exit(&self, timeout: Duration) -> bool {
        use std::os::fd::AsFd;
        // SAFETY: the `BorrowedFd` borrows `self.0`, so the pidfd stays open and unchanged
        // for as long as this local `AsyncFd` lives.
        let Ok(async_fd) = (unsafe { tokio::io::unix::AsyncFd::register(self.0.as_fd()) }) else {
            return false;
        };
        tokio::time::timeout(timeout, async_fd.readable())
            .await
            .is_ok_and(|guard| guard.is_ok())
    }
}

/// Wait for chronyd's command socket to answer, then report how many NTP
/// sources it has configured.
///
/// Each attempt is a real command round trip, so the loop ends on the daemon
/// being reachable — not on elapsed time. Sources are counted afterwards and
/// re-checked until at least one appears, because a `pool` directive only
/// materializes its sources once the pool name resolves.
async fn wait_for_chrony_sources() -> Result<usize> {
    let deadline = tokio::time::Instant::now() + CHRONYD_READY_TIMEOUT;

    loop {
        // Whatever went wrong on THIS attempt — reported if the deadline lands
        // next, so the error describes the state we actually gave up in.
        let failure = match chronyd_sources().await {
            Ok(count) if count > 0 => return Ok(count),
            Ok(_) => "chronyd is running but has 0 NTP sources — its config was not \
                      loaded, or its pool did not resolve"
                .to_string(),
            Err(e) => format!("{e:#}"),
        };

        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("{failure} (after {CHRONYD_READY_TIMEOUT:?})");
        }
        // Keeps the retries from becoming a spin without materially delaying the answer.
        sleep(Duration::from_millis(20)).await;
    }
}

/// Number of NTP sources chronyd has an address for.
async fn chronyd_sources() -> Result<usize> {
    crate::chronyd::Commands::connect(std::path::Path::new(crate::chronyd::COMMAND_SOCKET))?
        .sources()
        .await
}

#[cfg(test)]
mod tests {
    /// An agent that takes a container over (#2158) repeats nothing of the boot: it fetches
    /// no plan, starts no container, and leaves the guest's addresses and resolvers as the
    /// boot or a restore left them. In a restored clone the boot command line's IPv6
    /// address is the snapshot source's, which the restore replaced (#2139).
    #[test]
    fn an_agent_that_takes_over_repeats_nothing_of_the_boot() {
        let source = include_str!("agent.rs");
        let body = &source[..source.find("\n#[cfg(test)]\nmod tests {").unwrap()];
        let run = &body[body.find("pub async fn run() -> Result<()> {").unwrap()..];
        let run = &run[..run.find("\n}\n").unwrap()];
        let squeezed: String = run
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<String>()
            .replace(char::is_whitespace, "");
        // Without a launch record, a restored clone is refused before the boot command
        // line's resolvers and address are applied (#2305).
        let without_record = squeezed
            .find("iflaunched.is_none(){anyhow::ensure!(!container::restored(")
            .expect("no restored-clone refusal at the head of the no-record branch");
        let applied = squeezed[without_record..]
            .find(
                ");network::configure_dns_from_cmdline();\
                 network::configure_ipv6_from_cmdline();}",
            )
            .map(|at| without_record + at);
        assert!(
            applied.is_some_and(|at| !squeezed[without_record..at].contains('}')),
            "the boot command line's resolvers and address are applied whatever the record"
        );
        let take = squeezed
            .find("ifletSome(record)=launched{returntake_over(")
            .unwrap();
        assert!(take < squeezed.find("bootplan::fetch_plan(transport,").unwrap());
        let take_over = &body[body.find("async fn take_over(").unwrap()..];
        let take_over = &take_over[..take_over.find("\n}\n").unwrap()];
        for step in [
            "configure_ipv6_from_cmdline",
            "configure_dns_from_cmdline",
            "fetch_plan",
            "begin_container_launch",
            "run_async",
            "mount_",
            "add_boot_host_identity",
            "notify_cache_ready_and_wait",
            "spawn_restore_watcher",
            "watch_restore_epoch",
        ] {
            assert!(!take_over.contains(step), "the take-over calls {step}");
        }
        assert!(take_over.contains("container::take_over(&record, &output)"));
        // What is not taken over is refused before the guest is marked and exec opens: a
        // TTY and FUSE volumes were the dead agent's, and so was a restore under way.
        let marked = take_over.find("container::mark_taken_over(").unwrap();
        // What `take_over_refusal` refuses ends the take-over, before the mark.
        let refused = take_over
            .find("if let Some(refusal) = take_over_refusal(plan) {")
            .expect("the take-over no longer asks take_over_refusal");
        let bailed = take_over
            .find("anyhow::bail!(refusal);")
            .expect("a refusal no longer ends the take-over");
        assert!(
            refused < bailed && bailed < marked,
            "refused={refused} bail={bailed} marked={marked}"
        );
        // A restore under way ends it too, before the mark.
        let restoring = take_over
            .find("!crate::snapshot_network::restore_is_under_way(),")
            .expect("the take-over no longer refuses a restore under way");
        assert!(
            restoring < marked,
            "a restore under way is checked after the mark"
        );
        assert!(take_over[..restoring]
            .trim_end()
            .ends_with("anyhow::ensure!("));
    }

    /// A container with a terminal or FUSE volumes was the dead agent's, and the agent
    /// systemd started next does not take it over.
    #[test]
    fn a_terminal_or_a_fuse_volume_is_not_taken_over() {
        let plan = |json: &str| serde_json::from_str::<crate::types::Plan>(json).unwrap();
        assert_eq!(
            super::take_over_refusal(&plan(r#"{"image": "alpine"}"#)),
            None
        );
        assert!(super::take_over_refusal(&plan(r#"{"image": "alpine", "tty": true}"#)).is_some());
        let volume = super::take_over_refusal(&plan(
            r#"{"image": "alpine", "volumes": [{"guest_path": "/shared", "vsock_port": 5000}]}"#,
        ))
        .expect("a FUSE volume is taken over");
        assert!(volume.contains("/shared"), "{volume}");
    }

    /// The NVIDIA driver loads at boot, once its image is mounted and before the
    /// pre-start snapshot is offered, so every clone of that snapshot already
    /// holds it and a GPU restore only probes the device.
    #[test]
    fn the_gpu_driver_loads_after_its_image_mounts_and_before_the_snapshot() {
        let source = include_str!("agent.rs");
        let body = &source[..source
            .find("\n#[cfg(test)]\nmod tests {")
            .expect("agent.rs has no test module")];
        let mount = body
            .find("mounts::mount_extra_disks(&boot_disks")
            .expect("the driver image is no longer mounted with the extra disks");
        let preload = body
            .find("crate::gpu::preload(")
            .expect("fc-agent no longer loads the NVIDIA driver at boot");
        let snapshot = body
            .find("container::notify_cache_ready_and_wait(")
            .expect("fc-agent no longer offers the pre-start snapshot");
        assert!(
            mount < preload && preload < snapshot,
            "the driver must load after its image mounts ({mount}) and before the \
             snapshot is offered ({snapshot}); it loads at {preload}"
        );
    }

    /// An agent restarted between a create's prepare and its resume, in a source whose
    /// container it cannot take over, ends the VM. It serves the host's resume first, and
    /// waits for the resume's reply to go out: the one-shot opens the gate before it
    /// finishes, so the hold ends while the reply is still to come, and a power-off then
    /// leaves the host asking a VM that is gone.
    #[test]
    fn a_refused_take_over_lets_an_owed_resume_finish_first() {
        let source = include_str!("agent.rs");
        let body = &source[..source
            .find("\n#[cfg(test)]\nmod tests {")
            .expect("agent.rs has no test module")];
        let take_over = &body[body.find("async fn take_over(").unwrap()..];
        let take_over = &take_over[..take_over.find("\n}\n").unwrap()];
        let refused = take_over
            .find("if let Some(refusal) = take_over_refusal(plan) {")
            .expect("the take-over does not refuse what it cannot take over");
        let held = take_over
            .find("crate::snapshot_network::hold_the_container_start_through_a_boundary().await;")
            .expect("the take-over does not wait for a boundary");
        let waited = take_over
            .find("exec::wait_for_the_boundary_resumes(")
            .expect("a refused take-over does not wait for the resume's reply");
        let bailed = take_over
            .find("anyhow::bail!(refusal);")
            .expect("the refusal is not where it was");
        assert!(
            refused < held && held < waited && waited < bailed,
            "refused={refused} hold={held} wait={waited} bail={bailed}"
        );
    }

    /// fc-agent opens its exec server only after storage.conf names the overlay
    /// driver, storage setup has run, and the container user and podman command
    /// prefix exist.
    ///
    /// The host's health monitor runs `podman inspect` over exec from the moment
    /// the server accepts connections, two to five times before the container
    /// starts in every boot measured. A podman process that runs before
    /// storage.conf names the right driver records the wrong one in podman's
    /// database, and one that runs while podman's state is being reset fails
    /// with "attempt to write a readonly database". Overlay image mode rewrites
    /// storage.conf after exec opens, so it relies on the early write naming the
    /// same driver.
    #[test]
    fn exec_opens_after_container_storage_is_final() {
        let source = include_str!("agent.rs");
        let body = &source[..source
            .find("\n#[cfg(test)]\nmod tests {")
            .expect("agent.rs has no test module")];
        // Where exec opens for every command: the server's start, or, when it was opened
        // early for a snapshot boundary's resume alone, the end of that restriction.
        let run = &body[body.find("pub async fn run() -> Result<()> {").unwrap()..];
        let run = &run[..run.find("\n}\n").expect("run has no end")];
        let early = run
            .find("exec::serve_only_the_boundary_resume();")
            .expect("no early exec for an owed boundary");
        let early_start = run.find("start_exec_server(").unwrap();
        assert!(
            early < early_start && run[early..early_start].len() < 60,
            "the early exec server starts without its restriction"
        );
        let open = run
            .find("exec::serve_everything();")
            .expect("the early exec server is never opened for every command");
        let usual_start = open + run[open..].find("start_exec_server(").unwrap();
        assert_eq!(
            run.matches("start_exec_server(").count(),
            2,
            "a third place starts the exec server"
        );
        // An agent that starts in the middle of a snapshot boundary serves the host's
        // resume before anything that can wait behind the closed gate (the boot plan,
        // over MMDS), and starts no container until the boundary is over.
        let plan = run.find("bootplan::fetch_plan(transport, ").unwrap();
        let hold = run
            .find("crate::snapshot_network::hold_the_container_start_through_a_boundary().await;")
            .expect("the container's start does not wait for a boundary");
        let launch = run.find("container::begin_container_launch(").unwrap();
        assert!(
            early_start < plan && plan < hold && hold < launch,
            "exec={early_start} plan={plan} hold={hold} launch={launch}"
        );
        assert!(
            run.find("crate::snapshot_network::source_boundary_is_owed()")
                .unwrap()
                < early,
            "the early exec server does not depend on an owed boundary"
        );
        // An agent that takes a container over opens exec for every command only once a
        // boundary it started in is over, as a booting agent holds its container start.
        let take_over = &body[body.find("async fn take_over(").unwrap()..];
        let take_over = &take_over[..take_over.find("\n}\n").unwrap()];
        let held = take_over
            .rfind("crate::snapshot_network::hold_the_container_start_through_a_boundary().await;")
            .expect("the take-over does not wait for a boundary");
        let serve = take_over.find("exec::serve_everything();").unwrap();
        assert!(held < serve, "hold={held} serve_everything={serve}");
        assert!(
            take_over
                .find("container::restore_podman_cmd_prefix()")
                .unwrap()
                < take_over.find("start_exec_server(").unwrap(),
            "the take-over opens exec before it has podman's command prefix"
        );
        let body = run;
        let exec_opens = open.min(usual_start);
        for step in [
            "container::write_early_storage_conf()",
            "container::setup_btrfs_storage_if_available(",
            "container::create_vm_user(",
            "container::set_podman_cmd_prefix(",
        ] {
            let at = body
                .find(step)
                .unwrap_or_else(|| panic!("fc-agent no longer calls {step}"));
            assert!(
                at < exec_opens,
                "fc-agent opens its exec server before {step}. A podman command \
                 exec'd in that window runs against storage setup that has not \
                 finished."
            );
        }
    }

    /// Shutdown unmounts in reverse mount order. pmem devices mount after the extra
    /// disks, so a pmem mount point inside a disk has to go first, or the disk's
    /// unmount fails busy and a read-write disk can be left dirty.
    #[test]
    fn pmem_devices_unmount_before_the_extra_disks() {
        let source = include_str!("agent.rs");
        let body = &source[..source
            .find("\n#[cfg(test)]\nmod tests {")
            .expect("agent.rs has no test module")];
        let pmem = body
            .find("mounts::unmount_paths(&mounted_pmem_paths")
            .expect("fc-agent no longer unmounts pmem devices");
        let disks = body
            .find("mounts::unmount_disks(&mounted_disk_paths)")
            .expect("fc-agent no longer unmounts extra disks");
        assert!(
            pmem < disks,
            "fc-agent unmounts the extra disks before the pmem devices mounted after them"
        );
    }

    /// Every mount fc-agent makes before the container starts goes into the boot's mount
    /// record, and the record is checked after the last one and before the cache-ready
    /// handshake, so a pre-start snapshot never captures a covered mount.
    ///
    /// The test reads every file under fc-agent/src for code that mounts: running
    /// mount(8), a mount.<type> helper or fusermount, a mount system call through libc or
    /// nix, or a FUSE mount through a fuse_pipe:: or fuser:: path. Each function that does
    /// is listed below with the call in agent.rs that reaches it, so a new one fails this
    /// test until it is listed. Every listed call in agent.rs must pass the mount record
    /// and come before the check. Calls from other files are not checked: restore.rs
    /// remounts a restored clone's NFS shares after the check by design, because the
    /// restore reproduces the mounts the check passed.
    ///
    /// Each line that mounts must be followed by a .record( call in its function before
    /// the next line that mounts, where a function ends at the next fn line of its file.
    /// The FUSE mount in mount_vsock_reconnectable blocks for as long as the volume is
    /// mounted, so mount_fuse_volumes must record the volume after waiting for it
    /// instead. The scan cannot see a mount through an aliased import, a program name
    /// held in a constant (Command::new(CONST)), or a shell that runs mount (sh -c), and
    /// it cannot tell whether a record call is on the path a successful mount takes.
    #[test]
    fn mounts_are_checked_after_the_last_mount() {
        fn without_tests(source: &str) -> &str {
            &source[..source
                .find("\n#[cfg(test)]\nmod tests {")
                .unwrap_or(source.len())]
        }
        /// The name of the function a source line declares.
        fn function_name(line: &str) -> Option<&str> {
            let mut rest = line.trim_start();
            loop {
                let before = rest;
                for prefix in [
                    "pub(crate) ",
                    "pub(super) ",
                    "pub ",
                    "async ",
                    "unsafe ",
                    "const ",
                ] {
                    rest = rest.strip_prefix(prefix).unwrap_or(rest);
                }
                if rest == before {
                    break;
                }
            }
            rest.strip_prefix("fn ")?.split(['(', '<']).next()
        }
        /// Whether a source line mounts something.
        fn mounts_something(line: &str) -> bool {
            let program = line
                .split("Command::new(\"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .map(|program| program.rsplit('/').next().unwrap_or(program));
            program.is_some_and(|program| {
                program == "mount"
                    || program.starts_with("mount.")
                    || program.starts_with("fusermount")
            }) || [
                "libc::mount(",
                "libc::fsmount(",
                "libc::move_mount(",
                "SYS_mount",
                "SYS_fsmount",
                "SYS_move_mount",
                "nix::mount",
                "fuse_pipe::mount",
                "fuser::mount",
                "fuser::spawn_mount",
            ]
            .iter()
            .any(|call| line.contains(call))
        }
        /// The arguments of a call, from the text after its opening parenthesis.
        fn arguments(after_paren: &str) -> &str {
            let mut depth = 1;
            for (at, c) in after_paren.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return &after_paren[..at];
                        }
                    }
                    _ => {}
                }
            }
            after_paren
        }

        /// Functions that mount only in a restored clone, after the boot's check: the
        /// restore reproduces mounts the check passed (restore.rs).
        const RESTORE_ONLY: [&str; 1] = ["rebind_into_namespace"];
        let mut restore_only = Vec::new();
        let mut mounting = Vec::new();
        // Each line that mounts with no record call after it in its function before the
        // next line that mounts, as "function at file:line".
        let mut unrecorded = Vec::new();
        let mut pending = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                let mut function = None;
                // The last line that mounts in this function with no record call after it.
                let mut awaiting = None;
                for (index, line) in without_tests(&source).lines().enumerate() {
                    if let Some(name) = function_name(line) {
                        unrecorded.extend(awaiting.take());
                        function = Some(name.to_string());
                    }
                    if line.trim_start().starts_with("//") {
                        continue;
                    }
                    if mounts_something(line) {
                        let name = function.clone().unwrap_or_else(|| {
                            panic!("a mount outside any function in {}", path.display())
                        });
                        // Restore-only: checked below, never reached from a boot.
                        if RESTORE_ONLY.contains(&name.as_str()) {
                            restore_only.push(name);
                            continue;
                        }
                        unrecorded.extend(awaiting.take());
                        // This FUSE mount blocks on the thread start_fuse_mount starts for
                        // as long as the volume is mounted, so mount_fuse_volumes records
                        // the volume once it is ready (checked below).
                        if name != "mount_vsock_reconnectable" {
                            awaiting = Some(format!("{name} at {}:{}", path.display(), index + 1));
                        }
                        mounting.push(name);
                    } else if line.contains(".record(") {
                        awaiting = None;
                    }
                }
                unrecorded.extend(awaiting);
            }
        }
        assert!(
            unrecorded.is_empty(),
            "no .record( call follows these mounts in their function before the next mount, \
             so the check after the last mount cannot see them: {unrecorded:?}"
        );
        let fuse = include_str!("mounts.rs");
        let fuse = &fuse[fuse
            .find("pub fn mount_fuse_volumes(")
            .expect("mounts.rs no longer has mount_fuse_volumes")..];
        let fuse = &fuse[..fuse.find("\n}\n").expect("mount_fuse_volumes has no end")];
        let ready = fuse
            .find("wait_for_fuse_mount(")
            .expect("mount_fuse_volumes no longer waits for each volume's mount");
        assert!(
            fuse[ready..].contains(".record("),
            "mount_fuse_volumes does not record a FUSE volume once its mount is ready"
        );
        mounting.sort();
        mounting.dedup();

        // Each function that mounts, and the call in agent.rs that reaches it.
        let reached_by = [
            ("mount_extra_disks", "mounts::mount_extra_disks("),
            ("mount_nfs_shares", "mounts::mount_nfs_shares("),
            ("mount_overlay_image", "container::mount_overlay_image("),
            // mount_pmem_device runs inside mount_pmem_devices.
            ("mount_pmem_device", "mounts::mount_pmem_devices("),
            // In fuse/mod.rs, run on the thread start_fuse_mount starts for each volume.
            ("mount_vsock_reconnectable", "mounts::mount_fuse_volumes("),
            (
                "setup_btrfs_storage_if_available",
                "container::setup_btrfs_storage_if_available(",
            ),
        ];
        assert_eq!(
            mounting,
            reached_by.map(|(function, _)| function),
            "the functions that mount changed: list each with the agent.rs call that reaches it"
        );

        restore_only.sort();
        restore_only.dedup();
        assert_eq!(
            restore_only, RESTORE_ONLY,
            "a restore-only mount function is gone"
        );
        for function in RESTORE_ONLY {
            let call = format!("mounts::{function}(");
            assert!(
                !without_tests(include_str!("agent.rs")).contains(&call),
                "agent.rs calls the restore-only {function}"
            );
            assert!(
                without_tests(include_str!("restore.rs")).contains(&call),
                "restore.rs no longer calls {function}"
            );
        }

        let body = without_tests(include_str!("agent.rs"));
        let check = body
            .find(".check_none_covered()")
            .expect("fc-agent no longer checks that no mount covers an earlier one");
        for (_, call) in reached_by {
            let calls: Vec<usize> = body.match_indices(call).map(|(at, _)| at).collect();
            assert!(!calls.is_empty(), "agent.rs does not call {call}");
            for at in calls {
                assert!(
                    arguments(&body[at + call.len()..]).contains("&mut mount_record"),
                    "agent.rs calls {call} without the mount record, so the check after the \
                     last mount cannot see what it mounts"
                );
                assert!(
                    at < check,
                    "agent.rs calls {call} after it checks that no mount covers an earlier \
                     one, so that mount can cover one unseen"
                );
            }
        }

        let handshake = body
            .find("container::notify_cache_ready_and_wait(")
            .expect("fc-agent no longer sends the cache-ready handshake");
        assert!(
            check < handshake,
            "fc-agent checks the mounts after the cache-ready handshake, so the pre-start \
             snapshot can capture a covered mount"
        );
    }

    /// Every time source chronyd gets reaches it over NTP, which the snapshot gate's
    /// OUTPUT rule rejects (`snapshot_network::gate_chain_rules`). A reference clock
    /// such as the KVM PTP device needs no network, so a restored clone's chronyd
    /// could read it between the resume and the restore's own clock step and jump
    /// the clock while egress is still gated.
    #[test]
    fn chronyd_gets_no_time_source_the_snapshot_gate_cannot_hold() {
        let source = include_str!("agent.rs");
        let start = source.find("async fn start_chronyd(").unwrap();
        let end = source[start..].find("\n}\n").unwrap() + start;
        let body = &source[start..end];
        assert!(
            body.contains("server {addr} iburst") && !body.contains("refclock"),
            "start_chronyd must give chronyd NTP sources only"
        );
    }

    /// chronyd refuses to start while its pid file names a PID for which
    /// `getsid()` succeeds (`check_pidfile` in chrony 4.5's main.c; the guest's
    /// chronyd imports `getsid` and no `kill`). This mirrors that check.
    fn chronyd_refuses_to_start(pidfile: &std::path::Path) -> bool {
        let Ok(content) = std::fs::read_to_string(pidfile) else {
            return false;
        };
        let Ok(pid) = content.trim().parse::<libc::pid_t>() else {
            return false;
        };
        // SAFETY: getsid takes a pid and has no other preconditions.
        unsafe { libc::getsid(pid) >= 0 }
    }

    /// A chronyd ended with SIGKILL leaves its pid file, and its pidfd reads as
    /// exited while the process is still a zombie: chronyd daemonizes, so its
    /// parent is PID 1, which reaps it whenever systemd gets to it. `getsid()`
    /// succeeds on a zombie, so a successor started in that window refused with
    /// "Another chronyd may already be running", and a restored VM ran no chronyd
    /// at all. The test holds its own child unreaped to keep the window open.
    #[tokio::test]
    async fn a_killed_chronyd_does_not_stop_its_successor_while_it_is_a_zombie() {
        let source = include_str!("agent.rs");
        let body = &source[..source
            .find("\n#[cfg(test)]\nmod tests {")
            .expect("agent.rs has no test module")];
        for caller in [
            "\nasync fn kill_chronyds_for_restore(",
            "\nasync fn stop_running_chronyd(",
        ] {
            let start = body.find(caller).expect(caller);
            let end = body[start..].find("\n}\n").unwrap() + start;
            assert!(
                body[start..end].contains("end_chronyds(\n        running_chronyd_pids(),")
                    && body[start..end].contains("std::path::Path::new(CHRONYD_PIDFILE)"),
                "{caller} must end chronyd through end_chronyds with chronyd's pid file"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("chronyd.pid");
        let mut daemon = std::process::Command::new("sleep")
            .arg("1000")
            .spawn()
            .expect("spawning a stand-in daemon");
        let pid = daemon.id() as libc::pid_t;
        std::fs::write(&pidfile, format!("{pid}\n")).unwrap();

        let survivors = super::end_chronyds(vec![pid], &[libc::SIGKILL], &pidfile).await;
        assert!(
            survivors.is_empty(),
            "SIGKILL did not end {pid}: {survivors:?}"
        );
        // SAFETY: getsid takes a pid and has no other preconditions.
        assert!(
            unsafe { libc::getsid(pid) } >= 0,
            "the killed stand-in must still be an unreaped zombie here, or this test \
             does not reach the window"
        );
        assert!(
            !chronyd_refuses_to_start(&pidfile),
            "a chronyd started now would refuse: {} still names the zombie {pid}",
            pidfile.display()
        );
        daemon.wait().unwrap();

        // A pid file naming a process that was not ended is left alone.
        std::fs::write(&pidfile, format!("{}\n", std::process::id())).unwrap();
        super::end_chronyds(Vec::new(), &[libc::SIGKILL], &pidfile).await;
        assert!(
            pidfile.exists(),
            "removed the pid file of a process it did not end"
        );
    }

    /// One step of [`super::ChronydSystem`], as [`FakeChronyd`] records it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Step {
        WriteConfig,
        StopBegan,
        StopEnded,
        KillForRestore,
        Spawn,
        Forget,
        MeasureAgain,
    }

    /// A [`super::ChronydSystem`] that records its steps, and whose stop of
    /// systemd's unit is held open until the test releases it: the boot's
    /// `systemctl stop chrony` took 20 s in a guest whose systemd chronyd was
    /// waiting on a DNS lookup (#1937).
    #[derive(Default)]
    struct FakeChronyd {
        steps: std::sync::Mutex<Vec<Step>>,
        stop_entered: tokio::sync::Notify,
        stop_released: tokio::sync::Notify,
        /// How many more commands to drop its measurements the daemon answers.
        forgets: std::sync::atomic::AtomicUsize,
        /// The sources the daemon has an address for.
        sources: Option<usize>,
    }

    impl FakeChronyd {
        fn record(&self, step: Step) {
            self.steps.lock().unwrap().push(step);
        }

        fn steps(&self) -> Vec<Step> {
            self.steps.lock().unwrap().clone()
        }
    }

    impl super::ChronydSystem for FakeChronyd {
        async fn write_config(&self, _config: &str) -> std::io::Result<()> {
            self.record(Step::WriteConfig);
            Ok(())
        }

        async fn stop_systemd_chronyd(&self) {
            self.record(Step::StopBegan);
            self.stop_entered.notify_one();
            self.stop_released.notified().await;
            self.record(Step::StopEnded);
        }

        async fn kill_chronyds_for_restore(&self) {
            self.record(Step::KillForRestore);
        }

        async fn spawn_chronyd(&self) -> bool {
            self.record(Step::Spawn);
            true
        }

        async fn forget_measurements(&self) -> bool {
            self.record(Step::Forget);
            use std::sync::atomic::Ordering::SeqCst;
            self.forgets
                .try_update(SeqCst, SeqCst, |left| left.checked_sub(1))
                .is_ok()
        }

        async fn measure_again(&self, _named_sources: bool) -> Option<usize> {
            self.record(Step::MeasureAgain);
            self.sources
        }
    }

    /// A restore that lands while the boot is stopping systemd's chronyd retires
    /// the daemons at once instead of waiting for the stop, and the clone still
    /// ends with one daemon: the restore's, started after systemd's unit is
    /// stopped, and none from the boot. On main the restore waited for the whole
    /// stop, 17 to 19.6 s of every first restore's clock phase (#1937).
    #[tokio::test(start_paused = true)]
    async fn a_restore_does_not_wait_for_the_boot_to_stop_systemds_chronyd() {
        let system = std::sync::Arc::new(FakeChronyd::default());
        let lifecycle = std::sync::Arc::new(super::ChronydLifecycle::new());
        let boot = tokio::spawn({
            let (system, lifecycle) = (system.clone(), lifecycle.clone());
            async move { lifecycle.boot_swap(&*system, "config", false).await }
        });
        system.stop_entered.notified().await;

        let retired = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            lifecycle.retire_for_restore(&*system, false),
        )
        .await
        .expect("the restore waited for the boot's stop of systemd's chronyd");
        // The restore steps the clock here.
        let restart = tokio::spawn({
            let (system, lifecycle) = (system.clone(), lifecycle.clone());
            async move {
                lifecycle
                    .resume_after_restore(&*system, retired, "test")
                    .await
            }
        });
        tokio::task::yield_now().await;
        assert_eq!(
            system.steps(),
            [Step::WriteConfig, Step::StopBegan, Step::KillForRestore],
            "a daemon was started while systemd's unit was still being stopped"
        );

        system.stop_released.notify_one();
        assert!(
            !boot.await.unwrap(),
            "the boot started a daemon after a restore took the swap over"
        );
        assert_eq!(
            restart.await.unwrap(),
            super::Resumed::Started,
            "the restore started no daemon"
        );
        assert_eq!(
            system.steps(),
            [
                Step::WriteConfig,
                Step::StopBegan,
                Step::KillForRestore,
                Step::StopEnded,
                Step::Spawn
            ]
        );
    }

    /// The steps of one restore, the clock's step marked by its place between the halves,
    /// in a guest whose boot had started the daemon.
    async fn steps_of_a_restore(
        forgets: usize,
        sources: Option<usize>,
    ) -> (Vec<Step>, super::Resumed) {
        let system = FakeChronyd {
            forgets: forgets.into(),
            sources,
            ..Default::default()
        };
        system.stop_released.notify_one();
        let lifecycle = super::ChronydLifecycle::new();
        assert!(lifecycle.boot_swap(&system, "config", false).await);
        system.steps.lock().unwrap().clear();
        let mut retired = lifecycle.retire_for_restore(&system, false).await;
        // The restore steps the clock here.
        lifecycle.clock_stepped(&system, &mut retired).await;
        let resumed = lifecycle
            .resume_after_restore(&system, retired, "test")
            .await;
        (system.steps(), resumed)
    }

    /// A restore keeps the daemon the boot started, and has it drop what it measured on both
    /// sides of the clock step: before, or chronyd takes the step for time in which its
    /// correction ran; after, or a measurement that spans the step counts.
    #[tokio::test]
    async fn a_restore_keeps_the_agents_chronyd_and_resets_it_around_the_clock_step() {
        assert_eq!(
            steps_of_a_restore(2, Some(4)).await,
            (
                vec![Step::Forget, Step::Forget, Step::MeasureAgain],
                super::Resumed::Kept(4)
            )
        );
    }

    /// A restore that holds the wall clock ends the daemon without asking whether it can be
    /// kept, and a boot that had yet to start one starts none. The next restore that holds
    /// nothing starts one.
    ///
    /// RED BEFORE THE FIX: the daemon was asked to drop its measurements and kept, and the
    /// boot started one.
    #[tokio::test]
    async fn a_restore_that_holds_the_clock_leaves_no_chronyd() {
        use Step::{KillForRestore, Spawn, StopBegan, StopEnded, WriteConfig};
        let system = FakeChronyd {
            forgets: 9.into(),
            sources: Some(4),
            ..Default::default()
        };
        system.stop_released.notify_one();
        let lifecycle = super::ChronydLifecycle::new();
        assert!(lifecycle.boot_swap(&system, "config", false).await);
        system.steps.lock().unwrap().clear();
        drop(lifecycle.retire_for_restore(&system, true).await);
        assert_eq!(system.steps(), [KillForRestore]);

        // The snapshot was taken before its boot came to chronyd.
        system.steps.lock().unwrap().clear();
        system.stop_released.notify_one();
        let lifecycle = super::ChronydLifecycle::new();
        drop(lifecycle.retire_for_restore(&system, true).await);
        assert!(!lifecycle.boot_swap(&system, "config", false).await);
        assert_eq!(
            system.steps(),
            [KillForRestore, WriteConfig, StopBegan, StopEnded]
        );

        system.steps.lock().unwrap().clear();
        let retired = lifecycle.retire_for_restore(&system, false).await;
        let resumed = lifecycle
            .resume_after_restore(&system, retired, "test")
            .await;
        assert_eq!(resumed, super::Resumed::Started);
        assert_eq!(system.steps(), [KillForRestore, Spawn]);
    }

    /// A daemon that does not answer at any of the three points, or that has no source to
    /// measure, is killed and a new one started.
    #[tokio::test]
    async fn a_chronyd_that_cannot_be_kept_is_replaced() {
        use Step::{Forget, KillForRestore, MeasureAgain, Spawn};
        for (forgets, steps) in [
            (0, vec![Forget, KillForRestore, Spawn]),
            (1, vec![Forget, Forget, KillForRestore, Spawn]),
            (2, vec![Forget, Forget, MeasureAgain, KillForRestore, Spawn]),
        ] {
            assert_eq!(
                steps_of_a_restore(forgets, None).await,
                (steps, super::Resumed::Started)
            );
        }
    }

    /// A clone of a clone taken while the first restore's restart waited for the
    /// boot's stop: both restarts wait, and only the later restore starts a
    /// daemon, so the clone ends with one.
    #[tokio::test(start_paused = true)]
    async fn only_the_latest_restore_starts_chronyd_after_the_boot_stops_systemds() {
        let system = std::sync::Arc::new(FakeChronyd::default());
        let lifecycle = std::sync::Arc::new(super::ChronydLifecycle::new());
        let boot = tokio::spawn({
            let (system, lifecycle) = (system.clone(), lifecycle.clone());
            async move { lifecycle.boot_swap(&*system, "config", false).await }
        });
        system.stop_entered.notified().await;

        let mut restarts = Vec::new();
        for _ in 0..2 {
            let retired = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                lifecycle.retire_for_restore(&*system, false),
            )
            .await
            .expect("the restore waited for the boot's stop of systemd's chronyd");
            restarts.push(tokio::spawn({
                let (system, lifecycle) = (system.clone(), lifecycle.clone());
                async move {
                    lifecycle
                        .resume_after_restore(&*system, retired, "test")
                        .await
                }
            }));
        }

        system.stop_released.notify_one();
        assert!(!boot.await.unwrap(), "the boot started a daemon");
        let mut started = Vec::new();
        for restart in restarts {
            started.push(restart.await.unwrap());
        }
        assert_eq!(
            started,
            [super::Resumed::NotStarted, super::Resumed::Started],
            "the earlier restore started a daemon"
        );
        assert_eq!(
            system.steps(),
            [
                Step::WriteConfig,
                Step::StopBegan,
                Step::KillForRestore,
                Step::KillForRestore,
                Step::StopEnded,
                Step::Spawn
            ]
        );
    }
}

/// The sysctls fc-agent sets in every guest, plus, in a guest booted with the nested
/// profile (`kvm-arm.mode=nested`), `net.ipv4.tcp_min_tso_segs=44`.
///
/// net.ipv4.ip_unprivileged_port_start=0: with --user the container runs as a
/// non-root user but needs to bind port 80; the VM is single-tenant, so this is safe.
///
/// tcp_min_tso_segs: TCP sizes each TSO segment from its pacing rate, with a floor of
/// this many MSS (2 by default). A sender whose every virtio-net kick costs a nested
/// exit is slow, so its segments are a packet or two and it pays an exit per packet:
/// an L3 guest moved about 1 KB per exit and 15 Mbit/s out on a 7.3.3 host, at about
/// 1,350 exits a second whatever it sent (#659). With 44 (one 64 KiB segment) the
/// same exit rate carried about 5 KB each and 55 Mbit/s.
fn guest_sysctls(cmdline: &str) -> Vec<&'static str> {
    let mut sysctls = vec![
        "fs.file-max=2097152",
        "fs.nr_open=2097152",
        "net.ipv4.ip_unprivileged_port_start=0",
        "kernel.threads-max=4194304",
        "net.core.somaxconn=65535",
    ];
    if cmdline
        .split_whitespace()
        .any(|arg| arg == "kvm-arm.mode=nested")
    {
        sysctls.push("net.ipv4.tcp_min_tso_segs=44");
    }
    sysctls
}

#[cfg(test)]
mod proactive_compaction_tests {
    /// The boot records the kernel's huge page mode, and with it turns proactive
    /// compaction off for a guest without transparent huge pages, before it offers its
    /// pre-start snapshot: that snapshot's clones carry no compaction pass either.
    ///
    /// RED BEFORE THE FIX: `record_boot_default` did not touch the compaction knob
    /// (`thp::tests::a_guest_without_huge_pages_does_not_compact_ahead_of_demand`).
    #[test]
    fn the_boot_mode_is_recorded_before_any_snapshot_of_the_guest() {
        let source = include_str!("agent.rs");
        assert_eq!(record_precedes_snapshot(source), Ok(()));
        // The check reads `run` alone. It read on to the end of the file before, where
        // this module's own text holds both needles: a `run` that no longer offered the
        // snapshot, or no longer recorded the mode ahead of it, still passed.
        let offer = "container::notify_cache_ready_and_wait(&facts.digest, &restore_flag)";
        let code = &source[..source.find("\n#[cfg(test)]").unwrap()];
        assert!(
            code.contains(offer),
            "run no longer offers the snapshot this way"
        );
        let without_offer = source.replacen(offer, "Ok::<(), anyhow::Error>(())", 1);
        assert_eq!(
            record_precedes_snapshot(&without_offer),
            Err("the boot no longer offers the pre-start snapshot".to_string())
        );
        let record = "    thp::record_boot_default();\n";
        let unrecorded = source.replacen(record, "", 1);
        assert_eq!(
            record_precedes_snapshot(&unrecorded),
            Err("the boot no longer records the huge page mode".to_string())
        );
        let late = unrecorded.replacen(offer, &format!("{offer};\n{record}"), 1);
        assert!(record_precedes_snapshot(&late)
            .unwrap_err()
            .starts_with("the huge page mode is recorded after the snapshot is offered"));
    }

    /// Whether `run` in `source` records the boot mode before it offers the pre-start
    /// snapshot.
    fn record_precedes_snapshot(source: &str) -> Result<(), String> {
        let run = &source[source
            .find("pub async fn run() -> Result<()> {")
            .ok_or("no run")?..];
        let run = &run[..run.find("\n}\n").ok_or("run does not end")?];
        let record = run
            .find("thp::record_boot_default();")
            .ok_or("the boot no longer records the huge page mode")?;
        let snapshot = run
            .find("container::notify_cache_ready_and_wait(")
            .ok_or("the boot no longer offers the pre-start snapshot")?;
        if record < snapshot {
            Ok(())
        } else {
            Err(format!(
                "the huge page mode is recorded after the snapshot is offered: record={record} snapshot={snapshot}"
            ))
        }
    }
}

#[cfg(test)]
mod guest_sysctl_tests {
    use super::guest_sysctls;

    #[test]
    fn a_nested_guest_sends_full_size_tso_segments() {
        let nested = guest_sysctls("console=ttyS0 kvm-arm.mode=nested numa=off arm64.nv2");
        assert!(
            nested.contains(&"net.ipv4.tcp_min_tso_segs=44"),
            "a nested-profile guest must raise tcp_min_tso_segs, or a slow sender pays a \
             nested exit per packet: {nested:?}"
        );
        let default = guest_sysctls("console=ttyS0 reboot=k panic=1");
        assert!(
            !default
                .iter()
                .any(|s| s.starts_with("net.ipv4.tcp_min_tso_segs")),
            "only nested-profile guests change TSO sizing: {default:?}"
        );
    }
}
