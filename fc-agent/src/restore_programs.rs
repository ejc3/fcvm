//! The programs a clone's restore runs, named once.
//!
//! Each is spawned by its own call site from the constant here, and
//! [`crate::snapshot_warm`] reads the same programs (and the libraries they load) into
//! the page cache before a snapshot, so a clone of it starts them from memory instead of
//! from its disk. A call site that spawned one of these by a literal of its own would
//! drift from what the snapshot warms; `restore_programs_are_spawned_by_their_constants`
//! fails on one.

/// The NTP daemon. A restore replaces the snapshot's daemon with a fresh one
/// (`agent::restart_chronyd_after_restore`).
pub const CHRONYD: &str = "/usr/sbin/chronyd";
/// chronyd's control client: the restore asks it for the daemon's sources, and a source's
/// resume takes the daemon offline and online again.
pub const CHRONYC: &str = "/usr/bin/chronyc";
/// The network gate's IPv4 and IPv6 halves (`snapshot_network`).
pub const IPTABLES: &str = "iptables";
pub const IP6TABLES: &str = "ip6tables";
/// Addresses and routes (`network`, `retired_address`).
pub const IP: &str = "ip";
/// The NFS remount (`mounts::mount_nfs_shares`) runs `mount -t nfs`, which runs the
/// filesystem's helper, `mount.nfs`.
pub const MOUNT: &str = "mount";
pub const NFS_FSTYPE: &str = "nfs";
/// The host's health monitor asks podman for the container's state (`podman inspect`)
/// over exec from the moment a clone is restored.
pub const PODMAN: &str = "podman";

/// Every program above, as a name to look up on `PATH` or an absolute path. The NFS
/// helper is `mount.<fstype>`, as mount(8) names it.
pub fn programs() -> Vec<String> {
    vec![
        CHRONYD.to_string(),
        CHRONYC.to_string(),
        IPTABLES.to_string(),
        IP6TABLES.to_string(),
        IP.to_string(),
        MOUNT.to_string(),
        format!("{MOUNT}.{NFS_FSTYPE}"),
        PODMAN.to_string(),
    ]
}

#[cfg(test)]
mod tests {
    /// No fc-agent source spawns one of the restore's programs by a literal: each call
    /// site uses the constant, so what the snapshot warms is what the restore runs.
    #[test]
    fn restore_programs_are_spawned_by_their_constants() {
        let sources = [
            ("agent.rs", include_str!("agent.rs")),
            ("snapshot_network.rs", include_str!("snapshot_network.rs")),
            ("mounts.rs", include_str!("mounts.rs")),
            ("network.rs", include_str!("network.rs")),
            ("retired_address.rs", include_str!("retired_address.rs")),
            ("restore.rs", include_str!("restore.rs")),
        ];
        let literals = [
            "Command::new(\"/usr/sbin/chronyd\")",
            "Command::new(\"/usr/bin/chronyc\")",
            "Command::new(\"chronyc\")",
            "Command::new(\"iptables\")",
            "Command::new(\"ip6tables\")",
            "Command::new(\"ip\")",
            "Command::new(\"mount\")",
            "[\"iptables\", \"ip6tables\"]",
        ];
        for (name, source) in sources {
            let code = source
                .find("#[cfg(test)]\nmod tests {")
                .map_or(source, |at| &source[..at]);
            for literal in literals {
                assert!(
                    !code.contains(literal),
                    "{name} spawns a restore program by a literal ({literal}); use \
                     restore_programs"
                );
            }
        }
    }
}
