// fc-agent's own `eprintln!`: each line is one write, so a line reaches the console whole
// (see `console::write_line`). Defined before every module so it replaces std's throughout
// the crate. fc-agent prints nothing to stdout.
macro_rules! eprintln {
    () => {
        $crate::console::eprint_line(format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::console::eprint_line(format_args!($($arg)*))
    };
}

mod agent;
mod bootplan;
mod chronyd;
mod console;
mod container;
mod container_dns;
mod exec;
mod exec_record;
mod fdstore;
mod flock;
mod fuse;
mod gpu;
mod gpu_park;
mod healthcheck;
mod lock_test;
mod mmds;
mod mounts;
mod netlink;
mod network;
mod nftables;
mod output;
mod payload_freeze;
mod prepare_steps;
mod proxy;
mod ready;
mod relay_socket;
mod restore;
mod restore_nudge;
mod restore_warmup;
mod retired_address;
mod snapshot_flush;
mod snapshot_network;
mod system;
mod thp;
mod tty;
mod types;
mod udev;
mod vitals;
mod vsock;

use std::fmt;

use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::EnvFilter;

/// Format tracing events as `[fc-agent] message`: no timestamp or target, and no level
/// below ERROR.
///
/// The host reads these lines from Firecracker's serial console and adds its own
/// timestamp and level. Including `[fc-agent]` ensures the host logs them at INFO
/// (the host checks `contains("fc-agent")` to distinguish important lines).
///
/// An ERROR event is `[fc-agent] ERROR: message`, the form of fc-agent's own error
/// lines: the console writer puts such a line on the console at once during a restore
/// (`console::classify`), and the host logs it at WARN. WARN events keep the plain form:
/// the FUSE client logs at WARN that its connection was reset, which every restore of a
/// VM with a `--map` volume does.
struct FcAgentFormat;

impl<S, N> FormatEvent<S, N> for FcAgentFormat
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> fmt::Result {
        write!(writer, "{}", event_prefix(event.metadata().level()))?;
        ctx.format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// What a tracing event's console line starts with (see [`FcAgentFormat`]).
fn event_prefix(level: &tracing::Level) -> &'static str {
    if *level == tracing::Level::ERROR {
        "[fc-agent] ERROR: "
    } else {
        "[fc-agent] "
    }
}

/// The exit status of a boundary one-shot that was refused because a restore is under
/// way in the guest: the gate is the restore's. The host reads it
/// (`ONE_SHOT_REFUSED_EXIT` in src/commands/common.rs) and does not try again.
const REFUSED_EXIT: i32 = 3;

/// The exit status of a resume that was refused because its token is not the one of the
/// boundary owed in this guest (#2159). The gate may be this source's own, and closed:
/// the host keeps its record of it (`ONE_SHOT_STALE_EXIT` in src/commands/common.rs).
const STALE_RESUME_EXIT: i32 = 5;

/// The status a boundary one-shot that failed exits with.
fn failed_one_shot_exit(error: &anyhow::Error) -> i32 {
    if error
        .downcast_ref::<snapshot_network::RestoreUnderWay>()
        .is_some()
    {
        REFUSED_EXIT
    } else if error
        .downcast_ref::<snapshot_network::StaleResume>()
        .is_some()
    {
        STALE_RESUME_EXIT
    } else {
        1
    }
}

/// The status of a resume that opened the gate: 0, or `OPEN_UNCLEAN_EXIT` when the
/// manifest or the mark could not be removed afterwards. None when the gate is not open.
fn open_gate_exit(resumed: &snapshot_network::SourceResume) -> Option<i32> {
    resumed.gate_open.then(|| {
        if resumed.result.is_ok() {
            0
        } else {
            OPEN_UNCLEAN_EXIT
        }
    })
}

/// The exit status of a resume that opened the gate and then could not retire the
/// manifest or the `owed` mark. The gate is open and the source is back in service; the
/// host must not record it closed (`ONE_SHOT_OPEN_UNCLEAN_EXIT` in
/// src/commands/common.rs).
const OPEN_UNCLEAN_EXIT: i32 = 4;

#[tokio::main]
async fn main() {
    // `fc-agent --notify-reboot`: a one-shot invoked by the systemd system-shutdown
    // hook when the shutdown verb is "reboot". It sends a single vsock message to the
    // host so the host relaunches the VM in place (disk-only-clone semantics) instead
    // of treating the firecracker exit as termination. Must be fast and side-effect
    // free (it runs late in shutdown after services are stopped), so it short-circuits
    // before any of the normal agent setup.
    if std::env::args().any(|a| a == "--notify-reboot") {
        let ok = vsock::notify_reboot();
        std::process::exit(if ok { 0 } else { 1 });
    }

    // `fc-agent --sync-filesystems <mount point>...`: the snapshot prepare's page cache
    // write-back, run as a child the prepare can leave behind past its budget
    // (snapshot_flush). Prints what it did and exits.
    if std::env::args().nth(1).as_deref() == Some(snapshot_flush::SYNC_FILESYSTEMS_ARG) {
        let points: Vec<String> = std::env::args().skip(2).collect();
        let report = snapshot_flush::print_flushed(&snapshot_flush::sync_filesystems(&points));
        let mut stdout = std::io::stdout().lock();
        let written = std::io::Write::write_all(&mut stdout, report.as_bytes())
            .and_then(|()| std::io::Write::flush(&mut stdout));
        std::process::exit(if written.is_ok() { 0 } else { 1 });
    }

    // Snapshot network boundary one-shots are invoked by the host immediately
    // around the VMM pause/save/resume transaction. They must not start the
    // long-running agent a second time, and any failure must be visible in the
    // exec exit status so snapshot creation fails closed.
    let one_shot = std::env::args().nth(1);
    let one_shot_result = match one_shot.as_deref() {
        Some("--prepare-snapshot-network") => {
            // The prepare freezes the container itself, once it has refused a guest whose
            // restore is under way and before it closes the gate: frozen, the container
            // opens no socket and faults no page while the boundary closes, and a
            // restored clone starts with it frozen (payload_freeze). A prepare that froze
            // and then failed thaws it again when the gate is open again, as the resume
            // does: the host resumes the source on its own when the prepare fails. One
            // that was refused froze nothing and thaws nothing, because the freeze it
            // would undo is a restore's.
            let args: Vec<String> = std::env::args().collect();
            Some(match snapshot_network::boundary_token(&args) {
                Err(error) => Err(error),
                // Refused before anything changes: this guest's agent took its container
                // over and lacks the boot's state a restore needs (#2158).
                Ok(_)
                    if container::taken_over(std::path::Path::new(container::TAKEN_OVER_MARK)) =>
                {
                    Err(anyhow::anyhow!(
                        "this guest's agent took its container over after the agent that \
                         launched it died, and a snapshot of it would not restore correctly; \
                         restart the VM to snapshot it"
                    ))
                }
                Ok(token) => {
                    prepare_steps::begin();
                    // While the guest's network is still open, and bounded (udev).
                    let retire_workers =
                        args.iter().any(|arg| arg == udev::RETIRE_UDEV_WORKERS_ARG);
                    if retire_workers {
                        if let Err(error) =
                            tokio::task::spawn_blocking(udev::retire_idle_workers).await
                        {
                            eprintln!("[fc-agent] retiring udevd's workers panicked: {error}");
                        }
                        prepare_steps::done("udev_workers");
                    }
                    // Read the files a restored clone execs into the page cache first, and
                    // to the end, so the snapshot holds them and the gated period is not
                    // longer for it (restore_warmup). It cannot fail the prepare.
                    if let Err(error) =
                        tokio::task::spawn_blocking(restore_warmup::warm_restore_files).await
                    {
                        eprintln!("[fc-agent] restore warm-up did not finish: {error}");
                    }
                    prepare_steps::done("warm_up");
                    if retire_workers {
                        if let Err(error) =
                            tokio::task::spawn_blocking(udev::wait_for_the_frees).await
                        {
                            eprintln!("[fc-agent] waiting for RCU callbacks panicked: {error}");
                        }
                        prepare_steps::done("rcu_callbacks");
                    }
                    snapshot_network::prepare_snapshot_network(token, payload_freeze::freeze)
                        .await
                        .map_err(|failure| {
                            if failure.thaw {
                                payload_freeze::thaw();
                            }
                            failure.error
                        })
                }
            })
        }
        Some("--resume-snapshot-network") => {
            let args: Vec<String> = std::env::args().collect();
            Some(match snapshot_network::boundary_token(&args) {
                Err(error) => Err(error),
                Ok(token) => {
                    let resumed = snapshot_network::resume_source_network(
                        snapshot_network::resume_host_time(&args),
                        token,
                    )
                    .await;
                    // Only behind an open gate. A resume that could not open it, or that
                    // was another snapshot's, leaves the boundary owed and the container
                    // frozen for the resume that does.
                    if resumed.gate_open {
                        payload_freeze::thaw();
                    }
                    if let (Some(OPEN_UNCLEAN_EXIT), Err(error)) =
                        (open_gate_exit(&resumed), &resumed.result)
                    {
                        eprintln!(
                            "[fc-agent] the gate is open, and the boundary's manifest or mark \
                             could not be removed: {error:#}"
                        );
                        std::process::exit(OPEN_UNCLEAN_EXIT);
                    }
                    resumed.result
                }
            })
        }
        _ => None,
    };
    if let Some(result) = one_shot_result {
        if let Err(error) = result {
            eprintln!("[fc-agent] snapshot network boundary failed: {error:#}");
            // The host does not run a refused one-shot again.
            std::process::exit(failed_one_shot_exit(&error));
        }
        return;
    }

    // Warm GPU snapshot one-shots, invoked by the host around a `snapshot create
    // --gpu-warm` (gpu_park.rs). Failure is the exit status, so the host stops.
    // They run podman (the container's GPU hook) as the container's user, whose
    // context the agent set up and recorded.
    let gpu_result = match one_shot.as_deref() {
        // The host passes its create's token as the next argument.
        Some("--gpu-park") => Some(match container::restore_podman_cmd_prefix() {
            Ok(()) => gpu_park::park(std::env::args().nth(2).as_deref())
                .await
                .map(|_| ()),
            Err(e) => Err(e),
        }),
        Some("--gpu-unpark") => Some(match container::restore_podman_cmd_prefix() {
            Ok(()) => gpu_park::unpark_source(std::env::args().nth(2).as_deref()).await,
            Err(e) => Err(e),
        }),
        _ => None,
    };
    if let Some(result) = gpu_result {
        if let Err(error) = result {
            eprintln!(
                "[fc-agent] {} failed: {error:#}",
                one_shot.unwrap_or_default()
            );
            std::process::exit(1);
        }
        return;
    }

    // What systemd passed this agent (its descriptor store, where to notify it), taken out
    // of the environment before anything starts a process that would inherit it (#2305).
    fdstore::init();

    // Use a non-blocking writer for stderr so that log writes never block the
    // tokio runtime. Without this, heavy FUSE traffic generates thousands of
    // INFO messages/sec which synchronously write to the serial console (virtio),
    // starving the async output handler that drains the container's stdout pipe.
    // The container's entrypoint then deadlocks on pipe write.
    let (non_blocking, _guard) = tracing_appender::non_blocking(std::io::stderr());

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("fc_agent=info,warn")),
        )
        .event_format(FcAgentFormat)
        .with_writer(non_blocking)
        .init();

    eprintln!("[fc-agent] starting");

    // A receive barrier that was killed with `rcu_expedited` on (#2141).
    snapshot_network::put_back_rcu_expedited_after_a_kill();

    // Thaws a snapshot boundary's container freeze whose deadline passed with no thaw: a
    // resume that never reached the guest, an fcvm that died mid-snapshot (payload_freeze).
    payload_freeze::spawn_watchdog();

    // Arm guest failpoints from the kernel cmdline: fcvm forwards the host env
    // FCVM_GUEST_FAILPOINT as `fcvm_failpoint=<spec>` (the fuse_trace_rate
    // pattern) because fc-agent cannot read host env. Guest specs take sleep and
    // burn; block_until_file is host-only, rejected by fcvm before boot.
    if let Ok(cmdline) = std::fs::read_to_string("/proc/cmdline") {
        if let Some(spec) = cmdline
            .split_whitespace()
            .find_map(|part| part.strip_prefix("fcvm_failpoint="))
        {
            failpoint::arm_from_str(spec);
        }
    }

    if let Err(e) = agent::run().await {
        eprintln!("[fc-agent] ==========================================");
        eprintln!("[fc-agent] FATAL ERROR: Container failed to start");
        eprintln!("{}", fatal_error_line(&e));
        // Guest resources at the instant of failure. Without this the host sees
        // only podman's one-liner, and issue #841 showed where that leads: two
        // occurrences of `conmon bytes ""` with no way to tell an out-of-memory
        // guest from a full /run tmpfs from PTY exhaustion.
        eprintln!("[fc-agent] VITALS guest begin (container failed to start)");
        eprint!(
            "{}",
            crate::vitals::snapshot_bounded(std::time::Duration::from_secs(3))
        );
        eprintln!("[fc-agent] VITALS guest end");
        eprintln!("[fc-agent] ==========================================");
        vsock::notify_container_exit(1);
        system::shutdown_vm(1).await;
    }
}

