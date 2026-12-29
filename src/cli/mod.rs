pub mod args;

// Re-export all CLI types for convenience
pub use args::*;

use std::io::Write;

/// The log filter when RUST_LOG is unset. Warnings only, except for the fleet agent's own
/// modules at info: a fleet host's agent runs under systemd
/// (fleet/ami/host/fcvm-fleet-agent.service, which sets no RUST_LOG), and its info lines (a
/// phone action's result, `open_browser`'s time to the front, a restore's timings) are what its
/// journal keeps of what a slot did. The coordinator's task sets RUST_LOG=info for the same
/// reason. The VMs' output the agent relays (`fcvm::fleet::vm`) is at debug, so it stays out.
pub fn default_log_filter(cmd: &Commands) -> &'static str {
    match cmd {
        Commands::Fleet(FleetArgs {
            cmd: FleetCommand::Agent(_),
        }) => "warn,fcvm::fleet=info",
        // The agent starts the demo with no RUST_LOG: its stores' line is the one info line.
        Commands::Fleet(FleetArgs {
            cmd: FleetCommand::StartsDemo(_),
        }) => "warn,fcvm::fleet::starts::store=info",
        _ => "warn",
    }
}

/// Worker threads for the tokio runtime of a command that runs one VM, or a short query.
///
/// Tokio's default is one worker per CPU, 192 on a c9gd.metal-48xl. A `snapshot run` clone
/// runs a single VM (health monitor, console, signal handler) and needs no background worker
/// threads: `Builder::new_current_thread()` runs the reactor on the main thread with zero
/// `tokio-rt-worker` clones/exits (which otherwise contend on kernel `tasklist_lock` and add
/// `ptep_clear_flush` CoW faults on worker stacks after `fork()`).
pub const VM_COMMAND_WORKERS: usize = 1;

/// Worker threads for `snapshot create` and the source guard it starts, which work on one VM
/// too. A create does file work between its awaits, so a second worker keeps its timers and
/// the VM's API connection going. Its copies and merges run on the blocking pool.
pub const SNAPSHOT_CREATE_WORKERS: usize = 2;

/// The most worker threads any other command gets, however many CPUs the host shows: `podman
/// run` and `podman prepare`, `vm run`, the fleet's agent and coordinator, setup. Their workers
/// wait on sockets and child processes; file work, a volume server's included, runs on the
/// blocking pool.
///
/// Without a cap each such process has a thread per CPU. A container that shows 174 CPUs and
/// allows 2,048 processes ran out of them with 16 VMs taking turns on it. With 16 workers small
/// reads through a volume were 3% slower than with 192, with 32 they were not.
pub const MAX_WORKERS: usize = 32;

/// Worker threads for a `podman run` that shares no host directory with its VM. It serves no
/// files, so its workers only wait, relay the guest's connections and start the VMM. `fcvm
/// serve` starts one such process per sandbox: with [`MAX_WORKERS`] a hundred sandboxes started
/// 3,200 threads.
pub const RUN_WITHOUT_VOLUMES_WORKERS: usize = 4;

/// The most worker threads for `snapshot serve`. Its workers copy the pages its clones fault
/// on, so more of them serve more clones at the same moment. One serve has all the clones of
/// a snapshot, so a host runs few of them.
pub const MAX_SERVE_WORKERS: usize = 64;

/// Cap on Tokio blocking-pool threads for `snapshot run`. Prevents overlapping
/// blocking calls from spawning extra short-lived OS threads that contend on `tasklist_lock`.
pub const VM_COMMAND_MAX_BLOCKING_THREADS: usize = 2;

