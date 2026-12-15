pub mod args;

// Re-export all CLI types for convenience
pub use args::*;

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
        _ => "warn",
    }
}

/// Worker threads for the tokio runtime of a command that runs one VM, or a short query.
///
/// Tokio's default is one worker per CPU, 192 on a c9gd.metal-48xl. A `snapshot run` clone
/// runs a single VM (health monitor, console, signal handler) and needs no background worker
/// threads: `Builder::new_current_thread()` runs the reactor on the main thread with zero
/// `tokio-rt-worker` clones/exits (which otherwise contend on kernel `tasklist_lock` and add
/// `ptep_clear_flush` CoW faults on worker stacks after `fork()`). The memory server, fleet
/// commands and setup keep the default multi-thread runtime.
pub const VM_COMMAND_WORKERS: usize = 1;

/// Cap on Tokio blocking-pool threads for `snapshot run`. Prevents overlapping
/// blocking calls from spawning extra short-lived OS threads that contend on `tasklist_lock`.
pub const VM_COMMAND_MAX_BLOCKING_THREADS: usize = 2;

/// The worker count for `cmd`'s runtime, or `None` for tokio's default. `FCVM_RUNTIME_WORKERS`
/// overrides it for any command (a positive integer; anything else is ignored), for measuring.
pub fn runtime_workers(cmd: &Commands) -> Option<usize> {
    runtime_workers_with(cmd, std::env::var("FCVM_RUNTIME_WORKERS").ok().as_deref())
}

fn runtime_workers_with(cmd: &Commands, env: Option<&str>) -> Option<usize> {
    if let Some(n) = env
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
    {
        return Some(n);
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
        | Commands::Netpool(_) => Some(VM_COMMAND_WORKERS),
        _ => None,
    }
}

/// Build the Tokio runtime sized for `cmd`.
///
/// When [`runtime_workers`] returns `Some(1)`, uses `Builder::new_current_thread()` so zero
/// background `tokio-rt-worker` threads are spawned. For `snapshot run`, also caps the
/// blocking pool to [`VM_COMMAND_MAX_BLOCKING_THREADS`].
pub fn build_runtime(cmd: &Commands) -> std::io::Result<tokio::runtime::Runtime> {
    build_runtime_with(cmd, std::env::var("FCVM_RUNTIME_WORKERS").ok().as_deref())
}

fn build_runtime_with(
    cmd: &Commands,
    env: Option<&str>,
) -> std::io::Result<tokio::runtime::Runtime> {
    let workers = runtime_workers_with(cmd, env);
    let mut builder = match workers {
        Some(1) => tokio::runtime::Builder::new_current_thread(),
        Some(n) => {
            let mut b = tokio::runtime::Builder::new_multi_thread();
            b.worker_threads(n);
            b
        }
        None => tokio::runtime::Builder::new_multi_thread(),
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

    fn workers(args: &[&str], env: Option<&str>) -> Option<usize> {
        let cli = Cli::try_parse_from(args).expect("parses");
        runtime_workers_with(&cli.cmd, env)
    }

    /// A clone's process, and the short queries run beside it, get a runtime of
    /// VM_COMMAND_WORKERS workers, not one per CPU.
    #[test]
    fn a_clone_gets_a_small_runtime() {
        let run = ["fcvm", "snapshot", "run", "--pid", "1", "--name", "c"];
        assert_eq!(workers(&run, None), Some(VM_COMMAND_WORKERS));
        assert_eq!(
            workers(&["fcvm", "ls", "--json"], None),
            Some(VM_COMMAND_WORKERS)
        );
        assert_eq!(
            workers(&["fcvm", "exec", "--pid", "1", "--", "true"], None),
            Some(VM_COMMAND_WORKERS)
        );
    }

    /// Single-VM commands build a current_thread runtime (zero background worker threads),
    /// while an explicit FCVM_RUNTIME_WORKERS > 1 selects multi-thread with that worker count.
    #[test]
    fn single_vm_runtime_is_current_thread_and_spawns_no_worker_threads() {
        let run = Cli::try_parse_from(["fcvm", "snapshot", "run", "--pid", "1", "--name", "c"])
            .expect("parses");
        let rt = build_runtime_with(&run.cmd, None).expect("build current_thread runtime");
        assert_eq!(
            rt.handle().runtime_flavor(),
            tokio::runtime::RuntimeFlavor::CurrentThread
        );

        let rt_multi = build_runtime_with(&run.cmd, Some("3")).expect("build 3-worker runtime");
        assert_eq!(
            rt_multi.handle().runtime_flavor(),
            tokio::runtime::RuntimeFlavor::MultiThread
        );
        assert_eq!(rt_multi.metrics().num_workers(), 3);
    }

    /// The memory server serves every clone's faults, so it keeps one worker per CPU.
    #[test]
    fn the_memory_server_keeps_the_default() {
        assert_eq!(workers(&["fcvm", "snapshot", "serve", "tag"], None), None);
    }

    #[test]
    fn the_environment_overrides_any_command() {
        assert_eq!(
            workers(&["fcvm", "snapshot", "serve", "tag"], Some("8")),
            Some(8)
        );
        let run = ["fcvm", "snapshot", "run", "--pid", "1", "--name", "c"];
        assert_eq!(workers(&run, Some("0")), Some(VM_COMMAND_WORKERS));
        assert_eq!(workers(&run, Some("many")), Some(VM_COMMAND_WORKERS));
    }

    /// main builds its runtime from build_runtime, after parsing the command line.
    #[test]
    fn main_sizes_its_runtime_from_the_command() {
        let main = include_str!("../main.rs");
        let parse = main
            .find("let cli = cli::Cli::parse();")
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

    #[test]
    fn every_other_command_stays_at_warnings() {
        let cli = Cli::try_parse_from(["fcvm", "ls"]).expect("ls parses");
        assert_eq!(default_log_filter(&cli.cmd), "warn");
    }
}