/// The console line that says why the agent failed, with every cause on it.
///
/// fcvm logs a console line from the agent at INFO only when it carries the
/// `[fc-agent]` prefix (console_line_is_important in src/utils.rs). anyhow's `{:?}` puts
/// each cause on a line of its own under "Caused by:", without the prefix, so
/// the host showed the outermost context and nothing of what went wrong.
fn fatal_error_line(error: &anyhow::Error) -> String {
    let chain = format!("{error:#}");
    let chain: Vec<&str> = chain
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    format!("[fc-agent] Error: {}", chain.join(" "))
}

#[cfg(test)]
mod tests {
    /// The container is frozen by the boundary's prepare and thawed when a prepare that
    /// froze it fails with the gate open again and when the source's resume has opened
    /// the gate; a restored clone
    /// thaws it before publication (payload_freeze). A freeze with no thaw on one of those
    /// paths would leave the container stopped, so each is pinned.
    ///
    /// Two ways out thaw nothing, on purpose. A prepare that was refused because a
    /// restore is under way froze nothing: the freeze it would undo is the restore's
    /// (#2138). A resume that could not open the gate leaves the container frozen for the
    /// resume that does (#2142).
    /// The prepare reads the restore's files through, and waits for that, before it calls the
    /// network prepare: before the freeze, the gate and the cookie dump, and so before the
    /// host pauses the VM, which it does only once the prepare has returned.
    #[test]
    fn the_restore_warm_up_finishes_before_the_prepare_closes_the_gate() {
        let main = include_str!("main.rs");
        let main = &main[..main.find("#[cfg(test)]\nmod tests {").unwrap()];
        let squeezed: String = main.split_whitespace().collect();
        let prepare = squeezed
            .find("Some(\"--prepare-snapshot-network\")=>{")
            .expect("no prepare one-shot");
        let arm = &squeezed[prepare..];
        let warm = arm
            .find("tokio::task::spawn_blocking(restore_warmup::warm_restore_files).await")
            .expect("the prepare does not run the restore warm-up to the end");
        let network = arm
            .find("snapshot_network::prepare_snapshot_network(token,")
            .expect("no network prepare");
        assert!(
            warm < network,
            "warm-up at {warm}, network prepare at {network}"
        );
    }

