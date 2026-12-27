//! What a running fc-agent and its host say to each other, as one version per protocol.
//!
//! A VM that boots gets its fc-agent from the fcvm that starts it, so the two agree. The
//! fc-agent in a memory snapshot is the one the snapshot was made with, and an fcvm that
//! speaks another version of one of these protocols restores a guest that hangs, or fails in
//! a way that names nothing. Each snapshot therefore records the versions
//! (`SnapshotConfig::guest_protocols`), and [`check`] compares them before a restore starts,
//! before an import writes anything, and in `fcvm snapshot check`, which needs only the
//! snapshot's `config.json`.
//!
//! Each version stands beside the code that writes the messages, with a test that fails when
//! they change. Raise it when an fc-agent and an fcvm from before and after the change do not
//! understand each other. A field the reader may ignore, or whose absence keeps the old
//! behaviour, does not need that.

use std::collections::BTreeMap;

use anyhow::Result;

use crate::state::Guest;
use crate::storage::{SnapshotConfig, SnapshotKind};

/// Protocol name to version.
pub type GuestProtocols = BTreeMap<String, u32>;

/// The messages for the directories of `--map`. A guest without one sends none.
const VOLUMES: &str = "volumes";

/// The versions this fcvm serves, and its own fc-agent speaks.
pub fn ours() -> GuestProtocols {
    [
        (
            "boot-plan",
            crate::commands::common::RESTORE_DOCUMENT_VERSION,
        ),
        ("control", exec_proto::CONTROL_VERSION),
        (
            "egress-proxy",
            crate::network::egress_proxy::EGRESS_PROXY_VERSION,
        ),
        ("exec", exec_proto::EXEC_VERSION),
        (VOLUMES, fuse_pipe::protocol::VOLUME_MESSAGES_VERSION),
    ]
    .into_iter()
    .map(|(name, version)| (name.to_string(), version))
    .collect()
}

/// Fail when snapshot `name` holds a running fc-agent that this fcvm cannot serve.
pub fn check(name: &str, config: &SnapshotConfig) -> Result<()> {
    // A disk-only snapshot boots this fcvm's own fc-agent, and a raw guest runs none.
    if config.kind != SnapshotKind::Full || config.metadata.guest != Guest::Linux {
        return Ok(());
    }
    let Some(theirs) = &config.guest_protocols else {
        anyhow::bail!(
            "snapshot '{name}' cannot be restored by this fcvm: it was made by an fcvm that did \
             not record which protocols its fc-agent speaks (guest_protocols missing), so \
             whether the restored guest would answer is unknown; restore it with the fcvm that \
             made it, or delete and recreate it with this one"
        );
    };
    let ours = ours();
    let names: std::collections::BTreeSet<&String> = theirs.keys().chain(ours.keys()).collect();
    let differences: Vec<String> = names
        .into_iter()
        .filter(|protocol| *protocol != VOLUMES || !config.metadata.volumes.is_empty())
        .filter(|protocol| theirs.get(*protocol) != ours.get(*protocol))
        .map(|protocol| {
            let version = |of: &GuestProtocols| {
                of.get(protocol)
                    .map_or("no version".to_string(), |version| format!("{version}"))
            };
            format!(
                "{protocol} (snapshot {}, this fcvm {})",
                version(theirs),
                version(&ours)
            )
        })
        .collect();
    anyhow::ensure!(
        differences.is_empty(),
        "snapshot '{name}' cannot be restored by this fcvm: the fc-agent in its memory speaks \
         another version of {}, so the restored guest would hang; restore it with the fcvm that \
         made it, or delete and recreate it with this one",
        differences.join(" and ")
    );
    Ok(())
}

