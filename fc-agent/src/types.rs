use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Plan {
    pub image: String,
    #[serde(default)]
    pub env: HashMap<String, String>,
    pub cmd: Option<Vec<String>>,
    #[serde(default)]
    pub volumes: Vec<VolumeMount>,
    #[serde(default)]
    pub extra_disks: Vec<ExtraDiskMount>,
    #[serde(default)]
    pub nfs_mounts: Vec<NfsMount>,
    /// Read-only virtio-pmem images, mounted with DAX
    #[serde(default)]
    pub pmem_mounts: Vec<PmemMount>,
    /// Device path for localhost image (e.g., "/dev/vdb")
    #[serde(default)]
    pub image_device: Option<String>,
    /// Image delivery mode: "overlay", "btrfs", or "archive"
    #[serde(default)]
    pub image_mode: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub forward_localhost: Vec<String>,
    /// Guest TCP ports the host publishes. Each is DNAT'd to 127.0.0.1 so a
    /// service bound to guest loopback ONLY is still reachable — see
    /// `network::publish_to_loopback`.
    #[serde(default)]
    pub published_guest_ports: Vec<String>,
    /// Published guest TCP ports whose clients reach the guest's service as a loopback
    /// client, 127.0.0.1 (`--publish .../loopback`) — see `network::publish_as_loopback_client`.
    #[serde(default)]
    pub loopback_client_guest_ports: Vec<String>,
    #[serde(default)]
    pub privileged: bool,
    /// Keep `crun exec`s waiting in the container for the next commands (`ready.rs`).
    #[serde(default)]
    pub ready_exec: bool,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default)]
    pub tty: bool,
    #[serde(default)]
    pub http_proxy: Option<String>,
    #[serde(default)]
    pub https_proxy: Option<String>,
    #[serde(default)]
    pub no_proxy: Option<String>,
    /// Host user's subordinate UID range start (from /etc/subuid).
    /// When set, the VM user is created with the same subuid range so that
    /// the storage image (built by rootless podman on the host) has valid UIDs.
    /// Transparent huge page mode to apply before the container starts
    /// (`--guest-thp`), or none to keep the kernel's.
    #[serde(default)]
    pub transparent_hugepage: Option<String>,
    /// The MTU to set on eth0 before anything connects (`network::apply_guest_mtu`), or
    /// none to keep the kernel's 1500. The host sends it for rootless networking, whose
    /// namespace links run at that MTU.
    #[serde(default)]
    pub guest_mtu: Option<u32>,
    #[serde(default)]
    pub subuid_start: Option<u64>,
    #[serde(default)]
    pub subuid_count: Option<u64>,
    /// Host user's subordinate GID range (from /etc/subgid), which rootless podman on
    /// the host wrote a store's group ids with. It can differ from the UID range.
    #[serde(default)]
    pub subgid_start: Option<u64>,
    #[serde(default)]
    pub subgid_count: Option<u64>,
    /// Use non-blocking output: drop container stdout/stderr when the output
    /// channel is full instead of blocking. Prevents backpressure from
    /// deadlocking FUSE-based services in the container.
    #[serde(default)]
    pub non_blocking_output: bool,
    /// Enable vsock egress proxy: transparent TCP proxy over vsock bypassing
    /// the TAP/bridge/pasta data path for outbound connections.
    #[serde(default)]
    pub egress_proxy: bool,
    /// Whether guest TCP to the gateway (10.0.2.2, fd00::2) goes through the egress proxy
    /// (`proxy::route_gateway`): true with fcvm's TUN stack, which has no pasta to carry it.
    #[serde(default)]
    pub gateway_through_egress_proxy: bool,
    /// The host takes the guest's TCP from its namespace, so none of it is redirected to
    /// the egress proxy. Absent from a host that does not.
    #[serde(default)]
    pub guest_tcp_direct: bool,
    /// The host's NTP servers, already resolved to addresses by fcvm. Configured
    /// into the guest's chronyd at boot; empty means the host had none to give.
    #[serde(default)]
    pub ntp_servers: Vec<String>,
    /// The NVIDIA driver image (src/setup/nvidia.rs), attached read-only.
    /// Mounted at boot at `gpu::DRIVER_ROOT`, so a snapshot carries the mount
    /// and a GPU can be attached to any clone of it.
    #[serde(default)]
    pub gpu_driver: Option<GpuDriver>,
    /// This run's GPUs are attached by the host's restore of the pre-start
    /// snapshot, so a VM that was not restored must not launch the container
    /// (`gpu::check_gpu_restore`). Read only before the cache handshake, so the
    /// value a snapshot captures never applies to its restores.
    #[serde(default)]
    pub await_gpu_restore: bool,
}

