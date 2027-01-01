//! `fcvm snapshot prefault-list`: which pages of its snapshot's memory a running VM used, kept for
//! the VMs that `snapshot run --memory-base` starts on that snapshot (`storage::prefault_list`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::common::{self, Prefault};
use super::snapshot_overlay::{base_dir, snapshot_of};
use crate::cli::SnapshotPrefaultListArgs;
use crate::hypervisor::Backend;
use crate::paths;
use crate::state::{StateManager, VmState};
use crate::storage::guest_memory::PageTable;
use crate::storage::prefault_list::{self, map_file, MOST_WRITTEN};
use crate::storage::SnapshotConfig;
use crate::uffd::MemoryBase;

/// How much of a list a slow host copies in a second, in MiB. The load has the time for a quarter of
/// the VM's memory, the most that a list can have written.
const SLOWEST: u64 = 50;

/// The list of the snapshot whose memory is held for a VM of the snapshot with this `config`: this one
/// or the one that it is an overlay on. The caller has locked both.
///
/// The VM runs without a list as well, so one that is damaged or of another snapshot is logged.
pub(crate) fn list_for(config: &SnapshotConfig, map: bool) -> Option<PathBuf> {
    let memory_mib = u64::from(config.metadata.memory_mib);
    let found = snapshot_of(&config.disk_path)
        .and_then(|dir| prefault_list::find(dir, memory_mib << 20))
        .unwrap_or_else(|error| {
            warn!(
                snapshot = %config.name,
                error = %format!("{error:#}"),
                "the list of the pages that an earlier VM used is not used"
            );
            None
        });
    if map && found.is_none() {
        info!(snapshot = %config.name, "no list of pages to use: --prefault-map does nothing");
    }
    found
}

/// What the VMM of a VM with `memory_mib` of memory is told of the list that the server of its held
/// memory gives it.
pub(crate) fn from_server(
    server: &MemoryBase,
    memory_mib: u32,
    map: bool,
    stop: &CancellationToken,
) -> Prefault {
    Prefault {
        list: server.list_pipe(),
        listed: server.has_list(),
        map,
        wait: server.has_overlay(),
        within: Duration::from_secs(u64::from(memory_mib) / MOST_WRITTEN / SLOWEST),
        stop: stop.clone(),
    }
}

/// Log what the Firecracker with this `log` did with the list that its load was given. It answers the
/// load the same way whether it used the list or not, and its own log goes with the VM.
pub(crate) async fn report(log: &Path) {
    let text = match tokio::fs::read(log).await {
        Ok(text) => text,
        Err(error) => {
            warn!(log = %log.display(), %error, "could not read what Firecracker did with the list of pages");
            return;
        }
    };
    let text = String::from_utf8_lossy(&text);
    let mut said = said(&text).peekable();
    if said.peek().is_none() {
        warn!(log = %log.display(), "Firecracker says nothing about the list of pages it was given");
    }
    for (done, line) in said {
        if done {
            info!(firecracker = line, "the pages that an earlier VM used");
        } else {
            warn!(
                firecracker = line,
                "the pages that an earlier VM used are not all put in"
            );
        }
    }
}

/// The lines of a Firecracker log about a list of pages, and whether each reports work done. Other lines
/// name the list too: the request that brought it has its path.
fn said(log: &str) -> impl Iterator<Item = (bool, &str)> {
    // `[<instance>:<thread>:<level>:<file>:<line>] <text>`
    let texts = log.lines().filter_map(|line| line.split_once("] "));
    texts.filter_map(|(_, text)| {
        let done = text.starts_with("prefault list: ");
        let not = ["the prefault list ", "cannot start a prefault thread"];
        (done || not.iter().any(|start| text.starts_with(start))).then_some((done, text))
    })
}