    #[test]
    fn the_container_is_frozen_across_the_boundary_and_thawed_on_every_way_out() {
        let main = include_str!("main.rs");
        let main = &main[..main.find("#[cfg(test)]\nmod tests {").unwrap()];
        let squeezed: String = main.split_whitespace().collect();
        let prepare = squeezed
            .find("Some(\"--prepare-snapshot-network\")=>{")
            .expect("no prepare one-shot");
        let freeze = squeezed[prepare..].contains(
            "snapshot_network::prepare_snapshot_network(token,payload_freeze::freeze).await\
             .map_err(|failure|{iffailure.thaw{payload_freeze::thaw();}failure.error})",
        );
        assert!(
            freeze,
            "the prepare is not handed the freeze, or does not thaw exactly when it is told to"
        );
        assert!(
            squeezed.contains("ifresumed.gate_open{payload_freeze::thaw();}iflet(Some(OPEN_UNCLEAN_EXIT),Err(error))=(open_gate_exit(&resumed),&resumed.result){")
                && squeezed.contains("std::process::exit(OPEN_UNCLEAN_EXIT);}resumed.result"),
            "the source resume does not thaw exactly when the gate is open"
        );
        // Inside the prepare: refused before the freeze, and frozen before the gate.
        let network = include_str!("snapshot_network.rs");
        let start = network
            .find("async fn prepare_snapshot_network_in<")
            .expect("no prepare");
        let body = &network[start..start + network[start..].find("\n}\n").unwrap()];
        let refuse = body
            .rfind("RestoreUnderWay(")
            .expect("a prepare never refuses");
        let owed = body.find(".mark_owed(token)").expect("no owed mark");
        let froze = body.find("freeze();").expect("the prepare never freezes");
        let boundary = body.find("boundary()").expect("no boundary");
        assert!(
            refuse < owed && owed < froze && froze < boundary,
            "refuse={refuse} owed={owed} freeze={froze} boundary={boundary}"
        );

        let restore: String = crate::restore::handle_clone_restore_source()
            .split_whitespace()
            .collect();
        let thaw = restore
            .find("crate::payload_freeze::thaw();")
            .expect("a clone never thaws");
        let publish = restore
            .find(".publish(restore_hook,")
            .expect("no publication");
        assert!(
            thaw < publish,
            "a clone thaws after publication, so its hook runs frozen"
        );
        // The long-running agent runs the deadline's watchdog; the one-shots do not.
        let watchdog = squeezed
            .find("payload_freeze::spawn_watchdog();")
            .expect("the agent starts no freeze watchdog");
        let agent = squeezed.find("agent::run()").expect("no agent run");
        assert!(watchdog < agent && prepare < watchdog);
    }