/// The block device holding the NVIDIA driver image.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GpuDriver {
    pub device: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VolumeMount {
    pub guest_path: String,
    pub vsock_port: u32,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExtraDiskMount {
    pub device: String,
    pub mount_path: String,
    #[serde(default)]
    pub read_only: bool,
}

/// A read-only virtio-pmem device (`/dev/pmemN`) holding an ext4 image.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PmemMount {
    pub device: String,
    pub mount_path: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NfsMount {
    pub host_ip: String,
    pub host_path: String,
    pub mount_path: String,
    #[serde(default)]
    pub read_only: bool,
    /// The server port the guest mounts at; None is NFS's own (2049). A restore
    /// alternates it (`restore::nfs_remounts`).
    #[serde(default)]
    pub port: Option<u16>,
}

/// The first of the ports a restored clone mounts its NFS shares at. The kernel reuses an
/// NFS client for a server address and port it already holds, and a file held open keeps
/// a client alive, so a remount at a port any earlier generation's mount used would take
/// that generation's client and its identity. Each restore takes the next port of
/// `NFS_RESTORE_PORT .. NFS_RESTORE_PORT + NFS_RESTORE_PORTS`, after 2049 for the boot,
/// so a port comes round again only after that many restores in one chain. Every clone
/// namespace forwards the range to the host's nfsd (src/network/veth.rs, which must
/// match).
pub const NFS_RESTORE_PORT: u16 = 20049;
pub const NFS_RESTORE_PORTS: u16 = 16;

#[derive(Debug, Deserialize)]
pub struct LatestMetadata {
    /// The host's clock in nanoseconds since the epoch (`bootplan::set_system_clock`).
    #[serde(rename = "host-time-ns")]
    pub host_time_ns: String,
    #[serde(rename = "restore-epoch")]
    pub restore_epoch: Option<String>,
    /// For routed mode clones: unique IPv6 to replace the snapshot's shared guest IPv6.
    #[serde(rename = "clone-ipv6", default)]
    pub clone_ipv6: Option<String>,
    /// The command to run inside the container before this restore is published
    /// (`--on-restore`). See `snapshot_network::RestoreHook`.
    #[serde(rename = "restore-hook", default)]
    pub restore_hook: Option<String>,
    /// GPUs the host attached to this clone before resuming it, as host PCI
    /// addresses. Non-empty means: rescan, load the driver and write the CDI
    /// spec before this restore is acknowledged (`gpu::attach`).
    #[serde(default)]
    pub gpus: Vec<String>,
    /// Every GPU in `gpus` was scrubbed on the host since its last VM, so the guest skips its
    /// own scrub (`gpu::bring_up`). Absent means scrub.
    #[serde(rename = "gpus-host-scrubbed", default)]
    pub gpus_host_scrubbed: bool,
    /// The host saw every GPU in `gpus` reset since its last VM, so a GPU that reports its
    /// memory clear finished holds nothing of that VM's (`gpu::bring_up`). Absent means scrub.
    #[serde(rename = "gpus-reset-confirmed", default)]
    pub gpus_reset_confirmed: bool,
    /// Transparent huge page mode for this clone (`--guest-thp`), applied before
    /// the restore is acknowledged; `default` is the kernel's boot-time mode.
    #[serde(rename = "transparent-hugepage", default)]
    pub transparent_hugepage: Option<String>,
    /// The MTU to set on eth0 before egress opens, the restoring namespace's
    /// (`Plan::guest_mtu`); none keeps what the snapshot's guest had.
    #[serde(rename = "guest-mtu", default)]
    pub guest_mtu: Option<u32>,
    /// Whether guest TCP to the gateway goes through the egress proxy, as the restoring
    /// namespace's stack needs it (`Plan::gateway_through_egress_proxy`); none keeps what
    /// the snapshot's guest had.
    #[serde(rename = "gateway-through-egress-proxy", default)]
    pub gateway_through_egress_proxy: Option<bool>,
    /// Whether the guest redirects none of its TCP (`Plan::guest_tcp_direct`). Absent is
    /// false.
    #[serde(rename = "guest-tcp-direct", default)]
    pub guest_tcp_direct: bool,
    /// Keep the wall clock as the snapshot has it (`snapshot run --hold-wall-clock`): the
    /// restore does not step it, and no chronyd runs afterwards. Absent is false.
    #[serde(rename = "hold-wall-clock", default)]
    pub hold_wall_clock: bool,
    /// The restoring fcvm takes fc-agent's own lines on the output connection (the `agent`
    /// stream) and logs them. Absent, as from an fcvm older than the stream, means the
    /// host would print them as the container's stderr, so this restore's lines all go
    /// to the serial console (`console::begin_restore`).
    #[serde(rename = "agent-log", default)]
    pub agent_log: bool,
    /// The restoring host's identity, which replaces the preparing host's.
    #[serde(flatten)]
    pub identity: RestoreIdentity,
}

impl LatestMetadata {
    /// What the host says of the GPUs' memory, for `gpu::attach`.
    pub fn gpus_host_word(&self) -> crate::gpu::HostWord {
        use crate::gpu::HostWord;
        match (self.gpus_host_scrubbed, self.gpus_reset_confirmed) {
            (true, _) => HostWord::Scrubbed,
            (false, true) => HostWord::Reset,
            (false, false) => HostWord::Nothing,
        }
    }
}

/// What a restored guest takes from the host that restores it rather than the
/// one that prepared the snapshot. Applied before the restore hook runs
/// (`restore::handle_clone_restore`).
#[derive(Debug, Default, Deserialize)]
pub struct RestoreIdentity {
    /// The host identity IPv6 the guest holds on lo (and on eth0 outside routed
    /// mode), the boot plan's `HOST_IPV6` on a cold boot. None removes it.
    #[serde(rename = "host-ipv6", default)]
    pub host_ipv6: Option<String>,
    /// The resolvers and search domains this host would boot the guest with.
    /// None leaves resolv.conf as it is.
    #[serde(default)]
    pub dns: Option<RestoreDns>,
    /// The restoring run's proxies. Each absent field means none: the guest drops the
    /// proxy of the run that made the snapshot (`system::apply_proxy_settings`).
    #[serde(default)]
    pub proxy: RestoreProxy,
    /// Whether eth0 has an IPv6 default route via the boot's gateway: true when the
    /// restoring host reaches beyond the gateway, false when the gateway is all it
    /// reaches (the boot's `local`). None, outside rootless and routed networking,
    /// keeps the route the snapshot's guest had (`network::apply_ipv6_default_route`).
    #[serde(rename = "ipv6-default-route", default)]
    pub ipv6_default_route: Option<bool>,
}

/// The proxy settings a guest is given, at boot (the plan's fields) or at a restore.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct RestoreProxy {
    #[serde(default)]
    pub http_proxy: Option<String>,
    #[serde(default)]
    pub https_proxy: Option<String>,
    #[serde(default)]
    pub no_proxy: Option<String>,
}

