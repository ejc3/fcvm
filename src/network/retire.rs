//! A namespace's bridges are deleted before the namespace dies.
//!
//! The kernel destroys the network namespaces that died since its cleanup worker last ran
//! as one batch under one `rtnl_mutex` hold. Before Linux 25ae123db10b (6.18.60, 7.2) each
//! bridge in the batch costs an `rcu_barrier()` inside that hold, so VMs that stop together
//! stop every network change on the host for the sum of their barriers
//! ([`super::rtnl::retire_bridges`] has the measurements). A namespace that reaches the
//! worker without a bridge costs it about a millisecond.
//!
//! Every orderly end of a namespace therefore goes through this module:
//!
//! | end of a namespace | bridge deleted first |
//! |---|---|
//! | a rootless VM's teardown, after its VMM has exited ([`kill_holder`]) | yes |
//! | a start that failed after its holder was ready ([`kill_holder`]) | yes |
//! | a pooled namespace destroyed by its pool ([`kill_holder`]) | yes |
//! | a bridged or routed VM's teardown, and the reclaim of a named namespace a dead fcvm left (`namespace::delete_namespace`, [`named_namespace`]) | yes |
//! | fcvm killed with SIGKILL: the holder dies by its parent-death signal | no |
//!
//! The last row cannot be covered from here, because nothing of fcvm runs: the kernel
//! destroys that bridge with its namespace, at one barrier for each VM killed that way.
//!
//! Order: the VMM is gone, then the bridge, then the holder. The bridge carries the guest's
//! traffic, so it stays until nothing of the guest can send or flush through it.

use std::path::PathBuf;
use tracing::{debug, warn};

const LOCK_FILE: &str = "bridge-retire.lock";

/// The file this data directory's teardowns delete their bridges under, made if missing.
/// It is in the state directory, which every fcvm process of a data directory uses, and is
/// opened read-only to lock it, so a file another user made serves too.
fn lock_path() -> std::io::Result<PathBuf> {
    let dir = crate::paths::state_dir();
    let path = dir.join(LOCK_FILE);
    if path.exists() {
        return Ok(path);
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)?;
    Ok(path)
}

/// Have the rootless holder `holder_pid` delete its namespace's bridges. A holder that
/// never became ready has no agent registered and built nothing.
///
/// A failure is logged and the teardown goes on: the kernel then destroys the bridge with
/// the namespace, as it did before this module.
async fn holder_bridges(holder_pid: u32) {
    let Some(agent) = super::netns_agent::client(holder_pid) else {
        return;
    };
    let retired = async {
        let lock = lock_path()?;
        agent.retire(&lock).await
    };
    if let Err(error) = retired.await {
        warn!(
            holder_pid,
            error = %format!("{error:#}"),
            "the namespace's bridge was not deleted before its holder is killed"
        );
    }
}

/// Kill and reap a rootless namespace's holder, its bridges deleted first. The only way
/// fcvm kills a holder that may have built its namespace
/// (`every_holder_is_killed_through_the_retire_module`).
pub async fn kill_holder(holder: &mut tokio::process::Child) -> std::io::Result<()> {
    if let Some(pid) = holder.id() {
        holder_bridges(pid).await;
    }
    holder.kill().await
}

/// Delete the bridges of the named namespace `ns_name` (`ip netns add`), before the
/// namespace is deleted. A namespace that is not there has nothing to delete.
pub async fn named_namespace(ns_name: &str) {
    let ns_path = format!("/var/run/netns/{ns_name}");
    let retired = tokio::task::spawn_blocking({
        let ns_path = ns_path.clone();
        move || -> anyhow::Result<usize> {
            if !std::path::Path::new(&ns_path).exists() {
                return Ok(0);
            }
            let lock = lock_path()?;
            super::tcp_proxy::run_in_namespace(&ns_path, || super::rtnl::retire_bridges(&lock))
        }
    })
    .await;
    match retired {
        Ok(Ok(bridges)) => debug!(namespace = %ns_name, bridges, "deleted the namespace's bridges"),
        Ok(Err(error)) => warn!(
            namespace = %ns_name,
            error = %format!("{error:#}"),
            "the namespace's bridge was not deleted before the namespace"
        ),
        Err(error) => warn!(namespace = %ns_name, %error, "the bridge deletion did not finish"),
    }
}

/// What the tests of every teardown read a dead namespace through.
#[cfg(test)]
pub(crate) mod testing {
    use std::os::fd::AsRawFd;