/// The worker count for `cmd`'s runtime on a host that shows `cpus` CPUs. `env` is
/// `FCVM_RUNTIME_WORKERS`, which overrides it for any command (a positive integer; anything else
/// is ignored), for measuring.
fn runtime_workers(cmd: &Commands, env: Option<&str>, cpus: usize) -> usize {
    if let Some(n) = env
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
    {
        return n;
    }
    match cmd {
        Commands::Snapshot(SnapshotArgs {
            cmd: SnapshotCommands::Run(_),
        })
        | Commands::Exec(_)
        | Commands::Ls(_)
        | Commands::Paths(_)
        | Commands::Snapshots(_)
        | Commands::Balloon(_)
        | Commands::Netpool(_) => VM_COMMAND_WORKERS,
        Commands::Snapshot(SnapshotArgs {
            cmd: SnapshotCommands::Create(_) | SnapshotCommands::SourceGuard(_),
        }) => SNAPSHOT_CREATE_WORKERS,
        Commands::Snapshot(SnapshotArgs {
            cmd: SnapshotCommands::Serve(_),
        }) => cpus.min(MAX_SERVE_WORKERS),
        Commands::Podman(podman) if matches!(&podman.cmd, PodmanCommands::Run(run) if run.map.is_empty()) => {
            cpus.min(RUN_WITHOUT_VOLUMES_WORKERS)
        }
        _ => cpus.min(MAX_WORKERS),
    }
}

/// Build the Tokio runtime sized for `cmd`.
///
/// When [`runtime_workers`] returns 1, uses `Builder::new_current_thread()` so zero
/// background `tokio-rt-worker` threads are spawned. For `snapshot run`, also caps the
/// blocking pool to [`VM_COMMAND_MAX_BLOCKING_THREADS`].
///
/// It first installs [`exit_when_a_thread_cannot_start`], so a worker thread the system
/// refuses ends the command with an error, here or later.
pub fn build_runtime(cmd: &Commands) -> std::io::Result<tokio::runtime::Runtime> {
    let env = std::env::var("FCVM_RUNTIME_WORKERS").ok();
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    exit_when_a_thread_cannot_start();
    // Tokio's builder returns a refused thread as the bare error of the system.
    build_runtime_with(cmd, env.as_deref(), cpus).map_err(|e| {
        let what = match e.kind() {
            std::io::ErrorKind::WouldBlock => "worker threads",
            _ => "runtime",
        };
        std::io::Error::new(e.kind(), format!("fcvm could not start its {what}: {e}"))
    })
}

/// The start of tokio's panic message when the system refuses it a thread: a runtime worker,
/// a blocking-pool thread or `block_in_place`'s replacement worker (`runtime/blocking/pool.rs`).
const THREAD_REFUSED: &str = "OS can't spawn worker thread";

/// For the rest of the process, a panic because the system refused a thread (RLIMIT_NPROC,
/// a cgroup's pids.max, memory for a stack) prints one error and exits 1. Other panics go to
/// the hook that was installed before.
///
/// Tokio returns an error when the runtime's builder is refused a worker (since 1.55; before,
/// it panicked there and the unwind waited for ever for the workers already started). It
/// panics when a thread is refused later: a refused blocking-pool thread panicked the task
/// that asked for it, and the command exited 101, a crash to its caller (#2627).
fn exit_when_a_thread_cannot_start() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        if panic
            .payload_as_str()
            .is_some_and(|message| message.starts_with(THREAD_REFUSED))
        {
            // `writeln!`, not `eprintln!`: that one panics when stderr's reader is gone.
            let _ = writeln!(
                std::io::stderr(),
                "Error: fcvm could not start its worker threads: {panic}"
            );
            std::process::exit(1);
        }
        before(panic);
    }));
}

fn build_runtime_with(
    cmd: &Commands,
    env: Option<&str>,
    cpus: usize,
) -> std::io::Result<tokio::runtime::Runtime> {
    let mut builder = match runtime_workers(cmd, env, cpus) {
        1 => tokio::runtime::Builder::new_current_thread(),
        n => {
            let mut b = tokio::runtime::Builder::new_multi_thread();
            b.worker_threads(n);
            b
        }
    };
    if matches!(
        cmd,
        Commands::Snapshot(SnapshotArgs {
            cmd: SnapshotCommands::Run(_),
        })
    ) {
        builder.max_blocking_threads(VM_COMMAND_MAX_BLOCKING_THREADS);
    }
    builder.enable_all().build()
}