/// The guest's resolvers, as `fcvm_dns=` and `fcvm_dns_search=` carry them at boot.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct RestoreDns {
    #[serde(default)]
    pub servers: Vec<String>,
    #[serde(default)]
    pub search: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A restore document with every field, as fcvm writes it (its test compares against the
    /// same fixture; `RESTORE_DOCUMENT_VERSION`). fcvm's listener adds the clock.
    #[test]
    fn every_field_of_the_restore_document_is_read() {
        let mut document: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/restore-document.v1.json")).unwrap();
        document["host-time-ns"] = "1".into();
        let read: LatestMetadata = serde_json::from_value(document).unwrap();
        assert_eq!(read.restore_epoch.as_deref(), Some("epoch-1"));
        assert_eq!(read.transparent_hugepage.as_deref(), Some("madvise"));
        assert_eq!(read.clone_ipv6.as_deref(), Some("2001:db8::2"));
        assert_eq!(read.guest_mtu, Some(65520));
        assert_eq!(read.gateway_through_egress_proxy, Some(true));
        assert_eq!(read.restore_hook.as_deref(), Some("true"));
        assert_eq!(read.gpus, ["0000:01:00.0"]);
        assert!(read.gpus_host_scrubbed && read.gpus_reset_confirmed && read.agent_log);
        assert!(read.hold_wall_clock);
        let identity = read.identity;
        assert_eq!(identity.host_ipv6.as_deref(), Some("2001:db8:b::1"));
        let dns = identity.dns.unwrap();
        assert_eq!(
            (dns.servers, dns.search),
            (
                vec!["192.0.2.53".to_string()],
                vec!["example.com".to_string()]
            )
        );
        assert_eq!(
            identity.proxy,
            RestoreProxy {
                http_proxy: Some("http://192.0.2.1:3128".to_string()),
                https_proxy: Some("http://192.0.2.1:3129".to_string()),
                no_proxy: Some("localhost".to_string()),
            }
        );
        assert_eq!(identity.ipv6_default_route, Some(true));
    }

    /// The guest MTU in both documents fcvm writes: the boot plan's `guest_mtu`
    /// (fcvm `MmdsRuntime::guest_mtu`, a null when unset) and the restore document's
    /// `guest-mtu` (absent when unset).
    #[test]
    fn the_boot_plan_and_the_restore_document_name_the_guest_mtu() {
        let plan: Plan = serde_json::from_str(r#"{"image": "i", "guest_mtu": 65520}"#).unwrap();
        assert_eq!(plan.guest_mtu, Some(65520));
        let plan: Plan = serde_json::from_str(r#"{"image": "i", "guest_mtu": null}"#).unwrap();
        assert_eq!(plan.guest_mtu, None);

        let metadata: LatestMetadata =
            serde_json::from_str(r#"{"host-time-ns": "1", "guest-mtu": 65520}"#).unwrap();
        assert_eq!(metadata.guest_mtu, Some(65520));
        let metadata: LatestMetadata = serde_json::from_str(r#"{"host-time-ns": "1"}"#).unwrap();
        assert_eq!(metadata.guest_mtu, None);
    }

    /// The gateway route in both documents fcvm writes: the boot plan's
    /// `gateway_through_egress_proxy` and the restore document's
    /// `gateway-through-egress-proxy` (absent outside rootless networking).
    #[test]
    fn the_boot_plan_and_the_restore_document_name_the_gateway_route() {
        let plan: Plan =
            serde_json::from_str(r#"{"image": "i", "gateway_through_egress_proxy": true}"#)
                .unwrap();
        assert!(plan.gateway_through_egress_proxy);
        let plan: Plan = serde_json::from_str(r#"{"image": "i"}"#).unwrap();
        assert!(!plan.gateway_through_egress_proxy);

        let metadata: LatestMetadata =
            serde_json::from_str(r#"{"host-time-ns": "1", "gateway-through-egress-proxy": false}"#)
                .unwrap();
        assert_eq!(metadata.gateway_through_egress_proxy, Some(false));
        let metadata: LatestMetadata = serde_json::from_str(r#"{"host-time-ns": "1"}"#).unwrap();
        assert_eq!(metadata.gateway_through_egress_proxy, None);
        assert!(!metadata.guest_tcp_direct);

        let plan: Plan =
            serde_json::from_str(r#"{"image": "i", "guest_tcp_direct": true}"#).unwrap();
        assert!(plan.guest_tcp_direct);
        let metadata: LatestMetadata =
            serde_json::from_str(r#"{"host-time-ns": "1", "guest-tcp-direct": true}"#).unwrap();
        assert!(metadata.guest_tcp_direct);
    }

    /// `agent-log` as fcvm's `RestoreIdentity::write_into` writes it, and absent, which is
    /// how a document from an fcvm older than the `agent` stream reads: that host does not
    /// take fc-agent's lines on the output connection.
    #[test]
    fn a_restore_document_without_agent_log_is_a_host_that_does_not_take_the_lines() {
        let metadata: LatestMetadata =
            serde_json::from_str(r#"{"host-time-ns": "1", "restore-epoch": "e"}"#).unwrap();
        assert!(!metadata.agent_log);
        let metadata: LatestMetadata = serde_json::from_str(
            r#"{"host-time-ns": "1", "restore-epoch": "e", "agent-log": true}"#,
        )
        .unwrap();
        assert!(metadata.agent_log);
    }

    /// The restore document's identity fields, in the shape fcvm's
    /// `RestoreIdentity::write_into` writes them.
    #[test]
    fn the_restore_document_names_the_restoring_hosts_identity() {
        let metadata: LatestMetadata = serde_json::from_str(
            r#"{"host-time-ns": "1", "restore-epoch": "e",
                "host-ipv6": "2001:db8:b::1",
                "dns": {"servers": ["10.9.0.2"], "search": ["restore.example"]}}"#,
        )
        .unwrap();
        assert_eq!(
            metadata.identity.host_ipv6.as_deref(),
            Some("2001:db8:b::1")
        );
        let dns = metadata.identity.dns.expect("the document names resolvers");
        assert_eq!(dns.servers, ["10.9.0.2"]);
        assert_eq!(dns.search, ["restore.example"]);

        let bare: LatestMetadata =
            serde_json::from_str(r#"{"host-time-ns": "1", "host-ipv6": null}"#).unwrap();
        assert!(bare.identity.host_ipv6.is_none() && bare.identity.dns.is_none());
        assert_eq!(
            bare.identity.ipv6_default_route, None,
            "no IPv6 mode named keeps the snapshot's route"
        );
        for (written, read) in [("true", Some(true)), ("false", Some(false))] {
            let document = format!(
                r#"{{"host-time-ns": "1", "host-ipv6": null, "ipv6-default-route": {written}}}"#
            );
            let metadata: LatestMetadata = serde_json::from_str(&document).unwrap();
            assert_eq!(metadata.identity.ipv6_default_route, read);
        }
        assert_eq!(
            bare.identity.proxy,
            RestoreProxy::default(),
            "no proxy named is none"
        );

        let proxied: LatestMetadata = serde_json::from_str(
            r#"{"host-time-ns": "1", "host-ipv6": null,
                "proxy": {"http_proxy": "http://10.0.2.2:3128", "https_proxy": null,
                          "no_proxy": "localhost"}}"#,
        )
        .unwrap();
        assert_eq!(
            proxied.identity.proxy,
            RestoreProxy {
                http_proxy: Some("http://10.0.2.2:3128".to_string()),
                https_proxy: None,
                no_proxy: Some("localhost".to_string()),
            }
        );
    }

    #[test]
    fn test_plan_minimal() {
        let json = r#"{"image": "alpine:latest"}"#;
        let plan: Plan = serde_json::from_str(json).unwrap();
        assert_eq!(plan.image, "alpine:latest");
        assert!(plan.volumes.is_empty());
        assert!(plan.cmd.is_none());
        assert!(!plan.tty);
        assert!(!plan.privileged);
    }

    #[test]
    fn test_plan_full() {
        let json = r#"{
            "image": "nginx:alpine",
            "env": {"FOO": "bar"},
            "cmd": ["echo", "hello"],
            "volumes": [{"guest_path": "/mnt/data", "vsock_port": 5000}],
            "extra_disks": [{"device": "/dev/vdb", "mount_path": "/mnt/disk"}],
            "tty": true,
            "privileged": true,
            "user": "1000:1000",
            "http_proxy": "http://proxy:8080"
        }"#;
        let plan: Plan = serde_json::from_str(json).unwrap();
        assert_eq!(plan.image, "nginx:alpine");
        assert_eq!(plan.env["FOO"], "bar");
        assert_eq!(plan.cmd.as_ref().unwrap(), &["echo", "hello"]);
        assert_eq!(plan.volumes.len(), 1);
        assert_eq!(plan.volumes[0].vsock_port, 5000);
        assert!(!plan.volumes[0].read_only);
        assert!(plan.tty);
        assert!(plan.privileged);
    }

    #[test]
    fn test_plan_pmem_mounts() {
        let plan: Plan = serde_json::from_str(
            r#"{"image": "alpine:latest",
                "pmem_mounts": [{"device": "/dev/pmem0", "mount_path": "/mnt/cache"}]}"#,
        )
        .unwrap();
        assert_eq!(plan.pmem_mounts.len(), 1);
        assert_eq!(plan.pmem_mounts[0].device, "/dev/pmem0");
        assert_eq!(plan.pmem_mounts[0].mount_path, "/mnt/cache");

        let bare: Plan = serde_json::from_str(r#"{"image": "alpine:latest"}"#).unwrap();
        assert!(bare.pmem_mounts.is_empty());
    }

    /// The NTP list rides in the boot plan because nothing mounts the host's /etc
    /// into a guest. A plan without the field must still parse (older/minimal plans).
    #[test]
    fn test_plan_ntp_servers() {
        let plan: Plan = serde_json::from_str(
            r#"{"image": "alpine:latest", "ntp_servers": ["10.0.0.1", "fd00::1"]}"#,
        )
        .unwrap();
        assert_eq!(plan.ntp_servers, vec!["10.0.0.1", "fd00::1"]);

        let bare: Plan = serde_json::from_str(r#"{"image": "alpine:latest"}"#).unwrap();
        assert!(bare.ntp_servers.is_empty());
    }

    #[test]
    fn test_plan_with_overlay_image() {
        let json = r#"{
            "image": "localhost/myapp",
            "image_device": "/dev/vdb",
            "image_mode": "overlay"
        }"#;
        let plan: Plan = serde_json::from_str(json).unwrap();
        assert_eq!(plan.image, "localhost/myapp");
        assert_eq!(plan.image_device.as_deref(), Some("/dev/vdb"));
        assert_eq!(plan.image_mode.as_deref(), Some("overlay"));
    }

    #[test]
    fn test_plan_with_btrfs_image() {
        let json = r#"{
            "image": "localhost/myapp",
            "image_device": "/dev/vdb",
            "image_mode": "btrfs"
        }"#;
        let plan: Plan = serde_json::from_str(json).unwrap();
        assert_eq!(plan.image_device.as_deref(), Some("/dev/vdb"));
        assert_eq!(plan.image_mode.as_deref(), Some("btrfs"));
    }

    #[test]
    fn test_plan_with_archive_image() {
        let json = r#"{
            "image": "localhost/myapp",
            "image_device": "/dev/vdb",
            "image_mode": "archive"
        }"#;
        let plan: Plan = serde_json::from_str(json).unwrap();
        assert_eq!(plan.image_device.as_deref(), Some("/dev/vdb"));
        assert_eq!(plan.image_mode.as_deref(), Some("archive"));
    }

    #[test]
    fn the_restore_document_and_the_plan_carry_the_huge_page_mode() {
        let meta: LatestMetadata = serde_json::from_str(
            r#"{"host-time-ns": "1", "restore-epoch": "e", "transparent-hugepage": "default"}"#,
        )
        .unwrap();
        assert_eq!(meta.transparent_hugepage.as_deref(), Some("default"));
        let meta: LatestMetadata =
            serde_json::from_str(r#"{"host-time-ns": "1", "restore-epoch": "e"}"#).unwrap();
        assert_eq!(meta.transparent_hugepage, None);
        let plan: Plan =
            serde_json::from_str(r#"{"image": "a", "transparent_hugepage": "never"}"#).unwrap();
        assert_eq!(plan.transparent_hugepage.as_deref(), Some("never"));
    }

    #[test]
    fn test_latest_metadata() {
        let json = r#"{"host-time-ns": "1731301800000000000", "restore-epoch": "abc123"}"#;
        let meta: LatestMetadata = serde_json::from_str(json).unwrap();
        assert_eq!(meta.host_time_ns, "1731301800000000000");
        assert_eq!(meta.restore_epoch.as_deref(), Some("abc123"));
    }

    #[test]
    fn gpu_fields_parse_and_default_to_none() {
        let plan: Plan = serde_json::from_str(
            r#"{"image": "alpine:latest", "gpu_driver": {"device": "/dev/vdc"}}"#,
        )
        .unwrap();
        assert_eq!(plan.gpu_driver.unwrap().device, "/dev/vdc");
        let bare: Plan = serde_json::from_str(r#"{"image": "alpine:latest"}"#).unwrap();
        assert!(bare.gpu_driver.is_none());

        let meta: LatestMetadata = serde_json::from_str(
            r#"{"host-time-ns": "1", "restore-epoch": "e", "gpus": ["0000:01:00.0", "0000:02:00.0"]}"#,
        )
        .unwrap();
        assert_eq!(meta.gpus.len(), 2);
        let meta: LatestMetadata = serde_json::from_str(r#"{"host-time-ns": "1"}"#).unwrap();
        assert!(meta.gpus.is_empty());
    }

    /// The host's word that every GPU was scrubbed; absent, the guest scrubs.
    #[test]
    fn gpus_host_scrubbed_defaults_to_scrubbing() {
        let plain: LatestMetadata = serde_json::from_str(
            r#"{"host-time-ns": "1", "restore-epoch": "e", "gpus": ["0000:01:00.0"]}"#,
        )
        .unwrap();
        assert!(!plain.gpus_host_scrubbed);
        let vouched: LatestMetadata = serde_json::from_str(
            r#"{"host-time-ns": "1", "restore-epoch": "e", "gpus": ["0000:01:00.0"], "gpus-host-scrubbed": true}"#,
        )
        .unwrap();
        assert!(vouched.gpus_host_scrubbed);
        use crate::gpu::HostWord;
        assert_eq!(plain.gpus_host_word(), HostWord::Nothing);
        assert_eq!(vouched.gpus_host_word(), HostWord::Scrubbed);
        let reset: LatestMetadata = serde_json::from_str(
            r#"{"host-time-ns": "1", "restore-epoch": "e", "gpus": ["0000:01:00.0"], "gpus-reset-confirmed": true}"#,
        )
        .unwrap();
        assert_eq!(reset.gpus_host_word(), HostWord::Reset);
    }

    #[test]
    fn test_latest_metadata_no_epoch() {
        let json = r#"{"host-time-ns": "1731301800000000000"}"#;
        let meta: LatestMetadata = serde_json::from_str(json).unwrap();
        assert!(meta.restore_epoch.is_none());
    }
}