    /// A boundary one-shot that is refused because a restore is under way exits with the
    /// status the host reads as "do not ask again" (`reopen_source_network`).
    #[test]
    fn a_refused_one_shot_exits_with_the_status_the_host_reads() {
        use super::snapshot_network::{RestoreUnderWay, SourceResume, StaleResume};
        // What each way out of a one-shot exits with, from the errors themselves.
        let restore: anyhow::Error = RestoreUnderWay::of("a source's resume").into();
        assert_eq!(super::failed_one_shot_exit(&restore), super::REFUSED_EXIT);
        assert_eq!(
            super::failed_one_shot_exit(&restore.context("reopening")),
            super::REFUSED_EXIT
        );
        let stale: anyhow::Error = StaleResume { owed: None }.into();
        assert_eq!(
            super::failed_one_shot_exit(&stale),
            super::STALE_RESUME_EXIT
        );
        assert_eq!(
            super::failed_one_shot_exit(&anyhow::anyhow!("nf_tables")),
            1
        );
        let resumed = |gate_open, result| SourceResume { gate_open, result };
        assert_eq!(super::open_gate_exit(&resumed(true, Ok(()))), Some(0));
        assert_eq!(
            super::open_gate_exit(&resumed(true, Err(anyhow::anyhow!("manifest")))),
            Some(super::OPEN_UNCLEAN_EXIT)
        );
        assert_eq!(super::open_gate_exit(&resumed(false, Err(stale))), None);
        // Three statuses besides 0 and 1, all different, each the one the host reads.
        let statuses = [
            ("ONE_SHOT_REFUSED_EXIT", super::REFUSED_EXIT),
            ("ONE_SHOT_OPEN_UNCLEAN_EXIT", super::OPEN_UNCLEAN_EXIT),
            ("ONE_SHOT_STALE_EXIT", super::STALE_RESUME_EXIT),
        ];
        let host = include_str!("../../src/commands/common.rs");
        for (name, status) in statuses {
            assert!(
                host.contains(&format!("const {name}: i32 = {status};")),
                "{name}"
            );
            assert!(status > 1);
        }
        assert!(statuses[0].1 != statuses[1].1 && statuses[1].1 != statuses[2].1);
        assert_ne!(statuses[0].1, statuses[2].1);
    }