#[cfg(test)]
mod runtime_workers_tests {
    use super::*;
    use clap::Parser;

    /// The workers of a command on a host that shows 192 CPUs.
    fn workers(args: &[&str], env: Option<&str>) -> usize {
        let cli = Cli::try_parse_from(args).expect("parses");
        runtime_workers(&cli.cmd, env, 192)
    }

    /// A clone's process, and the short queries run beside it, get a runtime of
    /// VM_COMMAND_WORKERS workers, not one per CPU.
    #[test]
    fn a_clone_gets_a_small_runtime() {
        let run = ["fcvm", "snapshot", "run", "--pid", "1", "--name", "c"];
        assert_eq!(workers(&run, None), VM_COMMAND_WORKERS);
        assert_eq!(workers(&["fcvm", "ls", "--json"], None), VM_COMMAND_WORKERS);
        assert_eq!(
            workers(&["fcvm", "exec", "--pid", "1", "--", "true"], None),
            VM_COMMAND_WORKERS
        );
    }

    /// Single-VM commands build a current_thread runtime (zero background worker threads),
    /// while an explicit FCVM_RUNTIME_WORKERS > 1 selects multi-thread with that worker count.
    #[test]
    fn single_vm_runtime_is_current_thread_and_spawns_no_worker_threads() {
        let run = Cli::try_parse_from(["fcvm", "snapshot", "run", "--pid", "1", "--name", "c"])
            .expect("parses");
        let rt = build_runtime_with(&run.cmd, None, 192).expect("build current_thread runtime");
        assert_eq!(
            rt.handle().runtime_flavor(),
            tokio::runtime::RuntimeFlavor::CurrentThread
        );

        let rt_multi =
            build_runtime_with(&run.cmd, Some("3"), 192).expect("build 3-worker runtime");
        assert_eq!(
            rt_multi.handle().runtime_flavor(),
            tokio::runtime::RuntimeFlavor::MultiThread
        );
        assert_eq!(rt_multi.metrics().num_workers(), 3);
    }

    /// No command has a worker per CPU on a large host: a host runs a `podman run` per VM, and a
    /// container that shows every CPU may allow few processes.
    #[test]
    fn no_command_takes_a_worker_per_cpu_of_a_large_host() {
        let create = ["fcvm", "snapshot", "create", "--pid", "1", "--tag", "t"];
        assert_eq!(workers(&create, None), SNAPSHOT_CREATE_WORKERS);
        assert_eq!(
            workers(&["fcvm", "snapshot", "serve", "tag"], None),
            MAX_SERVE_WORKERS
        );
        let run = ["fcvm", "podman", "run", "--name", "n", "nginx:alpine"];
        assert_eq!(workers(&run, None), RUN_WITHOUT_VOLUMES_WORKERS);
        let run = [
            "fcvm",
            "podman",
            "run",
            "--name",
            "n",
            "--map",
            "/a:/a",
            "nginx:alpine",
        ];
        for args in [&run[..], &["fcvm", "setup"], &["fcvm", "snapshot", "ls"]] {
            assert_eq!(workers(args, None), MAX_WORKERS, "{args:?}");
        }
        let cli = Cli::try_parse_from(run).expect("parses");
        let rt = build_runtime_with(&cli.cmd, None, 192).expect("build the runtime");
        assert_eq!(rt.metrics().num_workers(), MAX_WORKERS);
        assert_eq!(runtime_workers(&cli.cmd, None, 4), 4, "a small host's CPUs");
    }

    #[test]
    fn the_environment_overrides_any_command() {
        assert_eq!(workers(&["fcvm", "snapshot", "serve", "tag"], Some("8")), 8);
        let run = ["fcvm", "snapshot", "run", "--pid", "1", "--name", "c"];
        assert_eq!(workers(&run, Some("0")), VM_COMMAND_WORKERS);
        assert_eq!(workers(&run, Some("many")), VM_COMMAND_WORKERS);
    }