    /// A namespace kept alive by descriptors, so that what its last process left in it can
    /// be read after that process is gone.
    pub(crate) struct Pinned {
        user: Option<std::fs::File>,
        net: std::fs::File,
    }

    impl Pinned {
        /// The user and network namespaces of a rootless holder.
        pub(crate) fn holder(pid: u32) -> Self {
            let open = |kind: &str| std::fs::File::open(format!("/proc/{pid}/ns/{kind}")).unwrap();
            Self {
                user: Some(open("user")),
                net: open("net"),
            }
        }

        /// A namespace made with `ip netns add`.
        #[cfg(feature = "privileged-tests")]
        pub(crate) fn named(ns_name: &str) -> Self {
            Self {
                user: None,
                net: std::fs::File::open(format!("/var/run/netns/{ns_name}")).unwrap(),
            }
        }

        /// The names of the namespace's bridges.
        pub(crate) fn bridges(&self) -> Vec<String> {
            let fd = |file: &std::fs::File| {
                format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd())
            };
            let mut nsenter = std::process::Command::new("nsenter");
            nsenter.arg("--preserve-credentials");
            if let Some(user) = &self.user {
                nsenter.arg(format!("--user={}", fd(user)));
            }
            let listed = nsenter
                .arg(format!("--net={}", fd(&self.net)))
                .args(["--", "ip", "-o", "link", "show", "type", "bridge"])
                .output()
                .expect("running ip in the pinned namespace");
            assert!(
                listed.status.success(),
                "listing the pinned namespace's bridges: {}",
                String::from_utf8_lossy(&listed.stderr)
            );
            String::from_utf8_lossy(&listed.stdout)
                .lines()
                .filter_map(|line| line.split(": ").nth(1))
                .map(str::to_string)
                .collect()
        }
    }

    /// A rootless holder with the links of an isolated namespace: a TAP on `br0`, no pasta.
    pub(crate) async fn built_holder(name: &str) -> (tokio::process::Child, u32, Pinned) {
        let (holder, holder_pid) = crate::commands::common::spawn_namespace_holder()
            .await
            .expect("spawning a holder");
        crate::network::PastaNetwork::isolated(name.to_string(), format!("tap-{name}"))
            .build_namespace(holder_pid)
            .await
            .expect("building the namespace");
        let pinned = Pinned::holder(holder_pid);
        // The probe is proven on a namespace that has its bridge before any test reads an
        // empty list from it.
        assert_eq!(pinned.bridges(), ["br0"]);
        (holder, holder_pid, pinned)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::built_holder;

    /// A holder's namespace has no bridge left when the holder is killed, so the kernel's
    /// cleanup worker never destroys one of fcvm's bridges in a batch.
    #[tokio::test(flavor = "current_thread")]
    async fn a_holder_is_killed_with_no_bridge_left_in_its_namespace() {
        let (mut holder, holder_pid, pinned) = built_holder("ret-kill").await;
        super::kill_holder(&mut holder).await.unwrap();
        assert!(
            holder.try_wait().unwrap().is_some(),
            "the holder was not reaped"
        );
        assert_eq!(
            pinned.bridges(),
            Vec::<String>::new(),
            "the holder was killed with its bridge in the namespace: the kernel destroys it \
             in its cleanup batch"
        );
        crate::companion::forget(holder_pid);
        crate::network::netns_agent::forget(holder_pid);
    }

    /// The bridge is deleted under the lock, not before it: while another teardown holds
    /// the lock the agent waits on it with the bridge in place. Without the lock every
    /// deletion queues on `rtnl_mutex` at once and a namespace creation waits behind all
    /// of them.
    #[tokio::test(flavor = "current_thread")]
    async fn a_bridge_is_deleted_only_while_the_lock_is_held() {
        let (mut holder, holder_pid, pinned) = built_holder("ret-lock").await;
        let scratch = tempfile::tempdir().unwrap();
        let lock = scratch.path().join("lock");
        std::fs::write(&lock, b"").unwrap();
        let other_teardown = nix::fcntl::Flock::lock(
            std::fs::File::open(&lock).unwrap(),
            nix::fcntl::FlockArg::LockExclusive,
        )
        .map_err(|(_, errno)| errno)
        .unwrap();

        let agent = crate::network::netns_agent::client(holder_pid).unwrap();
        let mut retiring = Box::pin(agent.retire(&lock));
        // The kernel lists a lock request that is waiting with `->` and the waiter's PID.
        let waiting = || {
            std::fs::read_to_string("/proc/locks")
                .unwrap()
                .lines()
                .any(|line| {
                    let fields: Vec<&str> = line.split_whitespace().collect();
                    fields.get(1) == Some(&"->")
                        && fields.get(2) == Some(&"FLOCK")
                        && fields.get(5) == Some(&holder_pid.to_string().as_str())
                })
        };
        while !waiting() {
            let pause = std::time::Duration::from_millis(5);
            assert!(
                tokio::time::timeout(pause, &mut retiring).await.is_err(),
                "the agent deleted its bridge without waiting for the lock"
            );
        }
        assert_eq!(pinned.bridges(), ["br0"]);

        drop(other_teardown);
        retiring.await.expect("retiring once the lock is free");
        assert_eq!(pinned.bridges(), Vec::<String>::new());
        holder.kill().await.unwrap();
        crate::companion::forget(holder_pid);
        crate::network::netns_agent::forget(holder_pid);
    }

    /// The text of the function that starts with `signature` in `source`, up to the first
    /// line that closes a block at the function's own depth.
    fn body<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("no `{signature}`"));
        let line_start = source[..start].rfind('\n').map_or(0, |at| at + 1);
        let indent = &source[line_start..start];
        assert!(indent.trim().is_empty(), "`{signature}` does not start a line");
        let close = format!("\n{indent}}}\n");
        let end = source[start..]
            .find(&close)
            .unwrap_or_else(|| panic!("`{signature}` has no end"));
        &source[start..start + end]
    }

    /// Every place that kills a holder which may have built its namespace does it through
    /// [`super::kill_holder`], and a named namespace's bridges go before the namespace.
    #[test]
    fn every_holder_is_killed_through_the_retire_module() {
        let common = include_str!("../commands/common.rs");
        let server = include_str!("../netpool/server.rs");
        for (file, source, signature) in [
            ("commands/common.rs", common, "async fn cleanup_vm_inner("),
            (
                "commands/common.rs",
                common,
                "async fn cleanup_failed_clone_holder(",
            ),
            (
                "commands/vm.rs",
                include_str!("../commands/vm.rs"),
                "async fn cmd_vm_run(",
            ),
            (
                "commands/podman/vm_config.rs",
                include_str!("../commands/podman/vm_config.rs"),
                "pub(super) async fn run_vm_setup(",
            ),
            ("netpool/server.rs", server, "async fn build_with("),
            ("netpool/server.rs", server, "async fn destroy(mut self)"),
        ] {
            let body = body(source, signature);
            assert!(
                body.contains("retire::kill_holder("),
                "{file}: `{signature}` does not kill its holder through the retire module"
            );
            for direct in ["holder.kill()", "holder.start_kill()", "child.start_kill()"] {
                assert!(
                    !body.contains(direct),
                    "{file}: `{signature}` kills a holder with `{direct}`, its bridge still \
                     in the namespace"
                );
            }
        }

        let kill = body(include_str!("retire.rs"), "pub async fn kill_holder(");
        let deleted = kill.find("holder_bridges(pid).await").expect("no deletion");
        let killed = kill.find("holder.kill().await").expect("no kill");
        assert!(deleted < killed, "the holder is killed before its bridge");

        let delete = body(
            include_str!("namespace.rs"),
            "pub async fn delete_namespace(",
        );
        let deleted = delete
            .find("retire::named_namespace(ns_name).await")
            .expect("a named namespace's bridges are not deleted");
        let removed = delete.find(r#""netns", "del""#).expect("no ip netns del");
        assert!(deleted < removed, "the namespace goes before its bridge");
    }

    /// A VM's teardown ends the holder after the VMM is gone: the bridge carries the
    /// guest's traffic until then, and nothing signals the holder in the first phase.
    #[test]
    fn a_teardown_deletes_the_bridge_after_the_vmm_is_gone() {
        let teardown = body(
            include_str!("../commands/common.rs"),
            "async fn cleanup_vm_inner(",
        );
        let reaped = teardown.find("vmm_reaped.await;").expect("no VMM reap");
        let ended = teardown
            .find("retire::kill_holder(holder)")
            .expect("no holder kill");
        assert!(reaped < ended, "the holder is ended before the VMM is gone");
        assert_eq!(
            teardown.matches("vmm_reaped").count(),
            2,
            "the VMM's reap is awaited somewhere else than ahead of the holder's end"
        );
    }
}