/// Fail when the Firecracker that snapshot `name` restores on does not name `feature` in its
/// version (`+fcvm.<feature>.<feature>`).
pub fn check_firecracker_feature(name: &str, config: &SnapshotConfig, feature: &str) -> Result<()> {
    let version = config.metadata.firecracker_version.as_deref();
    anyhow::ensure!(
        version.is_some_and(|version| {
            version
                .split_once("+fcvm.")
                .is_some_and(|(_, features)| features.split('.').any(|named| named == feature))
        }),
        "snapshot '{name}' restores on a Firecracker without {feature}: its version is {}",
        version.unwrap_or("not recorded")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> SnapshotConfig {
        let mut state = crate::state::VmState::new("vm-1".into(), "alpine".into(), 1, 256);
        state.config.source_vsock_socket_path = Some("/run/test-vsock/vsock.sock".into());
        crate::commands::common::build_snapshot_config(
            &state,
            "app",
            crate::storage::SnapshotType::User,
            std::path::Path::new("/snapshots/app"),
            Vec::new(),
            Vec::new(),
            None,
        )
        .unwrap()
    }

    fn refusal(config: &SnapshotConfig) -> String {
        format!("{:#}", check("app", config).expect_err("it was accepted"))
    }

    /// Every protocol is compared, whether the snapshot's version is older, newer or absent,
    /// and the message names each one that differs.
    #[test]
    fn a_snapshot_is_refused_for_each_protocol_that_differs() {
        let mut config = snapshot();
        config.metadata.volumes = vec![crate::storage::snapshot::SnapshotVolumeConfig {
            host_path: "/host/data".into(),
            guest_path: "/guest/data".to_string(),
            read_only: true,
            vsock_port: 5000,
            portable: false,
        }];
        check("app", &config).unwrap();
        for (protocol, version) in ours() {
            for theirs in [Some(version - 1), Some(version + 1), None] {
                let mut changed = config.clone();
                let recorded = changed.guest_protocols.as_mut().unwrap();
                recorded.remove(&protocol);
                recorded.extend(theirs.map(|theirs| (protocol.clone(), theirs)));
                let said = theirs.map_or("no version".to_string(), |theirs| theirs.to_string());
                let message = refusal(&changed);
                let part = format!("{protocol} (snapshot {said}, this fcvm {version})");
                assert!(message.contains(&part), "{part:?} is not in: {message}");
                // No fc-agent of the snapshot's runs in either of these.
                changed.kind = SnapshotKind::DiskOnly;
                check("app", &changed).unwrap();
                changed.kind = SnapshotKind::Full;
                changed.metadata.guest = Guest::Windows;
                check("app", &changed).unwrap();
            }
        }
        let mut newer = config.clone();
        let recorded = newer.guest_protocols.as_mut().unwrap();
        recorded.insert("another".to_string(), 1);
        assert!(refusal(&newer).contains("another (snapshot 1, this fcvm no version)"));
        config.guest_protocols = None;
        assert!(refusal(&config).contains("guest_protocols missing"));
    }

    /// A guest without mapped directories sends no message for them.
    #[test]
    fn a_snapshot_without_maps_may_differ_in_their_messages() {
        let mut config = snapshot();
        let recorded = config.guest_protocols.as_mut().unwrap();
        recorded.insert(VOLUMES.to_string(), 1);
        check("app", &config).unwrap();
    }

    #[test]
    fn a_firecracker_feature_is_read_from_the_recorded_version() {
        let mut config = snapshot();
        let check =
            |config: &SnapshotConfig| check_firecracker_feature("app", config, "disk-arrival");
        let version = |version: &str| Some(format!("Firecracker v1.19.0-dev{version}"));
        config.metadata.firecracker_version = version("+fcvm.block-queues.disk-arrival");
        check(&config).unwrap();
        for other in [
            None,
            version(""),
            version("+fcvm.disk-arrivals"),
            version("+disk-arrival"),
        ] {
            config.metadata.firecracker_version = other;
            let message = format!("{:#}", check(&config).unwrap_err());
            assert!(message.contains("without disk-arrival"), "{message}");
        }
    }

    /// The words of the status, output and restore-complete ports. Both programs hold each of
    /// them as a literal, or take it from exec-proto.
    #[test]
    fn the_control_words_of_this_version_are_in_both_programs() {
        assert_eq!(exec_proto::CONTROL_VERSION, 2, "the words are version 2's");
        assert_eq!(exec_proto::CONTAINER_STARTED, "ready");
        assert_eq!(
            exec_proto::CONTAINER_STARTED_WITH_HEALTHCHECK,
            "ready:healthcheck"
        );
        assert_eq!(exec_proto::HEALTH_STARTING, "health:starting");
        assert_eq!(exec_proto::HEALTH_HEALTHY, "health:healthy");
        assert_eq!(exec_proto::HEALTH_UNHEALTHY, "health:unhealthy");
        assert_eq!(
            exec_proto::restore_complete_frame("e", "{}"),
            "restore-complete:e {}\n"
        );
        let host = include_str!("commands/podman/listeners.rs");
        let agent = concat!(
            include_str!("../fc-agent/src/vsock.rs"),
            include_str!("../fc-agent/src/output.rs"),
            include_str!("../fc-agent/src/container.rs"),
        );
        for word in [
            "exit:",
            "reboot",
            "cache-ready:",
            "cache-ack",
            "cache-restored",
            "cache-wait",
        ] {
            let literal = format!("\"{word}");
            assert!(host.contains(&literal), "fcvm does not have {literal}");
            assert!(agent.contains(&literal), "fc-agent does not have {literal}");
        }
        for stream in ["stdout", "stderr", "agent"] {
            let literal = format!("\"{stream}\"");
            assert!(host.contains(&literal), "fcvm does not have {literal}");
            assert!(agent.contains(&literal), "fc-agent does not have {literal}");
        }
    }
}