    /// main builds its runtime from build_runtime, after parsing the command line.
    #[test]
    fn main_sizes_its_runtime_from_the_command() {
        let main = include_str!("../main.rs");
        let parse = main
            .find("let cli = cli::Cli::try_parse()")
            .expect("main parses first");
        let built = main
            .find("fcvm::cli::build_runtime(&cli.cmd)")
            .expect("main builds runtime via build_runtime");
        assert!(parse < built);
    }
}

#[cfg(test)]
mod log_filter_tests {
    use super::*;
    use clap::Parser;
    use std::sync::{Arc, Mutex};

    /// The lines one event leaves under `filter`, written as the agent writes them.
    fn emitted(filter: &str, emit: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let out = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(move || out.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, emit);
        let bytes = buf.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    fn agent_cli() -> Cli {
        Cli::try_parse_from([
            "fcvm",
            "fleet",
            "agent",
            "--image",
            "localhost/renderer",
            "--base-port",
            "20000",
            "--stdio",
        ])
        .expect("the agent's CLI parses")
    }

    /// A fleet host's journal keeps the agent's per-action line, open_browser's time to the
    /// front included, with no RUST_LOG set (the agent's systemd unit sets none). With the
    /// plain `warn` default it kept nothing (staging, 2026-11-08: 0 journal lines from the
    /// agent's process after ten take-over actions).
    #[test]
    fn the_fleet_agent_logs_its_phone_actions_with_no_rust_log() {
        let filter = default_log_filter(&agent_cli().cmd);
        let out = emitted(filter, || {
            // the line slot.rs writes, under slot.rs's own target
            tracing::info!(target: "fcvm::fleet::agent::slot", slot = "phone-1", action = "open_browser", seq = 3u64,
                out = "ok open_browser shown_ms=656", "phone action done");
        });
        assert!(
            out.contains("phone action done") && out.contains("shown_ms=656"),
            "filter {filter:?} dropped it: {out:?}"
        );
        // the VMs' output the agent relays stays out
        let relayed = emitted(
            filter,
            || tracing::debug!(target: "fcvm::fleet::vm", slot = "phone-1", "a VM line"),
        );
        assert!(
            relayed.is_empty(),
            "filter {filter:?} let the VMs' output in: {relayed:?}"
        );
        // and other modules stay at warnings
        let other = emitted(
            filter,
            || tracing::info!(target: "fcvm::commands::snapshot", "an info line"),
        );
        assert!(
            other.is_empty(),
            "filter {filter:?} raised another module: {other:?}"
        );
    }

    /// The store line of starts-demo reaches a fleet host's journal with no RUST_LOG set (the
    /// agent starts the demo without one), and the demo's other info lines stay out.
    #[test]
    fn starts_demo_logs_what_kind_of_store_it_has_with_no_rust_log() {
        let cli =
            Cli::try_parse_from(["fcvm", "fleet", "starts-demo"]).expect("starts-demo parses");
        let filter = default_log_filter(&cli.cmd);
        let store = std::path::Path::new("/stores/store-0");
        let out = emitted(filter, || {
            crate::fleet::starts::report_store(
                store,
                &crate::paths::DataDirKind::NewDirectory {
                    fallback: Some(std::io::Error::from_raw_os_error(libc::ENOTTY)),
                },
            );
        });
        assert!(
            out.contains("/stores/store-0") && out.contains("new directory"),
            "filter {filter:?} dropped it: {out:?}"
        );
        assert_eq!(out.lines().count(), 1, "one line per store: {out:?}");
        let other = emitted(
            filter,
            || tracing::info!(target: "fcvm::fleet::starts", "another info line"),
        );
        assert!(
            other.is_empty(),
            "filter {filter:?} raised the module: {other:?}"
        );
    }

    #[test]
    fn every_other_command_stays_at_warnings() {
        let cli = Cli::try_parse_from(["fcvm", "ls"]).expect("ls parses");
        assert_eq!(default_log_filter(&cli.cmd), "warn");
    }
}