    use super::fatal_error_line;
    use anyhow::Context;

    /// An ERROR event from a library (the FUSE client) is an `ERROR:` line, which the
    /// console writer never holds back during a restore and the host logs at WARN. The
    /// other levels keep the plain prefix.
    #[test]
    fn an_error_event_is_an_error_line() {
        assert_eq!(
            super::event_prefix(&tracing::Level::ERROR),
            "[fc-agent] ERROR: "
        );
        for level in [
            tracing::Level::WARN,
            tracing::Level::INFO,
            tracing::Level::DEBUG,
        ] {
            assert_eq!(super::event_prefix(&level), "[fc-agent] ");
        }
    }

    /// The line names every cause, innermost last, and is one line even when
    /// a cause is a command's multi-line stderr.
    ///
    /// RED BEFORE THE FIX: printed with `{:?}`, the prefixed line of the first
    /// error below was "[fc-agent] Error: mounting FUSE volumes", and fcvm's
    /// log at INFO had no line with the mount point or the errno.
    #[test]
    fn the_fatal_error_line_carries_the_whole_cause_chain() {
        let error = Err::<(), _>(std::io::Error::from_raw_os_error(libc::EROFS))
            .context("creating mount point: /mnt/outer/inner")
            .context("mounting FUSE volumes")
            .unwrap_err();
        assert_eq!(
            fatal_error_line(&error),
            "[fc-agent] Error: mounting FUSE volumes: creating mount point: /mnt/outer/inner: \
             Read-only file system (os error 30)"
        );

        let error = anyhow::anyhow!(
            "Failed to mount /dev/vdb at /data: mount: wrong fs type,\n       bad superblock.\n"
        )
        .context("mounting extra disks");
        assert_eq!(
            fatal_error_line(&error),
            "[fc-agent] Error: mounting extra disks: Failed to mount /dev/vdb at /data: mount: \
             wrong fs type, bad superblock."
        );
    }

    /// The GPU one-shots run podman as the container's user: they take the agent's
    /// command prefix before parking or unparking. Without it a VM run with a nonzero
    /// --user looked for its container in root's store, found no GPU hook, and the park
    /// failed on the emulator still holding the GPU.
    #[test]
    fn the_gpu_one_shots_take_the_agents_podman_prefix_first() {
        let source = include_str!("main.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        for one_shot in ["gpu_park::park(", "gpu_park::unpark_source("] {
            let call = code.find(one_shot).expect(one_shot);
            let arm = code[..call].rfind("Some(\"--gpu-").unwrap();
            assert!(
                code[arm..call].contains("container::restore_podman_cmd_prefix()"),
                "{one_shot} runs without the agent's podman command prefix"
            );
        }
    }
}