pub(crate) async fn cmd(args: SnapshotPrefaultListArgs) -> Result<()> {
    let states = StateManager::new(paths::state_dir());
    let vm = match (&args.name, args.pid) {
        (Some(name), _) => states.load_state_by_name(name).await?,
        (None, Some(pid)) => states.load_state_by_pid(pid).await?,
        (None, None) => anyhow::bail!("either a name or --pid is needed"),
    };
    let (snapshot, used) = record(&vm).await?;
    let record = serde_json::json!({ "snapshot": snapshot, "prefault_list": used });
    crate::utils::write_whole_line(&mut std::io::stdout(), &record.to_string())
        .context("writing the record to stdout")
}

/// The Firecracker of `vm`, and the file that says where its memory is. An error when that is not held
/// memory, where the kernel knows which pages the VM wrote.
pub(crate) async fn held_memory(vm: &VmState) -> Result<(u32, PathBuf)> {
    let runtime = vm.vm_runtime_dir();
    let vmm = common::api_socket_peer_pid(&runtime.join("firecracker.sock"))
        .await
        .context("finding the VM's Firecracker")?;
    let map = runtime.join(map_file(vmm));
    ensure!(
        map.exists(),
        "the VM's Firecracker does not run on held memory, where the kernel knows which pages the VM \
         wrote: it is a VM that `snapshot run --memory-base` started, until it reboots"
    );
    Ok((vmm, map))
}

/// Write the list of what `vm` used to the directory of the snapshot whose held memory it runs on, and
/// name that snapshot.
async fn record(vm: &VmState) -> Result<(String, prefault_list::Used)> {
    ensure!(
        vm.config.hypervisor == Backend::Firecracker,
        "only a Firecracker VM starts on held memory"
    );
    let (name, generation) = vm
        .config
        .whole_snapshot()
        .context("the VM was made from no snapshot")?;
    let name = name.to_string();
    crate::storage::validate_snapshot_name(&name)?;
    let dir = paths::snapshot_dir().join(&name);
    let _lock = common::acquire_snapshot_dir_lock(&dir, false).await?;
    ensure!(
        common::parent_generation_matches(&dir, generation),
        "the snapshot {name} was deleted or made again since the VM was made from it"
    );
    ensure!(
        base_dir(&dir).is_none(),
        "the snapshot {name} is an overlay, and the VM's state does not say on which snapshot"
    );
    let (vmm, map) = held_memory(vm).await?;
    let used = tokio::task::spawn_blocking(move || {
        prefault_list::record(&dir, &PageTable::open(vmm, &map)?)
    })
    .await
    .context("the thread that looks at the VM's memory ended")??;
    info!(snapshot = %name, ?used, "wrote down which pages the VM used");
    Ok((name, used))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_firecracker_did_with_a_list_is_read_from_its_log() {
        let log = "\
2026-12-19T18:41:25.332911184 [anonymous-instance:main:INFO:src/main.rs:367] Running Firecracker v1.19.0-dev+fcvm.prefault.mem-map.prefault-list
2026-12-19T18:41:25.364742168 [anonymous-instance:main:INFO:src/persist.rs:352] Host CPU vendor ID: [65]
2026-12-19T18:41:25.364742168 [anonymous-instance:fc_api:INFO:src/parsed_request.rs:86] The API server received a Put request on \"/snapshot/load\" with body \"{\\\"prefault_list_path\\\":\\\"/s/memory.bin.prefault\\\"}\".
2026-12-19T18:41:25.395841605 [anonymous-instance:main:WARN:src/persist.rs:877] the prefault list at /s/memory.bin.prefault is not used: entry 7 is not whole pages after the entry before it
2026-12-19T18:41:26.395841605 [anonymous-instance:main:INFO:src/prefault_list.rs:300] prefault list: copied 8 of 8 KiB in 1 runs, 2 threads, 1 ms; 0 KiB are outside guest memory
";
        let unused = "the prefault list at /s/memory.bin.prefault is not used: entry 7 is not \
                      whole pages after the entry before it";
        let copied = "prefault list: copied 8 of 8 KiB in 1 runs, 2 threads, 1 ms; 0 KiB are \
                      outside guest memory";
        assert_eq!(
            said(log).collect::<Vec<_>>(),
            [(false, unused), (true, copied)]
        );
    }
}
