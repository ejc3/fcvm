//! `fcvm snapshot check`: whether this fcvm can restore a snapshot, from its `config.json`
//! alone, so that a host can ask before it fetches the rest of an archive.

use std::io::Read;

use anyhow::{Context, Result};

use crate::cli::SnapshotCheckArgs;
use crate::hypervisor::Backend;
use crate::storage::snapshot::parse_snapshot_config;
use crate::storage::{HostCpu, SnapshotConfig, SnapshotKind};

pub(crate) fn cmd_snapshot_check(args: SnapshotCheckArgs) -> Result<()> {
    let mut json = Vec::new();
    if args.config.as_os_str() == "-" {
        std::io::stdin()
            .read_to_end(&mut json)
            .context("reading the snapshot's config from stdin")?;
    } else {
        json = std::fs::read(&args.config)
            .with_context(|| format!("reading the snapshot's config {}", args.config.display()))?;
    }
    let config = check_config(
        &json,
        &args.require_vmm_feature,
        &crate::setup::rootfs::host_kernel_release()?,
        crate::utils::amd_host_cpu().as_ref(),
        |recorded| crate::commands::common::cloud_hypervisor_for_snapshot(recorded).map(drop),
    )?;
    println!("this fcvm can restore snapshot '{}'", config.name);
    Ok(())
}

/// The checks of a restore that need nothing but the snapshot's config and this host.
/// `cloud_hypervisor` says whether this host runs the Cloud Hypervisor build a snapshot
/// records.
fn check_config(
    json: &[u8],
    features: &[String],
    host_kernel: &str,
    host_cpu: Option<&HostCpu>,
    cloud_hypervisor: impl FnOnce(Option<&str>) -> Result<()>,
) -> Result<SnapshotConfig> {
    let name = serde_json::from_slice::<serde_json::Value>(json)
        .context("the snapshot's config is not JSON")?
        .get("name")
        .and_then(|name| name.as_str())
        .unwrap_or("without a name")
        .to_string();
    let config = parse_snapshot_config(&name, json)?;
    crate::guest_protocols::check(&name, &config)?;
    if config.kind == SnapshotKind::Full {
        config.metadata.check_host_kernel(&name, host_kernel)?;
        config.metadata.check_host_cpu(&name, host_cpu)?;
        if config.metadata.hypervisor == Backend::CloudHypervisor {
            cloud_hypervisor(config.metadata.cloud_hypervisor_version.as_deref())
                .with_context(|| format!("snapshot '{name}'"))?;
        }
    }
    for feature in features {
        crate::guest_protocols::check_firecracker_feature(&name, &config, feature)?;
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the config is read: the snapshot's files are at paths that do not exist.
    #[test]
    fn a_config_alone_decides_whether_the_snapshot_can_be_restored() {
        let mut state = crate::state::VmState::new("vm-1".into(), "alpine".into(), 1, 256);
        state.config.source_vsock_socket_path = Some("/run/test-vsock/vsock.sock".into());
        let mut config = crate::commands::common::build_snapshot_config(
            &state,
            "app",
            crate::storage::SnapshotType::User,
            std::path::Path::new("/nonexistent/app"),
            Vec::new(),
            Vec::new(),
            None,
        )
        .unwrap();
        config.metadata.firecracker_version =
            Some("Firecracker v1.19.0-dev+fcvm.disk-arrival".to_string());
        let amd = |family| HostCpu {
            vendor: "AuthenticAMD".to_string(),
            family,
        };
        // The config of this host's own `build_snapshot_config` names this host's CPU.
        config.metadata.host_cpu = None;
        let check = |config: &SnapshotConfig, features: &[&str]| {
            let features: Vec<String> = features.iter().map(|name| name.to_string()).collect();
            check_config(
                &serde_json::to_vec(config).unwrap(),
                &features,
                "example-kernel-b",
                Some(&amd(0x19)),
                |recorded| {
                    crate::commands::common::ensure_ch_snapshot_written_by(
                        recorded,
                        "cloud-hypervisor v2",
                        std::path::Path::new("/example/cloud-hypervisor"),
                    )
                },
            )
            .map(|config| config.name)
            .map_err(|error| format!("{error:#}"))
        };
        assert_eq!(check(&config, &["disk-arrival"]).unwrap(), "app");
        let refused = check(&config, &["disk-arrival", "example"]).unwrap_err();
        assert!(refused.contains("without example"), "{refused}");

        let mut other = config.clone();
        other.metadata.host_kernel = Some("example-kernel-a".to_string());
        assert!(check(&other, &[]).unwrap_err().contains("example-kernel-a"));

        let mut other = config.clone();
        other.metadata.host_cpu = Some(amd(0x1a));
        assert!(check(&other, &[]).unwrap_err().contains("0x1a"));

        let mut ch = config.clone();
        ch.metadata.hypervisor = Backend::CloudHypervisor;
        let refused = check(&ch, &[]).unwrap_err();
        assert!(
            refused.contains("records no Cloud Hypervisor build"),
            "{refused}"
        );
        ch.metadata.cloud_hypervisor_version = Some("cloud-hypervisor v1".to_string());
        let refused = check(&ch, &[]).unwrap_err();
        assert!(refused.contains("cloud-hypervisor v1"), "{refused}");
        ch.metadata.cloud_hypervisor_version = Some("cloud-hypervisor v2".to_string());
        assert_eq!(check(&ch, &[]).unwrap(), "app");

        config.guest_protocols.as_mut().unwrap().remove("exec");
        let refused = check(&config, &[]).unwrap_err();
        assert!(refused.contains("exec (snapshot no version"), "{refused}");
        assert!(check_config(b"{}", &[], "k", None, |_| Ok(())).is_err());
    }
}
