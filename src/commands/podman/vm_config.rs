use std::net::ToSocketAddrs;

use anyhow::{ensure, Context, Result};
use tracing::{debug, info, warn};
use url::Url;

use crate::cli::RunArgs;
use crate::hypervisor::{
    cloud_hypervisor::CloudHypervisorBackend, firecracker::FirecrackerBackend, Backend, Hypervisor,
};
use crate::network::{BridgedNetwork, NetworkManager, PastaNetwork};
use crate::state::{StateManager, VmState};

use super::namespace::setup_rootless_namespace;
use super::types::VolumeMapping;

use crate::commands::common::VSOCK_VOLUME_PORT_BASE;

/// Read the current user's subordinate UID range (start, count) from /etc/subuid.
/// Returns None if the file doesn't exist or the user has no entry.
fn get_host_subuid_range() -> Option<(u64, u64)> {
    parse_subid_file("/etc/subuid")
}

fn get_host_subgid_range() -> Option<(u64, u64)> {
    parse_subid_file("/etc/subgid")
}

/// Parse /etc/subuid or /etc/subgid for the current user.
/// Format: username:start:count
fn parse_subid_file(path: &str) -> Option<(u64, u64)> {
    let username = std::env::var("USER")
        .or_else(|_| {
            nix::unistd::User::from_uid(nix::unistd::getuid())
                .ok()
                .flatten()
                .map(|u| u.name)
                .ok_or(())
        })
        .ok()?;
    let content = std::fs::read_to_string(path).ok()?;
    for line in content.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 3 && parts[0] == username {
            let start = parts[1].parse().ok()?;
            let count = parts[2].parse().ok()?;
            return Some((start, count));
        }
    }
    None
}

/// Resolve a proxy URL's hostname to an IP address.
///
/// VMs using pasta with IPv6 can reach both IPv4 (via 10.0.2.2 gateway)
/// and IPv6 (via fd00::2 gateway) addresses. We prefer IPv4 but fall back to IPv6.
/// Returns None only if the hostname can't be resolved at all.
fn resolve_proxy_url(url: &str) -> Option<String> {
    // Proxies should include a scheme, but default to http for legacy inputs.
    let normalized = if url.contains("://") {
        url.to_string()
    } else {
        format!("http://{}", url)
    };

    let parsed = match Url::parse(&normalized) {
        Ok(parsed) => parsed,
        Err(e) => {
            warn!(url = %url, error = %e, "failed to parse proxy URL");
            return None;
        }
    };

    let host = match parsed.host_str() {
        Some(host) => host,
        None => {
            warn!(url = %url, "proxy URL has no host");
            return None;
        }
    };

    let port = match parsed.port_or_known_default() {
        Some(port) => port,
        None => {
            warn!(url = %url, "proxy URL has unknown default port");
            return None;
        }
    };

    // If the host is already an IP address (IPv4 or IPv6), use it directly.
    // This avoids double-resolution when detect_http_proxy() already resolved the hostname.
    match parsed.host() {
        Some(url::Host::Ipv4(ip)) => {
            debug!(url = %url, ip = %ip, "proxy URL already has IPv4 address");
            return Some(rebuild_proxy_url(&parsed, ip.to_string(), port));
        }
        Some(url::Host::Ipv6(ip)) => {
            debug!(url = %url, ip = %ip, "proxy URL already has IPv6 address");
            return Some(rebuild_proxy_url(&parsed, ip.to_string(), port));
        }
        _ => {}
    }

    // Try to resolve hostname to an IP address (prefer IPv4, fall back to IPv6)
    match (host, port).to_socket_addrs() {
        Ok(addrs) => {
            let addrs: Vec<_> = addrs.collect();

            // First pass: look for IPv4
            for addr in &addrs {
                if addr.is_ipv4() {
                    debug!(
                        original = %url,
                        resolved = %addr,
                        "resolved proxy hostname to IPv4"
                    );
                    return Some(rebuild_proxy_url(
                        &parsed,
                        addr.ip().to_string(),
                        addr.port(),
                    ));
                }
            }

            // Second pass: use IPv6 if no IPv4 available
            // With --enable-ipv6 and --outbound-addr6, VM can reach IPv6 via fd00::2 gateway
            for addr in &addrs {
                if addr.is_ipv6() {
                    info!(
                        original = %url,
                        resolved = %addr,
                        "resolved proxy hostname to IPv6 (no IPv4 available)"
                    );
                    return Some(rebuild_proxy_url(
                        &parsed,
                        addr.ip().to_string(),
                        addr.port(),
                    ));
                }
            }

            warn!(url = %url, "proxy resolved but no addresses found");
            None
        }
        Err(e) => {
            warn!(url = %url, error = %e, "failed to resolve proxy hostname");
            None
        }
    }
}

fn rebuild_proxy_url(parsed: &Url, host: String, port: u16) -> String {
    let mut authority = String::new();
    if !parsed.username().is_empty() {
        authority.push_str(parsed.username());
        if let Some(password) = parsed.password() {
            authority.push(':');
            authority.push_str(password);
        }
        authority.push('@');
    }

    // Preserve valid URL formatting for IPv6 literals.
    if host.contains(':') {
        authority.push('[');
        authority.push_str(&host);
        authority.push(']');
    } else {
        authority.push_str(&host);
    }
    authority.push(':');
    authority.push_str(&port.to_string());

    let mut rebuilt = format!("{}://{}{}", parsed.scheme(), authority, parsed.path());
    if let Some(query) = parsed.query() {
        rebuilt.push('?');
        rebuilt.push_str(query);
    }
    if let Some(fragment) = parsed.fragment() {
        rebuilt.push('#');
        rebuilt.push_str(fragment);
    }
    rebuilt
}

/// The resolvers and search domains a guest is given, as `fcvm_dns=` and
/// `fcvm_dns_search=` carry them at boot and a restore carries them in its
/// document (`commands::common::RestoreIdentity`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuestDns {
    pub servers: Vec<String>,
    pub search: Vec<String>,
}

/// The guest's resolvers: the mode's DNS choice (`NetworkConfig::dns_server`)
/// when it made one, else every host resolver the launch keeps, with the search
/// domains that belong to them. One function for the boot and the restore, so a
/// clone restored on a host is given what a boot on that host would give it.
pub(crate) fn guest_dns(
    dns_server: Option<&str>,
    host_dns: &[String],
    dns_search: &[String],
) -> GuestDns {
    GuestDns {
        servers: match dns_server {
            Some(dns) => vec![dns.to_string()],
            None => host_dns.to_vec(),
        },
        search: dns_search.to_vec(),
    }
}

/// Build runtime boot arguments for the kernel command line.
///
/// Per-instance network values (`ip=` and `ipv6=` addresses) are excluded
/// from the snapshot key by design. The mode's DNS choice in `network_config`
/// is either a constant (pasta's forwarder), the --dns override (hashed via
/// dns_server), or bridged mode's first host resolver (hashed via host_dns
/// and threaded into BridgedNetwork from the same resolution, #863). Every
/// other token is emitted from `launch_config`, the same hashed
/// FirecrackerConfig the snapshot key is computed from, so the hashed value
/// and the value the guest boots with cannot diverge (#821). The one exception
/// is `given_dns`, which every restore sets again.
pub(crate) fn build_runtime_boot_args(
    network_config: &crate::network::NetworkConfig,
    launch_config: &crate::firecracker::FirecrackerConfig,
) -> String {
    let mut boot_args = String::new();

    // Network configuration via kernel cmdline
    // Format: ip=<client-ip>:<server-ip>:<gw-ip>:<netmask>:<hostname>:<device>:<autoconf>:<dns0>
    if let (Some(guest_ip), Some(host_ip)) = (&network_config.guest_ip, &network_config.host_ip) {
        let guest_ip_clean = guest_ip.split('/').next().unwrap_or(guest_ip);
        let gateway = network_config.guest_gateway_ip.as_ref().unwrap_or(host_ip);
        let gateway_clean = gateway.split('/').next().unwrap_or(gateway);
        // Only append DNS to ip= when it's IPv4. IPv6 addresses contain ':'
        // which conflicts with the ip= field delimiter, corrupting the address.
        // IPv6 DNS is passed separately via fcvm_dns= (uses '|' delimiter).
        let dns_suffix = network_config
            .dns_server
            .as_ref()
            .filter(|dns| !dns.contains(':'))
            .map(|dns| format!(":{}", dns))
            .unwrap_or_default();
        // Use /24 netmask for rootless pasta (10.0.2.0/24) or bridged (172.30.x.0/24)
        boot_args.push_str(&format!(
            "ip={}::{}:255.255.255.0::eth0:off{}",
            guest_ip_clean, gateway_clean, dns_suffix
        ));
    }

    // IPv6 configuration via kernel cmdline (for rootless networking)
    // Format: ipv6=<client>|<gateway>[|local] - parsed by fc-agent to configure eth0
    // Uses | as delimiter since : is part of IPv6 addresses
    if let (Some(guest_ipv6), Some(host_ipv6)) =
        (&network_config.guest_ipv6, &network_config.host_ipv6)
    {
        if !boot_args.is_empty() {
            boot_args.push(' ');
        }
        boot_args.push_str(&format!("ipv6={}|{}", guest_ipv6, host_ipv6));
        // fc-agent installs no default route: the gateway is all the guest reaches.
        if network_config.guest_ipv6_local_only {
            boot_args.push_str("|local");
        }
    }

    // Pass DNS servers to guest for resolv.conf configuration: the mode's
    // DNS choice recorded in network_config (pasta forwarder, the bridged
    // first-hashed-host_dns entry threaded at network construction, or the
    // --dns override), else the hashed host fallback resolved at config
    // construction (#821).
    {
        let (host_dns, dns_search) = match &launch_config.given_dns {
            Some(given) => (&given.servers, &given.search_domains),
            None => (&launch_config.host_dns, &launch_config.dns_search),
        };
        let dns = guest_dns(network_config.dns_server.as_deref(), host_dns, dns_search);

        if !dns.servers.is_empty() {
            if !boot_args.is_empty() {
                boot_args.push(' ');
            }
            // Use | delimiter since : is part of IPv6 addresses
            boot_args.push_str(&format!("fcvm_dns={}", dns.servers.join("|")));
        }

        // Pass search domains for short hostname resolution
        if !dns.search.is_empty() {
            if !boot_args.is_empty() {
                boot_args.push(' ');
            }
            boot_args.push_str(&format!("fcvm_dns_search={}", dns.search.join("|")));
        }
    }

    // Enable fc-agent strace debugging if requested
    if launch_config.agent_strace {
        if !boot_args.is_empty() {
            boot_args.push(' ');
        }
        boot_args.push_str("fc_agent_strace=1");
        info!("fc-agent strace debugging enabled - output will be in /tmp/fc-agent.strace");
    }

    // Additional boot args from RuntimeConfig (kernel profile) or FCVM_BOOT_ARGS env var
    if let Some(ref extra) = launch_config.extra_boot_args {
        if !boot_args.is_empty() {
            boot_args.push(' ');
        }
        boot_args.push_str(extra);
    }

    // Pass FUSE reader count to fc-agent via kernel command line (from RuntimeConfig or env)
    if let Some(ref readers) = launch_config.fuse_readers {
        if !boot_args.is_empty() {
            boot_args.push(' ');
        }
        boot_args.push_str(&format!("fuse_readers={}", readers));
    }

    // Pass FUSE trace rate to fc-agent via kernel command line.
    if let Some(ref rate) = launch_config.fuse_trace_rate {
        if !boot_args.is_empty() {
            boot_args.push(' ');
        }
        boot_args.push_str(&format!("fuse_trace_rate={}", rate));
    }

    // Pass guest failpoints to fc-agent via kernel command line (test-only
    // deterministic-interleaving instrumentation — see the failpoint crate).
    // Validated up front: guest specs are sleep or burn only and whitespace-free, and a
    // bad spec must fail the run before a VM boots, not silently un-arm a test.
    if let Some(ref spec) = launch_config.guest_failpoint {
        if let Err(e) = failpoint::validate_guest_spec(spec) {
            panic!("invalid FCVM_GUEST_FAILPOINT: {e}");
        }
        if !boot_args.is_empty() {
            boot_args.push(' ');
        }
        boot_args.push_str(&format!("fcvm_failpoint={}", spec));
    }

    // Pass FUSE max_write to fc-agent via kernel command line.
    if let Some(ref max_write) = launch_config.fuse_max_write {
        if !boot_args.is_empty() {
            boot_args.push(' ');
        }
        boot_args.push_str(&format!("fuse_max_write={}", max_write));
    }

    // Pass FUSE writeback cache disable flag to fc-agent via kernel command line.
    if launch_config.no_writeback_cache {
        if !boot_args.is_empty() {
            boot_args.push(' ');
        }
        boot_args.push_str("no_writeback_cache=1");
    }

    boot_args
}

/// Attach the read-only virtio-pmem devices (--pmem) in order, so device N is
/// /dev/pmemN in the guest. Firecracker is given each device's pmem store entry, never
/// the image the user named: `PmemStore::attach_path` refuses any other path.
pub(super) async fn attach_pmem_devices(
    args: &RunArgs,
    hv: &mut dyn crate::hypervisor::Hypervisor,
) -> Result<Vec<crate::state::types::PmemDevice>> {
    let resolved: Vec<String> = args.pmem_devices.iter().map(|d| d.spec()).collect();
    ensure!(
        resolved == args.pmem,
        "the --pmem specs {:?} were not resolved into the pmem store (resolved: {resolved:?})",
        args.pmem
    );
    if args.pmem_devices.is_empty() {
        return Ok(Vec::new());
    }
    let store = crate::storage::pmem_store::PmemStore::open(&crate::paths::data_dir())?;
    for (i, device) in args.pmem_devices.iter().enumerate() {
        let path_on_host = store.attach_path(device)?;
        info!(
            "Adding pmem device: {} (store copy {}) -> /dev/pmem{} -> {} (ro, dax)",
            device.source, device.path, i, device.mount_path
        );
        hv.add_pmem(&crate::hypervisor::PmemSpec {
            id: format!("pmem{i}"),
            path_on_host,
            is_read_only: true,
        })
        .await
        .with_context(|| {
            format!(
                "attaching pmem device {} (copy of {})",
                device.path, device.source
            )
        })?;
    }
    Ok(args.pmem_devices.clone())
}

/// Attach extra disks (--disk, --disk-dir, image archive) to the VM.
///
/// Returns the list of extra disks and optionally the image archive device path.
#[allow(clippy::too_many_arguments)]
pub(super) async fn attach_extra_disks(
    args: &RunArgs,
    hv: &mut dyn crate::hypervisor::Hypervisor,
    // The VM's disk directory (`paths::vm_disk_dir`), whose `disks/` holds the images.
    disk_dir: &std::path::Path,
    image_disk_path: Option<&std::path::Path>,
    image_disk_identity: Option<&str>,
    image_disk_read_only: bool,
    rebuild_disk_dir_images: bool,
    vm_id: &str,
) -> Result<(Vec<crate::state::types::ExtraDisk>, Option<String>)> {
    let mut extra_disks = Vec::new();

    // Extra disks (appear as /dev/vdb, /dev/vdc, etc.)
    // Parse format: HOST_PATH:GUEST_MOUNT[:ro]
    for (i, disk_spec) in args.disk.iter().enumerate() {
        // Check for :ro suffix
        let (spec_without_ro, read_only) = if disk_spec.ends_with(":ro") {
            (&disk_spec[..disk_spec.len() - 3], true)
        } else {
            (disk_spec.as_str(), false)
        };

        // Split HOST_PATH:GUEST_MOUNT
        let parts: Vec<&str> = spec_without_ro.splitn(2, ':').collect();
        if parts.len() != 2 {
            anyhow::bail!(
                "Invalid disk spec '{}'. Expected format: HOST_PATH:GUEST_MOUNT[:ro]",
                disk_spec
            );
        }
        let path_str = parts[0];
        let mount_path = parts[1].to_string();

        // Validate mount path is absolute
        if !mount_path.starts_with('/') {
            anyhow::bail!(
                "Disk mount path must be absolute: {} (got '{}')",
                disk_spec,
                mount_path
            );
        }

        let drive_id = format!("disk{}", i);
        let disk_path = std::path::Path::new(path_str);
        if !disk_path.exists() {
            anyhow::bail!("Disk not found: {}", disk_path.display());
        }
        let abs_path = disk_path.canonicalize().context(format!(
            "Failed to resolve disk path: {}",
            disk_path.display()
        ))?;

        extra_disks.push(crate::state::types::ExtraDisk {
            path: abs_path.display().to_string(),
            mount_path: mount_path.clone(),
            read_only,
        });

        info!(
            "Adding extra disk: {} -> /dev/vd{} -> {} ({})",
            abs_path.display(),
            (b'b' + i as u8) as char,
            mount_path,
            if read_only { "ro" } else { "rw" }
        );
        hv.add_drive(&crate::hypervisor::DriveSpec {
            drive_id: drive_id.clone(),
            path_on_host: abs_path.clone(),
            is_root_device: false,
            is_read_only: read_only,
        })
        .await?;
    }

    // Process --disk-dir: create disk images from directories
    // Images are stored in VM's data directory (cleaned up on exit)
    let disk_offset = args.disk.len();
    for (i, dir_spec) in args.disk_dir.iter().enumerate() {
        // Check for :ro suffix
        let (spec_without_ro, read_only) = if dir_spec.ends_with(":ro") {
            (&dir_spec[..dir_spec.len() - 3], true)
        } else {
            (dir_spec.as_str(), false)
        };

        // Split HOST_DIR:GUEST_MOUNT
        let parts: Vec<&str> = spec_without_ro.splitn(2, ':').collect();
        if parts.len() != 2 {
            anyhow::bail!(
                "Invalid disk-dir spec '{}'. Expected format: HOST_DIR:GUEST_MOUNT[:ro]",
                dir_spec
            );
        }
        // A read-only directory resolved for the snapshot key is built from its private
        // copy, whose hash was checked against the key's, so the image holds exactly the
        // content the key names.
        let host_dir = std::path::Path::new(parts[0]);
        let source_dir = args
            .resolved_extra_disks
            .as_ref()
            .and_then(|r| r.disk_dirs.get(i))
            .and_then(Option::as_ref)
            .map_or(host_dir, |staged| staged.source.as_path());
        let mount_path = parts[1].to_string();

        // Validate mount path is absolute
        if !mount_path.starts_with('/') {
            anyhow::bail!(
                "Disk mount path must be absolute: {} (got '{}')",
                dir_spec,
                mount_path
            );
        }

        // Create disk image in VM's disk directory. On an in-place reboot relaunch
        // the image already exists and holds the guest's writes — rebuilding it from
        // the host directory would silently destroy them, so the relaunch re-attaches
        // the existing image instead.
        let disk_idx = disk_offset + i;
        let image_path = disk_dir
            .join("disks")
            .join(format!("disk-dir-{}.raw", disk_idx));
        if rebuild_disk_dir_images || !image_path.exists() {
            // Checked only when the image is built: a relaunch re-attaches the existing
            // image and never reads the directory, whose staged copy is gone by then.
            if !source_dir.is_dir() {
                anyhow::bail!(
                    "Source directory does not exist or is not a directory: {}",
                    source_dir.display()
                );
            }
            // The image is in the VM's runtime directory, which the VM's owner record names.
            // du, truncate and mkfs.ext4 hold that owner's lock, so a reclaim pass leaves the
            // directory alone until they exit, even when this process is killed first (#1316).
            let owner = crate::reclaim::holder(vm_id)?;
            super::image::create_disk_from_dir(source_dir, &image_path, false, Some(&owner))
                .await?;
        } else {
            info!(
                image = %image_path.display(),
                "re-attaching existing disk-dir image (in-place relaunch preserves guest writes)"
            );
        }

        let drive_id = format!("disk{}", disk_idx);

        extra_disks.push(crate::state::types::ExtraDisk {
            path: image_path.display().to_string(),
            mount_path: mount_path.clone(),
            read_only,
        });

        info!(
            "Adding disk from dir: {} -> {} -> /dev/vd{} -> {} ({})",
            host_dir.display(),
            image_path.display(),
            (b'b' + disk_idx as u8) as char,
            mount_path,
            if read_only { "ro" } else { "rw" }
        );
        hv.add_drive(&crate::hypervisor::DriveSpec {
            drive_id: drive_id.clone(),
            path_on_host: image_path.clone(),
            is_root_device: false,
            is_read_only: read_only,
        })
        .await?;
    }

    // Attach image disk as a block device.
    let image_device = if let Some(disk_path) = image_disk_path {
        let disk_idx = args.disk.len() + args.disk_dir.len();
        let drive_id = format!("disk{}", disk_idx);
        let device = super::image_delivery::image_device_path(
            false,
            args.disk.len(),
            args.disk_dir.len(),
            0,
        );

        info!(
            "Attaching image disk as block device: {} -> {} (read_only={})",
            disk_path.display(),
            device,
            image_disk_read_only,
        );
        hv.add_drive(&crate::hypervisor::DriveSpec {
            drive_id: drive_id.clone(),
            path_on_host: disk_path.to_path_buf(),
            is_root_device: false,
            is_read_only: image_disk_read_only,
        })
        .await?;
        // The snapshot key was computed from a stat of this path; the VMM just
        // opened it. Verify the same build is still there so a concurrent
        // delete-and-rebuild between the two cannot pair a key (and the
        // snapshot it will create) with a different disk's layer link IDs.
        if let Some(expected) = image_disk_identity {
            crate::utils::verify_image_disk_identity(disk_path, expected)?;
        }
        Some(device)
    } else {
        None
    };

    Ok((extra_disks, image_device))
}

/// Attach the image disk as a read-only virtio-pmem device, after the `--pmem` images so
/// they keep their names. Returns the guest device.
async fn attach_pmem_image_disk(
    args: &RunArgs,
    hv: &mut dyn crate::hypervisor::Hypervisor,
    disk: &std::path::Path,
    identity: Option<&str>,
    pmem_images: usize,
) -> Result<String> {
    let device = super::image_delivery::image_device_path(
        true,
        args.disk.len(),
        args.disk_dir.len(),
        pmem_images,
    );
    info!(
        "Attaching image disk as virtio-pmem: {} -> {}",
        disk.display(),
        device
    );
    hv.add_pmem(&crate::hypervisor::PmemSpec {
        id: "image_disk".to_string(),
        path_on_host: disk.to_path_buf(),
        is_read_only: true,
    })
    .await?;
    // As for the drive: the VMM has opened the path the snapshot key was computed from.
    if let Some(expected) = identity {
        crate::utils::verify_image_disk_identity(disk, expected)?;
    }
    Ok(device)
}

/// The driver image's drive comes after the --disk drives, the --disk-dir drives and
/// the image disk, in that order (`attach_extra_disks`), so none of them moves.
fn gpu_driver_drive_index(disks: usize, disk_dirs: usize, has_image_disk: bool) -> usize {
    disks + disk_dirs + usize::from(has_image_disk)
}

/// Firecracker drive id of the NVIDIA driver image. Firecracker refuses an id with
/// anything but ASCII letters, digits and underscores (400 "API Resource IDs can only
/// contain alphanumeric characters and underscores").
const GPU_DRIVER_DRIVE_ID: &str = "gpu_driver";

/// Attach the NVIDIA driver image read-only as virtio-blk drive `index` (after the
/// extra disks and the image disk, so their device names do not move) and return
/// its guest device. fc-agent mounts it at boot (`Plan.gpu_driver`).
async fn attach_gpu_driver_image(
    hv: &mut dyn crate::hypervisor::Hypervisor,
    image: &std::path::Path,
    index: usize,
) -> Result<String> {
    let device = virtio_blk_device(index)?;
    info!(image = %image.display(), %device, "attaching the NVIDIA driver image read-only");
    hv.add_drive(&crate::hypervisor::DriveSpec {
        drive_id: GPU_DRIVER_DRIVE_ID.to_string(),
        path_on_host: image.to_path_buf(),
        is_root_device: false,
        is_read_only: true,
    })
    .await?;
    Ok(device)
}

/// The guest name of the `index`th extra virtio-blk drive: the root drive is
/// /dev/vda, so drive 0 is /dev/vdb.
fn virtio_blk_device(index: usize) -> Result<String> {
    let letter = u8::try_from(index)
        .ok()
        .and_then(|i| b'b'.checked_add(i))
        .filter(|l| *l <= b'z')
        .with_context(|| format!("extra drive {index} has no /dev/vdX name"))?;
    Ok(format!("/dev/vd{}", letter as char))
}

/// Candidate paths for the host's chrony configuration, most specific first.
const HOST_CHRONY_CONFS: &[&str] = &["/etc/chrony/chrony.conf", "/etc/chrony.conf"];

/// Used when the host has no chrony configuration of its own, so a guest is never
/// left with zero time sources. Matches the pool baked into the VM rootfs.
const DEFAULT_NTP_POOL: &str = "pool.ntp.org";

/// Cap on NTP addresses shipped to a guest. A `pool` directive resolves to many
/// addresses and chronyd needs only a handful to discipline a clock.
const NTP_SERVER_LIMIT: usize = 4;

/// How long a launch waits for the names of the host's NTP servers. A lookup that works
/// takes milliseconds (see [`host_ntp_servers`]); in a container whose resolver has no
/// answer for [`DEFAULT_NTP_POOL`] it took 30 s, all of it on the launch path.
const NTP_LOOKUP_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long before the launch's limit the direct lookup of an NTP name gives up, with what it
/// has: its threads start after the launch's deadline was set.
const NTP_DIRECT_MARGIN: std::time::Duration = std::time::Duration::from_millis(200);

/// Extract the `server`/`pool` hostnames from a chrony configuration.
///
/// Both directives are collected: some distributions (Ubuntu included) ship only
/// `pool` lines, and a guest that ignored those would end up with no time source.
fn parse_chrony_servers(conf: &str) -> Vec<String> {
    conf.lines()
        .map(str::trim)
        // chrony treats a line starting with '!', ';', '#' or '%' as a comment.
        // Without this, a commented-out server is propagated into the guest as a real one.
        .filter(|line| !line.starts_with(['!', ';', '#', '%']))
        .filter_map(|line| {
            // Directive names are case-INSENSITIVE in chrony.conf, and the separator is
            // any run of whitespace, not one space. `strip_prefix("server ")` missed
            // `SERVER\tntp.example` entirely — and because the caller treats "no matches"
            // as "this host has no NTP servers", the guest silently ends up with ZERO
            // sources and a clock free to drift. Same failure shape as reading a config
            // path that is never mounted: no error, no log, just nothing.
            let mut parts = line.split_whitespace();
            let directive = parts.next()?;
            if !directive.eq_ignore_ascii_case("server") && !directive.eq_ignore_ascii_case("pool")
            {
                return None;
            }
            parts.next().map(str::to_string)
        })
        .collect()
}

/// Whether an NTP address the HOST uses is meaningful inside a guest.
///
/// A guest lives in its own network namespace, so a host-scoped address is not the
/// same machine there: loopback would point the guest at itself, and link-local
/// (notably AWS's `169.254.169.123` time service) does not route out of the guest's
/// namespace. Shipping either would give every guest a source that can never become
/// reachable, which reads in `chronyc sources` exactly like a working configuration.
fn guest_reachable_ntp(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified()
        }
        std::net::IpAddr::V6(v6) => {
            // fe80::/10 — `is_unicast_link_local` is still unstable, so test the prefix.
            let link_local = (v6.segments()[0] & 0xffc0) == 0xfe80;
            !v6.is_loopback() && !link_local && !v6.is_unspecified()
        }
    }
}

/// The NTP addresses a guest gets: at most `NTP_SERVER_LIMIT`, guest-reachable, without
/// repeats, alternating between IPv6 and IPv4 while both remain.
///
/// A guest may reach only one family: a routed VM has no IPv4 egress, and a VM without
/// `--enable-ipv6` none over IPv6. Taking the first addresses in resolver order gave a
/// routed GPU guest four IPv4 addresses of `ntp.ubuntu.com` (it has four A records), so
/// its chronyd reached none of them and the clock kept whatever error the restore left
/// it with: 0.3 to 1.0 s behind on the GPU wall, for the life of the VM.
fn pick_ntp_addresses(resolved: impl IntoIterator<Item = std::net::IpAddr>) -> Vec<String> {
    let mut v6 = Vec::new();
    let mut v4 = Vec::new();
    for ip in resolved.into_iter().filter(guest_reachable_ntp) {
        let family = if ip.is_ipv6() { &mut v6 } else { &mut v4 };
        if !family.contains(&ip) {
            family.push(ip);
        }
    }
    let (mut v6, mut v4) = (v6.into_iter(), v4.into_iter());
    let mut picked = Vec::new();
    while picked.len() < NTP_SERVER_LIMIT {
        let next: Vec<_> = [v6.next(), v4.next()].into_iter().flatten().collect();
        if next.is_empty() {
            break;
        }
        picked.extend(next.into_iter().map(|ip| ip.to_string()));
    }
    picked.truncate(NTP_SERVER_LIMIT);
    picked
}

/// The host's NTP servers, resolved to addresses, for the guest's chronyd.
///
/// The guest cannot read the host's chrony.conf — nothing mounts the host's /etc into
/// a VM — so the boot plan carries the servers instead. Resolution happens here, on
/// the host, for the same reason proxy URLs are resolved here: the guest writes each
/// one as a `server <addr>` directive in chrony.conf, and an address needs no guest-side DNS.
///
/// This is a blocking lookup on the launch path, so it was measured rather than
/// assumed: 0.2-0.5ms warm and 5.5ms on the first (cold-resolver) call on a c7g box
/// whose host chronyd keeps these names in the local resolver cache. That is in line
/// with the launch path's existing millisecond-scale steps. Every configured name is
/// resolved (Ubuntu's config names one pool), so that both families are known before
/// `pick_ntp_addresses` chooses. A name with no answer within [`NTP_LOOKUP_LIMIT`] is left
/// out: a guest without NTP servers still gets the host's time. Each name is also asked of
/// every name server of the host at once ([`resolve_ntp_names`]), so a silent first server,
/// on which the system resolver waits 5 s, does not cost the lookup (#2718).
fn host_ntp_servers() -> Vec<String> {
    let names = HOST_CHRONY_CONFS
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
        .map(|conf| parse_chrony_servers(&conf))
        .filter(|names| !names.is_empty())
        .unwrap_or_else(|| {
            debug!("no NTP servers in host chrony config; using {DEFAULT_NTP_POOL}");
            vec![DEFAULT_NTP_POOL.to_string()]
        });

    let addrs = pick_ntp_addresses(resolve_ntp_names(
        names,
        crate::network::host_name_servers(),
        crate::network::DNS_PORT,
        NTP_LOOKUP_LIMIT,
        |name| {
            let addrs = std::net::ToSocketAddrs::to_socket_addrs(&(name, 123u16))?;
            Ok(addrs.map(|a| a.ip()).collect())
        },
    ));
    if addrs.is_empty() {
        warn!("no host NTP servers resolved; guest clock will rely on host-time sync only");
    }
    addrs
}

/// The addresses of `names` within `limit` ([`resolve_within`]). Each name is asked of the
/// system resolver (`system`, which also knows the hosts file and the search domains) and of
/// every one of `servers` on `port` at the same time, and the first of the two that has
/// addresses for it answers. The direct lookup ends [`NTP_DIRECT_MARGIN`] before `limit`, so
/// what it has by then reaches the caller before the caller stops listening.
fn resolve_ntp_names(
    names: Vec<String>,
    servers: Vec<String>,
    port: u16,
    limit: std::time::Duration,
    system: impl Fn(&str) -> std::io::Result<Vec<std::net::IpAddr>> + Clone + Send + 'static,
) -> Vec<std::net::IpAddr> {
    resolve_within(limit, names, move |name| {
        if let Ok(address) = name.parse::<std::net::IpAddr>() {
            return Ok(vec![address]);
        }
        let (say, said) = std::sync::mpsc::channel();
        let (asked, ask) = (name.to_string(), system.clone());
        let to_system = say.clone();
        std::thread::Builder::new()
            .name("fcvm-ntp-lookup".to_string())
            .spawn(move || {
                let _ = to_system.send(ask(&asked));
            })?;
        let (asked, servers) = (name.to_string(), servers.clone());
        std::thread::Builder::new()
            .name("fcvm-ntp-lookup".to_string())
            .spawn(move || {
                let _ = say.send(crate::network::lookup_everywhere(
                    &asked,
                    &servers,
                    port,
                    limit.saturating_sub(NTP_DIRECT_MARGIN),
                ));
            })?;
        let mut failed = None;
        for answer in said {
            match answer {
                Ok(addrs) if !addrs.is_empty() => return Ok(addrs),
                Ok(_) => {}
                Err(e) => failed = Some(e),
            }
        }
        Err(failed.unwrap_or_else(|| std::io::Error::other(format!("no address for {name}"))))
    })
}

/// The addresses of `names`, in their order, that `resolve` has within `limit` for all of
/// them. The system resolver cannot be interrupted, so each name is resolved on a thread of
/// its own, and one still at it when the time is up is left behind to end by itself.
fn resolve_within(
    limit: std::time::Duration,
    names: Vec<String>,
    resolve: impl Fn(&str) -> std::io::Result<Vec<std::net::IpAddr>> + Clone + Send + 'static,
) -> Vec<std::net::IpAddr> {
    let deadline = std::time::Instant::now() + limit;
    let lookups: Vec<_> = names
        .into_iter()
        .map(|name| {
            let (done, answer) = std::sync::mpsc::channel();
            let (resolve, asked) = (resolve.clone(), name.clone());
            let started = std::thread::Builder::new()
                .name("fcvm-ntp-lookup".to_string())
                .spawn(move || {
                    // The launch stops listening at its deadline.
                    let _ = done.send(resolve(&asked));
                });
            (name, started.map(|_| answer))
        })
        .collect();
    let mut resolved = Vec::new();
    for (name, answer) in lookups {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let addrs = answer.and_then(|answer| {
            answer
                .recv_timeout(left)
                .map_err(|_| std::io::Error::other(format!("no answer within {limit:?}")))?
        });
        match addrs {
            Ok(addrs) => resolved.extend(addrs),
            Err(e) => warn!(server = %name, error = %e, "failed to resolve host NTP server"),
        }
    }
    resolved
}

/// The proxies a guest is given, at boot and at every restore: [`guest_proxies`] and the
/// host's `no_proxy`. `env` reads one host variable.
pub(crate) fn guest_proxy(
    network_config: &crate::network::NetworkConfig,
    network_mode: crate::firecracker::FcNetworkMode,
    env: impl Fn(&str) -> Option<String>,
) -> crate::commands::common::GuestProxy {
    let (http_proxy, https_proxy) = guest_proxies(network_config, network_mode, |name| env(name));
    crate::commands::common::GuestProxy {
        http_proxy,
        https_proxy,
        no_proxy: env("no_proxy").or_else(|| env("NO_PROXY")),
    }
}

/// The `(http_proxy, https_proxy)` URLs a guest is given: the network's proxy for each
/// scheme (its HTTPS proxy, else its HTTP one, for HTTPS), or else the host's proxy
/// variables (`env`), with the host name resolved to an address and a
/// loopback address made one the guest can reach (`reachable_from_guest`).
fn guest_proxies(
    network_config: &crate::network::NetworkConfig,
    network_mode: crate::firecracker::FcNetworkMode,
    env: impl Fn(&str) -> Option<String>,
) -> (Option<String>, Option<String>) {
    if network_config.proxy.is_some() {
        // The host's proxies are for the host's network, which a guest with `--proxy` is not on.
        return (None, None);
    }
    let reachable = |url: String| reachable_from_guest(url, network_config, network_mode);
    let http_proxy = network_config
        .http_proxy
        .clone()
        .or_else(|| env("http_proxy"))
        .or_else(|| env("HTTP_PROXY"))
        .and_then(|url| resolve_proxy_url(&url))
        .map(reachable);
    let https_proxy = network_config
        .https_proxy
        .clone()
        .or_else(|| network_config.http_proxy.clone())
        .or_else(|| env("https_proxy"))
        .or_else(|| env("HTTPS_PROXY"))
        .or_else(|| env("http_proxy"))
        .or_else(|| env("HTTP_PROXY"))
        .and_then(|url| resolve_proxy_url(&url))
        .map(reachable);
    (http_proxy, https_proxy)
}

/// A proxy URL whose host is the host's loopback names the guest's own loopback inside
/// the guest. A rootless guest reaches the host's loopback at its gateway, because pasta
/// translates the gateway address to the host's loopback (its `--map-host-loopback`
/// default, which fcvm leaves on), so 127.0.0.1 becomes the IPv4 gateway and ::1 the
/// IPv6 one. The other modes have no such path, and another loopback address (pasta
/// translates to 127.0.0.1 only) has none in any mode: those URLs are passed on as they
/// are, with a warning that the guest cannot use them.
fn reachable_from_guest(
    url: String,
    network_config: &crate::network::NetworkConfig,
    network_mode: crate::firecracker::FcNetworkMode,
) -> String {
    use std::net::{Ipv4Addr, Ipv6Addr};
    let Ok(mut parsed) = Url::parse(&url) else {
        return url;
    };
    let rootless = matches!(network_mode, crate::firecracker::FcNetworkMode::Rootless);
    let gateway = match parsed.host() {
        Some(url::Host::Ipv4(ip)) if ip == Ipv4Addr::LOCALHOST && rootless => {
            network_config.host_ip.clone()
        }
        Some(url::Host::Ipv6(ip)) if ip == Ipv6Addr::LOCALHOST && rootless => network_config
            .host_ipv6
            .as_ref()
            .map(|gateway| format!("[{gateway}]")),
        Some(url::Host::Ipv4(ip)) if ip.is_loopback() => None,
        Some(url::Host::Ipv6(ip)) if ip.is_loopback() => None,
        _ => return url,
    };
    match gateway {
        Some(gateway) if parsed.set_host(Some(&gateway)).is_ok() => parsed.to_string(),
        _ => {
            warn!(
                proxy_host = ?parsed.host_str(),
                network = ?network_mode,
                "the host's proxy is on a loopback address this guest cannot reach; the guest \
                 gets the URL unchanged and its connections through it will fail"
            );
            url
        }
    }
}

/// Build the boot-plan JSON (the `latest` object served to fc-agent).
///
/// Used by both transports: MMDS (`hv.publish_boot_plan`) and vsock
/// (`spawn_bootplan_listener`). User-input fields come from `launch_config`
/// (part of snapshot cache key); runtime-only values (network, proxies,
/// timestamps) are computed here.
pub(super) fn build_boot_plan_json(
    launch_config: &crate::firecracker::FirecrackerConfig,
    network_config: &crate::network::NetworkConfig,
    vm_state: &VmState,
    volume_mappings: &[VolumeMapping],
    image_device: Option<String>,
    gpu_driver_device: Option<String>,
    await_gpu_restore: bool,
) -> serde_json::Value {
    // Build volume mount info for MMDS
    // Format: { guest_path, vsock_port, read_only }
    let volumes: Vec<serde_json::Value> = volume_mappings
        .iter()
        .enumerate()
        .map(|(idx, v)| {
            serde_json::json!({
                "guest_path": v.guest_path,
                "vsock_port": VSOCK_VOLUME_PORT_BASE + idx as u32,
                "read_only": v.read_only,
            })
        })
        .collect();

    // Build extra disk info for MMDS
    // Format: { device, mount_path, read_only }
    // Disks are added as /dev/vdb, /dev/vdc, etc.
    let extra_disks: Vec<serde_json::Value> = vm_state
        .config
        .extra_disks
        .iter()
        .enumerate()
        .map(|(idx, disk)| {
            serde_json::json!({
                "device": format!("/dev/vd{}", (b'b' + idx as u8) as char),
                "mount_path": &disk.mount_path,
                "read_only": disk.read_only,
            })
        })
        .collect();

    // virtio-pmem mounts, always read-only with DAX. Devices are added in this
    // order, so device N is /dev/pmemN.
    let pmem_mounts: Vec<serde_json::Value> = vm_state
        .config
        .pmem_devices
        .iter()
        .enumerate()
        .map(|(idx, device)| {
            serde_json::json!({
                "device": format!("/dev/pmem{idx}"),
                "mount_path": &device.mount_path,
            })
        })
        .collect();

    // NFS mounts for guest
    // Format: { host_ip, host_path, mount_path, read_only }
    let nfs_mounts: Vec<serde_json::Value> = vm_state
        .config
        .nfs_shares
        .iter()
        .map(|share| {
            serde_json::json!({
                "host_ip": network_config.host_ip.as_ref().unwrap_or(&"".to_string()),
                "host_path": &share.host_path,
                "mount_path": &share.mount_path,
                "read_only": share.read_only,
            })
        })
        .collect();

    // Resolve proxy URLs: runtime behavior, not part of the cache key. A restore gives
    // the guest its own run's the same way (`RestoreIdentity::proxy`).
    let crate::commands::common::GuestProxy {
        http_proxy,
        https_proxy,
        no_proxy,
    } = guest_proxy(network_config, launch_config.network_mode, |name: &str| {
        std::env::var(name).ok()
    });

    let (subuid_range, subgid_range) = if launch_config.user.is_some() {
        (get_host_subuid_range(), get_host_subgid_range())
    } else {
        (None, None)
    };

    let runtime = crate::firecracker::MmdsRuntime {
        volumes,
        extra_disks,
        nfs_mounts,
        pmem_mounts,
        image_device,
        gpu_driver_device,
        await_gpu_restore,
        http_proxy,
        https_proxy,
        no_proxy,
        subuid_start: subuid_range.map(|(start, _)| start),
        subuid_count: subuid_range.map(|(_, count)| count),
        subgid_start: subgid_range.map(|(start, _)| start),
        subgid_count: subgid_range.map(|(_, count)| count),
        host_clock: crate::utils::host_clock_now(),
        ntp_servers: host_ntp_servers(),
        transparent_hugepage: vm_state.config.guest_thp.clone(),
        guest_mtu: network_config.guest_mtu,
        gateway_through_egress_proxy: network_config.gateway_through_egress_proxy.unwrap_or(false),
        guest_tcp_direct: network_config
            .guest_tcp_direct
            .load(std::sync::atomic::Ordering::Acquire),
    };

    launch_config.to_mmds_json(runtime)
}

/// Where every change to /etc/exports.d and every `exportfs -ra` takes its lock.
const NFS_EXPORTS_LOCK: &str = "/run/lock/fcvm-nfs-exports.lock";

/// Hold the host-wide NFS exports lock. `exportfs -ra` reads every file in
/// /etc/exports.d and then makes the kernel's export table match what it read, so
/// two of them at once, one by a VM writing its export and one by a VM removing its
/// own, can each undo the other's change: the newer export is dropped and that
/// guest's mount never answers. Two clones of one NFS snapshot starting together did
/// that (#1009).
async fn lock_nfs_exports() -> Result<nix::fcntl::Flock<std::fs::File>> {
    tokio::task::spawn_blocking(|| {
        crate::paths::ensure_dir("/run/lock").ok();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(NFS_EXPORTS_LOCK)
            .with_context(|| format!("opening {NFS_EXPORTS_LOCK}"))?;
        nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusive)
            .map_err(|(_, error)| error)
            .with_context(|| format!("locking {NFS_EXPORTS_LOCK}"))
    })
    .await
    .context("joining the NFS exports lock task")?
}

/// Set up NFS exports for VM.
/// Creates /etc/exports.d/fcvm-{vm_id}.exports and refreshes exportfs.
///
/// `client_spec` is the exports(5) client field — the source address the
/// host's nfsd sees. Baseline VMs connect directly with their guest IP;
/// clones behind in-namespace NAT arrive masqueraded as their veth IP.
/// `insecure` allows non-privileged source ports (needed for clones:
/// MASQUERADE may renumber the client's privileged port above 1023).
pub(crate) async fn setup_nfs_exports(
    vm_id: &str,
    shares: &[crate::state::types::NfsShare],
    client_spec: &str,
    insecure: bool,
) -> Result<()> {
    use std::io::Write;

    // Ensure NFS server is running
    let status = tokio::process::Command::new("systemctl")
        .args(["is-active", "nfs-server"])
        .output()
        .await?;

    if !status.status.success() {
        info!("Starting NFS server...");
        let start = tokio::process::Command::new("systemctl")
            .args(["start", "nfs-server"])
            .status()
            .await?;
        if !start.success() {
            anyhow::bail!("Failed to start NFS server. Run: sudo apt install nfs-kernel-server");
        }
    }

    // Create exports directory if needed
    crate::paths::ensure_dir_async("/etc/exports.d").await.ok();
    let _exports = lock_nfs_exports().await?;

    // Self-heal: drop fcvm export files whose exported directories no longer
    // exist (left behind when a VM was SIGKILLed before its cleanup ran).
    // Stale entries make `exportfs -ra` fail with "Failed to stat ..." and can
    // keep THIS VM's brand-new export from taking effect — the guest's hard
    // NFS mount then hangs forever.
    if let Ok(mut entries) = tokio::fs::read_dir("/etc/exports.d").await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.starts_with("fcvm-") || !name.ends_with(".exports") {
                continue;
            }
            let Ok(content) = tokio::fs::read_to_string(entry.path()).await else {
                continue;
            };
            let stale = content.lines().any(|line| {
                line.split_whitespace()
                    .next()
                    .is_some_and(|path| !std::path::Path::new(path).exists())
            });
            if stale {
                info!(
                    exports_file = %entry.path().display(),
                    "removing stale fcvm NFS exports (exported path no longer exists)"
                );
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }

    // Build exports file content
    let mut exports = String::new();
    for share in shares {
        let mut opts = if share.read_only {
            "ro,sync,no_subtree_check,no_root_squash".to_string()
        } else {
            "rw,sync,no_subtree_check,no_root_squash".to_string()
        };
        if insecure {
            opts.push_str(",insecure");
        }
        exports.push_str(&format!("{} {}({})\n", share.host_path, client_spec, opts));
    }

    // Write exports file
    let exports_path = format!("/etc/exports.d/fcvm-{}.exports", vm_id);
    let mut file = std::fs::File::create(&exports_path)?;
    file.write_all(exports.as_bytes())?;

    info!("Created NFS exports: {}", exports_path);

    // Refresh exports
    let refresh = tokio::process::Command::new("exportfs")
        .arg("-ra")
        .status()
        .await?;

    if !refresh.success() {
        // A failed refresh means this VM's export is not active; the guest's
        // hard NFS mount would hang until the test budget kills it. Fail
        // loudly instead.
        anyhow::bail!(
            "exportfs -ra failed; NFS export for {} is not active (check /etc/exports.d for stale entries)",
            exports_path
        );
    }

    Ok(())
}

/// Clean up NFS exports for VM.
///
/// NotFound is success because cleanup is idempotent.  Other removal failures and an
/// unsuccessful `exportfs -ra` are returned so finite lifecycle operations can verify that
/// no host registration remains.
pub(crate) async fn cleanup_nfs_exports(vm_id: &str) -> Result<()> {
    let exports_path = format!("/etc/exports.d/fcvm-{}.exports", vm_id);
    // Every VM's cleanup comes here, and only this VM writes its export: a VM without
    // one (every rootless VM) has nothing to remove and must not need the root-owned
    // lock, which an unprivileged process cannot open.
    if !std::path::Path::new(&exports_path).exists() {
        return Ok(());
    }
    let _exports = lock_nfs_exports().await?;
    match tokio::fs::remove_file(&exports_path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("removing NFS export {exports_path}"));
        }
    }

    let status = tokio::process::Command::new("exportfs")
        .arg("-ra")
        .status()
        .await
        .context("refreshing NFS exports after cleanup")?;
    if !status.success() {
        anyhow::bail!(
            "exportfs -ra failed after removing NFS export {} with status {}",
            exports_path,
            status
        );
    }

    debug!("Cleaned up NFS exports: {}", exports_path);
    Ok(())
}

/// Parameters for VM setup, grouping the many read-only inputs.
pub(super) struct VmSetupParams<'a> {
    /// From the run's [`crate::confine::resolve`]; the VMM is spawned under it.
    pub decision: crate::confine::Decision,
    pub args: &'a RunArgs,
    pub vm_id: &'a str,
    /// The VM's disk directory (`paths::vm_disk_dir`): its disks, and its VMM log when
    /// [`crate::firecracker::firecracker_log`] puts it there.
    pub disk_dir: &'a std::path::Path,
    /// The VM's runtime directory (`paths::vm_runtime_dir`): its sockets, its snapshot lock,
    /// and its VMM log when [`crate::firecracker::firecracker_log`] puts it there.
    pub runtime_dir: &'a std::path::Path,
    pub base_rootfs: &'a std::path::Path,
    pub socket_path: &'a std::path::Path,
    pub kernel_path: &'a std::path::Path,
    pub initrd_path: &'a std::path::Path,
    pub network_config: &'a crate::network::NetworkConfig,
    pub cmd_args: Option<Vec<String>>,
    pub volume_mappings: &'a [VolumeMapping],
    pub vsock_socket_path: &'a std::path::Path,
    pub image_disk_path: Option<&'a std::path::Path>,
    /// Attach that disk as virtio-pmem and not as a drive (`image_delivery`).
    pub image_disk_pmem: bool,
    pub fc_config: Option<crate::firecracker::FirecrackerConfig>,
    pub runtime_config: &'a crate::commands::common::RuntimeConfig,
    /// The launch's single GuestBootInputs resolution. When fc_config is None
    /// (snapshots disabled) the fallback launch config is built from this
    /// same copy instead of reading the host again mid-launch.
    pub boot_inputs: GuestBootInputs,
    /// Whether this is a `podman prepare`'s VM: it takes one full snapshot and ends.
    pub prepare: bool,
    /// Whether the VMM allocates and maps all guest memory before the guest starts.
    pub prefault_memory: bool,
}

/// How the VMM backs a cold-booted VM's memory.
#[derive(Debug, PartialEq, Eq)]
struct GuestMemoryPlan {
    /// Keep KVM's dirty log, which a diff snapshot of this VM reads.
    track_dirty_pages: bool,
    /// Advise the memory for the host's transparent huge pages.
    host_thp: bool,
}

/// The memory plan of a cold boot. `snapshots` is whether the run may take one.
///
/// A `podman prepare`'s VM takes one full snapshot of its whole memory and ends, so nothing
/// reads its dirty log. The log makes KVM map guest memory in 4 KiB pages, so each first write
/// to one is a fault of its own, and huge pages under it gain nothing. Without it the memory
/// is advised for the host's transparent huge pages: a first write then maps 2 MiB. A guest
/// that writes all of its memory while it boots (`init_on_free=1`) waits for those faults.
///
/// The advice is left out where it cannot apply or could cost more than it gains:
/// `--hugepages` memory is on huge pages already, Firecracker refuses it for a `--mem` that is
/// not a whole number of 2 MiB pages, a host kernel without transparent huge pages fails the
/// madvise, and on the `nested` (NV2) profile a change of the host's mapping (khugepaged
/// collapsing pages) can drop the inner guest's stage-2 mappings.
fn guest_memory_plan(
    snapshots: bool,
    prepare: bool,
    args: &RunArgs,
    nv2: bool,
    host_has_thp: bool,
) -> GuestMemoryPlan {
    GuestMemoryPlan {
        track_dirty_pages: snapshots && !prepare,
        host_thp: prepare
            && host_has_thp
            && !nv2
            && !args.hugepages
            && args.mem_mib().is_multiple_of(2),
    }
}

/// The host's transparent huge page setting; absent from a kernel built without them.
const HOST_THP: &str = "/sys/kernel/mm/transparent_hugepage/enabled";

/// Helper function that runs VM setup and returns VmManager on success.
/// This allows the caller to cleanup network resources on error.
/// For rootless mode, also returns the holder process that keeps the namespace alive.
///
/// On error, any Firecracker or namespace-holder process started by the failed setup
/// is killed and any NFS exports written for the VM are removed, so a partial setup
/// failure never leaks running processes or host export entries.
pub(super) async fn run_vm_setup(
    params: VmSetupParams<'_>,
    network: &mut dyn NetworkManager,
    state_manager: &StateManager,
    vm_state: &mut VmState,
) -> Result<(
    Box<dyn Hypervisor>,
    Option<tokio::process::Child>,
    super::types::RebootSpec,
    Option<tokio::task::JoinHandle<()>>,
)> {
    let vm_id = params.vm_id.to_string();

    // The inner setup publishes the Firecracker manager and holder process into these
    // slots as soon as they are created, so the error path below can kill them even
    // when the failure happens partway through configuration.
    let mut vm_manager_slot: Option<Box<dyn Hypervisor>> = None;
    let mut holder_slot: Option<tokio::process::Child> = None;
    // Inputs to replay the firecracker config on an in-place relaunch (guest reboot),
    // captured once the launch config is fully resolved.
    let mut reboot_spec_slot: Option<super::types::RebootSpec> = None;
    // Boot-plan vsock listener handle (Some only when serving the plan over vsock).
    let mut bootplan_handle_slot: Option<tokio::task::JoinHandle<()>> = None;

    let result = run_vm_setup_inner(
        params,
        network,
        state_manager,
        vm_state,
        &mut vm_manager_slot,
        &mut holder_slot,
        &mut reboot_spec_slot,
        &mut bootplan_handle_slot,
    )
    .await;

    if let Err(e) = result {
        // Firecracker and/or the namespace holder may already be running — kill them
        // so the failed setup doesn't leak processes (and the guest memory, TAP
        // device, and CoW disk they hold).
        if let Some(ref mut vm_manager) = vm_manager_slot {
            if let Err(kill_err) = vm_manager.kill().await {
                warn!("failed to kill VM process: {}", kill_err);
            }
        }
        if let Some(ref mut holder) = holder_slot {
            if let Err(kill_err) = holder.kill().await {
                warn!("failed to kill holder process: {}", kill_err);
            }
            let _ = holder.wait().await; // Clean up zombie
        }
        // Abort the boot-plan listener task if it was started.
        if let Some(handle) = bootplan_handle_slot.take() {
            handle.abort();
        }
        // NFS exports may have been written before the failing step; remove them
        // (no-op when the exports file was never created).
        if let Err(cleanup_error) = cleanup_nfs_exports(&vm_id).await {
            warn!("failed to clean NFS exports after VM setup error: {cleanup_error:#}");
        }
        return Err(e);
    }

    let vm_manager = vm_manager_slot.expect("run_vm_setup_inner sets vm_manager on success");
    let reboot_spec = reboot_spec_slot.expect("run_vm_setup_inner sets reboot_spec on success");
    Ok((vm_manager, holder_slot, reboot_spec, bootplan_handle_slot))
}

use crate::utils::SLOW_CONSOLE_BOOT_ARGS;

/// The extra kernel boot args a launch will actually append.
///
/// Resolves the kernel profile's `boot_args`, falling back to FCVM_BOOT_ARGS, after
/// [`SLOW_CONSOLE_BOOT_ARGS`] when this fcvm itself runs in a virtual machine: its
/// guest's console is then an exit to a VMM that is a guest's process. The profile's
/// own arguments come last, so one that sets `loglevel` keeps its value.
/// Resolved once at FirecrackerConfig construction (hashed);
/// build_runtime_boot_args emits the config's value, so the hashed value and
/// the applied value cannot drift.
///
/// `--free-page-reporting-kib` comes after them all: the kernel takes the last value.
pub(crate) fn effective_extra_boot_args(
    runtime_config: &crate::commands::common::RuntimeConfig,
    args: &RunArgs,
) -> Option<String> {
    let in_a_virtual_machine = crate::utils::runs_in_a_virtual_machine();
    if in_a_virtual_machine {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::info!(
                boot_args = SLOW_CONSOLE_BOOT_ARGS,
                "this fcvm runs in a virtual machine, so its guests boot with a quiet serial console"
            );
        });
    }
    extra_boot_args_for(
        runtime_config
            .boot_args
            .clone()
            .or_else(|| std::env::var("FCVM_BOOT_ARGS").ok()),
        in_a_virtual_machine,
        args.free_page_reporting_kib,
    )
}

/// Whether the snapshot key says that Firecracker's virtio devices are on PCI.
pub(crate) fn keyed_on_pci(
    backend: Backend,
    runtime_config: &crate::commands::common::RuntimeConfig,
) -> bool {
    backend == Backend::Firecracker
        && crate::gpu::pci_transport_enabled(runtime_config.effective_firecracker_args().as_deref())
}

/// [`effective_extra_boot_args`] for a launcher that runs in a virtual machine or not.
fn extra_boot_args_for(
    extra: Option<String>,
    in_a_virtual_machine: bool,
    reporting_block_kib: Option<u32>,
) -> Option<String> {
    let quiet = in_a_virtual_machine.then(|| SLOW_CONSOLE_BOOT_ARGS.to_string());
    let reporting = reporting_block_kib.map(|kib| {
        let order = (kib / 4).ilog2();
        format!("page_reporting.page_reporting_order={order}")
    });
    let all: Vec<String> = [quiet, extra, reporting].into_iter().flatten().collect();
    (!all.is_empty()).then(|| all.join(" "))
}

/// Guest-visible boot inputs read from the host, resolved once per
/// FirecrackerConfig construction. Each is forwarded to fc-agent on the
/// kernel cmdline and baked into the booted guest, so each is stored on the
/// config (and therefore in the snapshot key) and emitted from there by
/// build_runtime_boot_args (#821). A second read at emission time would be a
/// window for the guest to boot with a value the key never saw.
#[derive(Debug, Clone, Default)]
pub(crate) struct GuestBootInputs {
    /// The resolvers this launch may hand the guest, each carrying the search
    /// domains that belong to it.
    ///
    /// Grouped rather than flattened into two lists because the two are not
    /// independent: a short name is completed with a search domain and then
    /// asked of a resolver, so a domain is only meaningful against a resolver
    /// that knows it. Bridged forwards ONE resolver, and with a flat pair the
    /// server list could be narrowed while the whole merged search list
    /// stayed, sending a private suffix from an unselected source to the
    /// resolver that was selected (CWE-200). Grouped, a narrowing cannot drop
    /// a server without dropping its domains.
    pub dns: Vec<crate::network::ResolverGroup>,
    /// The servers of `dns` that did not answer this launch or that the guest cannot
    /// reach. The guest is not given them (`answering`). They stay in `dns` and so in the snapshot key: a restore
    /// gives its guest the servers that answer then, and one late answer must not
    /// make another snapshot.
    pub withheld_dns: Vec<String>,
    pub fuse_readers: Option<String>,
    pub fuse_trace_rate: Option<String>,
    pub fuse_max_write: Option<String>,
    pub no_writeback_cache: bool,
}

/// Boot inputs of a launch whose name servers are still being asked ([`GuestBootInputs::ask`]).
pub(crate) struct AskedBootInputs(tokio::task::JoinHandle<GuestBootInputs>);

impl AskedBootInputs {
    /// The inputs once every server has answered or its time is up.
    pub(crate) async fn answered(self) -> GuestBootInputs {
        self.0
            .await
            .expect("asking the host's name servers panicked")
    }
}

impl GuestBootInputs {
    /// Read the host state and env knobs that shape the guest at boot, and wait for the
    /// host's name servers ([`Self::ask`]).
    pub(crate) async fn resolve(
        dns_override: Option<&str>,
        runtime_config: &crate::commands::common::RuntimeConfig,
        network_mode: crate::firecracker::FcNetworkMode,
    ) -> Self {
        Self::ask(dns_override, runtime_config, network_mode)
            .answered()
            .await
    }

    /// Read the host state and env knobs that shape the guest at boot, and ask the host's
    /// name servers which of them answer. The question runs beside the caller, who takes
    /// the inputs with [`AskedBootInputs::answered`]: one silent server costs 100 ms.
    ///
    /// `dns_override` is --dns: when set it wins outright (hashed via
    /// FirecrackerConfig.dns_server), no host-derived resolv.conf value is
    /// emitted (neither the nameservers nor the search list), and hashing the
    /// host state anyway would only fragment cache keys between hosts whose
    /// guests boot identically.
    pub(crate) fn ask(
        dns_override: Option<&str>,
        runtime_config: &crate::commands::common::RuntimeConfig,
        network_mode: crate::firecracker::FcNetworkMode,
    ) -> AskedBootInputs {
        // Read each resolv.conf source once and derive both the nameservers and
        // the search domains from that one snapshot: two reads could disagree
        // mid-launch, and the key hashes what this launch saw (#821).
        let sources = crate::network::RESOLV_CONF_SOURCES.map(crate::network::ResolvSource::read);
        let inputs = Self::from_sources(dns_override, &sources, runtime_config);
        inputs.asking(network_mode, crate::network::silent_nameservers)
    }

    /// These inputs, with `silent` asked beside the caller ([`Self::withhold_dns`]).
    pub(crate) fn asking(
        mut self,
        network_mode: crate::firecracker::FcNetworkMode,
        silent: impl Fn(&[String]) -> Vec<String> + Send + 'static,
    ) -> AskedBootInputs {
        // Off the runtime's threads: it waits for the servers' answers.
        AskedBootInputs(tokio::task::spawn_blocking(move || {
            self.withhold_dns(network_mode, silent);
            self
        }))
    }

    /// Set `withheld_dns` for a guest of `network_mode`. `silent` says which of the servers
    /// it is given do not answer. It is asked about those the guest can reach: a routed
    /// guest reaches no IPv4 server and a bridged one no IPv6 server, so the quick answer
    /// of one must not cut short the wait for a server of use. The others are withheld
    /// too, except when the host has no server that the guest can reach.
    pub(super) fn withhold_dns(
        &mut self,
        network_mode: crate::firecracker::FcNetworkMode,
        silent: impl Fn(&[String]) -> Vec<String>,
    ) {
        use crate::firecracker::FcNetworkMode;
        let (reachable, others): (Vec<_>, Vec<_>) =
            self.host_dns()
                .into_iter()
                .partition(|server| match network_mode {
                    FcNetworkMode::Bridged => server.parse::<std::net::Ipv4Addr>().is_ok(),
                    FcNetworkMode::Routed => server.parse::<std::net::Ipv6Addr>().is_ok(),
                    FcNetworkMode::Rootless => true,
                });
        self.withheld_dns = if reachable.is_empty() {
            Vec::new()
        } else {
            [silent(&reachable), others].concat()
        };
    }

    /// The resolution above, over a named set of sources.
    ///
    /// Split out so the --dns rule can be checked against host state a test
    /// states rather than whatever this machine's resolv.conf holds. A test
    /// that reads the real files passes vacuously on a host with no search
    /// domains, which is a check that cannot fail.
    fn from_sources(
        dns_override: Option<&str>,
        sources: &[crate::network::ResolvSource],
        runtime_config: &crate::commands::common::RuntimeConfig,
    ) -> Self {
        // --dns names the guest's resolver outright, so nothing read from the
        // host's resolv.conf reaches the guest. The search list goes with the
        // nameservers: a short private name completed with a host suffix would
        // be queried at the override resolver, which the caller may have
        // pointed at a public server, disclosing the internal name to it
        // (CWE-200). It is also the last host-derived resolv.conf value that
        // could reach the guest under an override, since
        // network_config.dns_server is replaced by --dns for every mode
        // (src/commands/podman/mod.rs), including routed mode's
        // detect_ipv6_dns result.
        let dns = if dns_override.is_some() {
            Vec::new()
        } else {
            // Bridged mode turns an empty resolver list into a launch failure
            // and the other modes degrade to the gateway, so either way the
            // reason belongs in the log. Discarding it is what left #875
            // reporting only that there was no usable host DNS.
            // nameservers_from_sources fails in exactly the cases
            // resolver_groups comes back empty, so the two cannot disagree.
            if let Err(e) = crate::network::nameservers_from_sources(sources) {
                warn!("{e:#}");
            }
            crate::network::resolver_groups(sources)
        };
        Self {
            dns,
            withheld_dns: Vec::new(),
            fuse_readers: runtime_config
                .fuse_readers
                .map(|r| r.to_string())
                .or_else(|| std::env::var("FCVM_FUSE_READERS").ok()),
            fuse_trace_rate: std::env::var("FCVM_FUSE_TRACE_RATE").ok(),
            fuse_max_write: std::env::var("FCVM_FUSE_MAX_WRITE").ok(),
            no_writeback_cache: std::env::var("FCVM_NO_WRITEBACK_CACHE").is_ok(),
        }
    }

    /// The resolvers this launch gives the guest, in source order,
    /// de-duplicated with the first occurrence winning.
    pub(crate) fn host_dns(&self) -> Vec<String> {
        let mut servers: Vec<String> = Vec::new();
        for group in &self.dns {
            for server in &group.servers {
                if !servers.contains(server) {
                    servers.push(server.clone());
                }
            }
        }
        servers
    }

    /// These inputs with only the resolvers that the guest is given.
    pub(crate) fn answering(&self) -> Self {
        let mut given = self.clone();
        let withheld = std::mem::take(&mut given.withheld_dns);
        for group in &mut given.dns {
            group.servers.retain(|server| !withheld.contains(server));
        }
        given.dns.retain(|group| !group.servers.is_empty());
        given
    }

    /// What the guest is given where that is not what the key holds.
    pub(crate) fn given_dns(
        &self,
        network_mode: crate::firecracker::FcNetworkMode,
    ) -> Option<crate::network::ResolverGroup> {
        if self.withheld_dns.is_empty() {
            return None;
        }
        let given = self.answering().for_launch(network_mode, &[]);
        Some(crate::network::ResolverGroup {
            servers: given.host_dns(),
            search_domains: given.dns_search(),
        })
    }

    /// The search domains that belong to those resolvers.
    pub(crate) fn dns_search(&self) -> Vec<String> {
        crate::network::search_domains_of(&self.dns)
    }

    /// Drop the inputs this launch cannot observe, so the key hashes exactly
    /// what the guest boots with (#863). Applied by both config constructors:
    ///
    /// * Bridged mode forwards a single resolver to the guest
    ///   (network_config.dns_server carries the first host entry), so only
    ///   the first entry can reach it; keying the rest would cold-boot a
    ///   guest whose cmdline is identical when a secondary nameserver moves.
    ///   The narrowing is applied to the resolver GROUPS, so the search
    ///   domains of the sources whose resolver was not selected go with them.
    /// * Rootless mode sets no dns_server (src/network/pasta.rs), so
    ///   build_runtime_boot_args emits the whole host_dns list and every
    ///   source's resolver reaches the guest. Its groups are left alone and
    ///   the guest keeps every source's search domains.
    /// * Routed mode forwards a single resolver too: the first IPv6 nameserver
    ///   the sources name, because an IPv4 resolver is unreachable from a
    ///   routed guest. detect_ipv6_dns reads only the host's resolv.conf for
    ///   that, so the same selector runs here and the groups narrow to it.
    ///   Its probe fallback selects the AWS VPC resolver, which belongs to no
    ///   source, so instead of a group the search domains narrow to the one
    ///   AWS VPC internal zone the snapshot names, and to nothing when it
    ///   names several (#886).
    /// * The four FUSE knobs are read only inside fc-agent's FUSE mount path
    ///   (fc-agent/src/fuse/mod.rs), and mount_fuse_volumes runs only when
    ///   the boot plan carries volumes (fc-agent/src/agent.rs), so a
    ///   volume-free run boots identically under any of their values.
    /// * no_writeback_cache reaches read-write volumes only: a read-only
    ///   volume is mounted without the writeback cache whatever it says
    ///   (fuse_pipe::MountSettings::for_volume), so a run with no read-write
    ///   volume boots identically with and without it.
    pub(crate) fn for_launch(
        mut self,
        network_mode: crate::firecracker::FcNetworkMode,
        fuse_volumes: &[VolumeMapping],
    ) -> Self {
        if matches!(network_mode, crate::firecracker::FcNetworkMode::Bridged) {
            // Bridged forwards exactly one resolver: network_config.dns_server
            // carries the first host entry. Narrow the groups to the sources
            // that named it, so the guest keeps that resolver and only the
            // search domains belonging to it.
            let selected = self.host_dns().into_iter().next();
            let groups = std::mem::take(&mut self.dns);
            self.dns = match selected {
                Some(server) => crate::network::narrowed_to(groups, &server),
                None => Vec::new(),
            };
        }
        if matches!(network_mode, crate::firecracker::FcNetworkMode::Routed) {
            // Routed forwards one resolver too, and an IPv4 one is unreachable
            // from a routed guest, so RoutedNetwork::setup gives it the first
            // IPv6 nameserver the sources name. That read is a pure function of
            // the same sources, with no dependency on anything setup creates,
            // so it is made here from the shared selector and the groups narrow
            // to it exactly as bridged's do.
            //
            // When no source names an IPv6 server, detect_ipv6_dns falls back
            // to probing the AWS VPC resolver, which belongs to no source and
            // so has no group to select. Narrowing to a group would empty the
            // search list and break the VPC suffix that resolver does serve,
            // and leaving the list whole sends an unrelated source's private
            // suffix to it. Neither: the search domains narrow to the one AWS
            // VPC internal zone the snapshot names, region label and all, and
            // to nothing at all when it names several, because nothing in a
            // resolv.conf snapshot says which of them this host owns (#886).
            let groups = std::mem::take(&mut self.dns);
            self.dns = match crate::network::first_ipv6_nameserver(&groups) {
                Some(server) => crate::network::narrowed_to(groups, &server),
                None => crate::network::search_narrowed_to_sole_aws_vpc_zone(groups),
            };
        }
        if fuse_volumes.is_empty() {
            self.fuse_readers = None;
            self.fuse_trace_rate = None;
            self.fuse_max_write = None;
        }
        if fuse_volumes.iter().all(|volume| volume.read_only) {
            self.no_writeback_cache = false;
        }
        self
    }
}

/// The snapshot key's extra-disk list for a run, shared by both config builders.
pub(super) fn snapshot_key_extra_disks(args: &RunArgs) -> Vec<String> {
    crate::storage::disk_dir::snapshot_key_extra_disks(
        &args.disk,
        &args.disk_dir,
        &args.nfs,
        args.resolved_extra_disks.as_ref(),
    )
}

/// Build the FirecrackerConfig used to cold-boot a VM from a disk.
///
/// Single source of truth for launch-config construction, shared by:
///   * initial `fcvm podman run` (run_vm_setup_inner, cache miss)
///   * the snapshot-restore path's up-front reboot plan (a rebooted restored clone
///     cold-boots from its current provisioned disk — disk-only-clone semantics)
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_launch_config(
    args: &RunArgs,
    rootfs_path: &std::path::Path,
    kernel_path: &std::path::Path,
    initrd_path: &std::path::Path,
    cmd_args: &Option<Vec<String>>,
    runtime_config: &crate::commands::common::RuntimeConfig,
    boot_inputs: GuestBootInputs,
    volume_mappings: &[VolumeMapping],
) -> crate::firecracker::FirecrackerConfig {
    use crate::firecracker::{BootSource, Drive, FcNetworkMode, FirecrackerConfig, MachineConfig};
    let network_mode: FcNetworkMode = args.network.into();
    let given_dns = boot_inputs.given_dns(network_mode);
    let boot_inputs = boot_inputs.for_launch(network_mode, volume_mappings);
    let extra_disks = snapshot_key_extra_disks(args);

    let port_mappings = crate::network::PortMapping::parse_all_lenient(&args.publish);

    FirecrackerConfig {
        boot_source: BootSource {
            kernel_image_path: kernel_path.to_path_buf(),
            initrd_path: initrd_path.to_path_buf(),
            ..Default::default()
        },
        machine_config: MachineConfig {
            vcpu_count: args.cpu,
            mem_size_mib: args.mem_mib(),
            huge_pages: if args.hugepages {
                Some("2M".to_string())
            } else {
                None
            },
            prefault_memory: false,
            sve: crate::firecracker::config::guest_gets_sve(),
        },
        drives: vec![Drive {
            drive_id: "rootfs".to_string(),
            path_on_host: rootfs_path.to_path_buf(),
            is_root_device: true,
            is_read_only: false,
        }],
        container_image_name: args.image.clone(),
        container_image: args.image.clone(),
        container_cmd: cmd_args.clone(),
        network_mode,
        data_dir: crate::paths::data_dir(),
        extra_disks,
        pmem: args.pmem.clone(),
        gpu_driver_image: runtime_config
            .gpu_driver_image
            .as_ref()
            .map(|driver| driver.path.clone()),
        // Launch-only config: never hashed into a snapshot key, nothing to verify.
        gpu_driver_identity: None,
        env_vars: args.env.to_vec(),
        volume_mounts: args.map.to_vec(),
        privileged: args.privileged,
        ready_exec: args.ready_exec,
        tty: args.tty,
        interactive: args.interactive,
        non_blocking_output: args.non_blocking_output,
        rootfs_size: args.rootfs_size.clone(),
        health_check_url: args.health_check.clone(),
        user: args.user.clone(),
        forward_localhost: args.forward_localhost.clone(),
        portable_volumes: args.portable_volumes,
        image_mode: super::resolve_image_mode(args),
        rootfs_type: super::resolve_rootfs_type(args),
        port_mappings,
        firecracker_bin: runtime_config.firecracker_bin.clone(),
        // Cache-key isolation for guest failpoints (see field docs): the spec is
        // forwarded to the guest by build_runtime_boot_args from the same env var.
        guest_failpoint: std::env::var("FCVM_GUEST_FAILPOINT").ok(),
        dns_server: args.dns.clone(),
        balloon: args
            .balloon
            .map(|target_mib| crate::firecracker::BalloonDevice {
                target_mib,
                free_page_reporting: args.free_page_reporting,
            }),
        drive_queues: args.several_drive_queues(),
        agent_strace: args.strace_agent,
        extra_boot_args: effective_extra_boot_args(runtime_config, args),
        // Launch-only config: the backend decides from the Firecracker arguments.
        pci_transport: false,
        // Launch-only config: never hashed into a snapshot key, so the image
        // disk's build identity is not resolved here.
        image_disk_identity: None,
        image_disk_pmem: false,
        host_dns: boot_inputs.host_dns(),
        dns_search: boot_inputs.dns_search(),
        given_dns,
        fuse_readers: boot_inputs.fuse_readers,
        fuse_trace_rate: boot_inputs.fuse_trace_rate,
        fuse_max_write: boot_inputs.fuse_max_write,
        no_writeback_cache: boot_inputs.no_writeback_cache,
        hypervisor: args.hypervisor.into(),
        // A launch config without a snapshot key; the key's builder names the binary.
        cloud_hypervisor_bin: None,
        host_kernel: None,
        host_cpu: None,
    }
}

/// Apply a launch plan to a freshly-spawned VMM child and boot the VM.
///
/// This is the SHARED configure-and-boot primitive used by three flows:
///   * initial `fcvm podman run` (via run_vm_setup_inner)
///   * disk-only clone cold boot (via prepare_vm -> run_vm_setup_inner)
///   * in-place relaunch after a guest reboot (via run_vm_loop)
///
/// The caller must have already spawned the VMM (`hv.spawn(...)`); this
/// replays the full per-child API configuration (apply -> attach disks -> add eth0 ->
/// metadata service -> vsock -> boot plan -> entropy -> balloon -> boot).
///
/// `network` gates the host-once-only steps:
///   * `Some(network)` (initial boot / clone): runs NFS exports + pasta `post_start`.
///   * `None` (reboot relaunch): the host substrate (disk, namespace/holder, pasta,
///     NFS exports, listeners, persisted state) is already live and is reused untouched.
///
/// Returns the boot-plan vsock listener's task handle, which every backend gets (the
/// caller owns its lifetime and aborts it on cleanup). `bootplan_over_vsock` selects
/// whether the plan is also published via MMDS.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn configure_and_boot_vm(
    hv: &mut dyn crate::hypervisor::Hypervisor,
    plan: &super::types::RebootSpec,
    args: &RunArgs,
    network_config: &crate::network::NetworkConfig,
    vm_state: &mut VmState,
    // The VM's disk directory (`paths::vm_disk_dir`).
    disk_dir: &std::path::Path,
    vm_id: &str,
    volume_mappings: &[VolumeMapping],
    network: Option<&mut dyn NetworkManager>,
    bootplan_over_vsock: bool,
) -> Result<Option<tokio::task::JoinHandle<()>>> {
    let vm_pid = hv.pid()?;

    info!("configuring VM via hypervisor API");
    hv.apply_launch_config(&plan.launch_config, &plan.boot_args, plan.track_dirty_pages)
        .await?;

    // Attach extra disks and image disk (read-only for all image modes). disk-dir
    // images are only BUILT on the initial boot (network = Some); a reboot relaunch
    // re-attaches the existing images so guest writes survive the reboot.
    let image_disk_read_only = true;
    // A virtio-pmem image disk is attached after the --pmem devices, not here.
    let image_drive = plan
        .image_disk_path
        .as_deref()
        .filter(|_| !plan.image_disk_pmem);
    let (extra_disks, drive_device) = attach_extra_disks(
        args,
        hv,
        disk_dir,
        image_drive,
        // Expected build identity from the snapshot-key config; None when
        // snapshots are disabled (no key was computed, nothing to pin).
        plan.image_disk_identity.as_deref(),
        image_disk_read_only,
        network.is_some(),
        &vm_state.vm_id,
    )
    .await?;
    vm_state.config.extra_disks = extra_disks;
    vm_state.config.pmem_devices = attach_pmem_devices(args, hv).await?;
    let image_device = match plan.image_disk_path.as_deref() {
        Some(disk) if plan.image_disk_pmem => Some(
            attach_pmem_image_disk(
                args,
                hv,
                disk,
                plan.image_disk_identity.as_deref(),
                vm_state.config.pmem_devices.len(),
            )
            .await?,
        ),
        _ => drive_device,
    };
    let gpu_driver_device = match plan.launch_config.gpu_driver_image.as_deref() {
        Some(image) => {
            let index =
                gpu_driver_drive_index(args.disk.len(), args.disk_dir.len(), image_drive.is_some());
            let device = attach_gpu_driver_image(hv, image, index).await?;
            // The key named one build of the image and the VMM opened it by path: a
            // rebuild in between would pair this run's snapshot with another filesystem.
            if let Some(expected) = plan.launch_config.gpu_driver_identity.as_deref() {
                crate::utils::verify_image_disk_identity(image, expected)?;
            }
            Some(device)
        }
        None => None,
    };

    // Host-once-only steps — skipped on an in-place reboot relaunch (network=None).
    if let Some(network) = network {
        // Process --nfs: export directories via NFS for the guest to mount.
        let mut nfs_shares = Vec::new();
        for nfs_spec in args.nfs.iter() {
            let (spec_without_ro, read_only) = if nfs_spec.ends_with(":ro") {
                (&nfs_spec[..nfs_spec.len() - 3], true)
            } else {
                (nfs_spec.as_str(), false)
            };
            let parts: Vec<&str> = spec_without_ro.splitn(2, ':').collect();
            if parts.len() != 2 {
                anyhow::bail!(
                    "Invalid NFS spec '{}'. Expected format: HOST_DIR:GUEST_MOUNT[:ro]",
                    nfs_spec
                );
            }
            let host_dir = std::path::Path::new(parts[0]);
            let mount_path = parts[1].to_string();
            if !host_dir.is_dir() {
                anyhow::bail!(
                    "NFS source directory does not exist or is not a directory: {}",
                    host_dir.display()
                );
            }
            if !mount_path.starts_with('/') {
                anyhow::bail!(
                    "NFS mount path must be absolute: {} (got '{}')",
                    nfs_spec,
                    mount_path
                );
            }
            let abs_path = host_dir.canonicalize().context(format!(
                "Failed to resolve NFS path: {}",
                host_dir.display()
            ))?;
            nfs_shares.push(crate::state::types::NfsShare {
                host_path: abs_path.display().to_string(),
                mount_path: mount_path.clone(),
                read_only,
            });
            info!(
                "NFS share: {} -> {} ({})",
                abs_path.display(),
                mount_path,
                if read_only { "ro" } else { "rw" }
            );
        }
        if !nfs_shares.is_empty() {
            let guest_ip = network_config
                .guest_ip
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("No guest IP configured for NFS"))?;
            setup_nfs_exports(vm_id, &nfs_shares, guest_ip, false).await?;
        }
        vm_state.config.nfs_shares = nfs_shares;

        // For rootless mode with pasta: post_start starts pasta + bridge in the namespace.
        // For bridged mode: post_start is a no-op (TAP already created by BridgedNetwork).
        // Use holder_pid for rootless (pasta attaches to the holder's namespace).
        let post_start_pid = vm_state.holder_pid.unwrap_or(vm_pid);
        network
            .post_start(post_start_pid)
            .await
            .context("post-start network setup")?;
    }

    // Network interface - required for MMDS V2 in all modes.
    hv.add_network_interface(&crate::hypervisor::NetIfaceSpec {
        iface_id: "eth0".to_string(),
        host_dev_name: network_config.tap_device.clone(),
        host_dev_fd: network_config.tap_fd,
        guest_mac: Some(network_config.guest_mac.clone()),
    })
    .await?;

    // Metadata service for boot-plan delivery (Firecracker: MMDS V2 on eth0).
    hv.configure_metadata_service().await?;

    // Always configure vsock device for status channel (and optionally volumes).
    // The backend removes any stale host-side uds_path socket before binding (a reboot
    // relaunch reuses the same path); the per-port listener sockets are untouched.
    info!(
        "Configuring vsock device at {:?} (status + {} volume(s))",
        plan.vsock_socket_path,
        volume_mappings.len()
    );
    hv.set_vsock(
        crate::hypervisor::firecracker::default_guest_cid(),
        &plan.vsock_socket_path,
    )
    .await?;

    // Build the container boot plan and deliver it. For VMMs without a metadata service
    // (Cloud Hypervisor), the vsock listener is the only transport; Firecracker also
    // publishes the plan via MMDS. The listener is bound on both backends, because the
    // guest steps its clock at boot from the host time this listener stamps at each
    // accept (`bootplan::sync_clock_from_host`): the MMDS copy is stamped here, before
    // the VM boots, and a guest that stepped to it came up about a second behind the
    // host (issue 1354).
    let plan_json = build_boot_plan_json(
        &plan.launch_config,
        network_config,
        vm_state,
        volume_mappings,
        image_device,
        gpu_driver_device,
        !args.gpu.is_empty(),
    );
    // fc-agent reads the inner `latest` object; the host listens on
    // `{vsock_socket}_{VSOCK_BOOTPLAN_PORT}` (Firecracker/CH vsock proxy naming).
    // Bind happens synchronously here so a bind failure fails setup fast rather than
    // leaving the guest looping forever waiting for a plan that is never served.
    let inner = plan_json
        .get("latest")
        .cloned()
        .unwrap_or_else(|| plan_json.clone());
    let socket = format!(
        "{}_{}",
        plan.vsock_socket_path.display(),
        crate::commands::common::VSOCK_BOOTPLAN_PORT
    );
    // Wrapped in an abort-on-drop guard: if a later boot-config step (MMDS/entropy/
    // balloon/boot) returns Err, the guard drops and aborts the listener task instead of
    // leaking it. On success we disarm and hand the handle to the caller.
    let bootplan_guard = AbortOnDrop(Some(
        super::listeners::spawn_bootplan_listener(&socket, &inner, None, None)
            .context("starting boot-plan vsock listener")?,
    ));
    if !bootplan_over_vsock {
        hv.publish_boot_plan(plan_json).await?;
    }

    // Configure entropy device (virtio-rng) for better random number generation.
    hv.add_entropy_device().await?;

    // Balloon (if specified). Read from the launch config. With snapshots on
    // that is a copy of the config the snapshot key hashed. The key says that
    // the device exists and whether it reports free pages; the copy in memory
    // still holds the target.
    if let Some(device) = plan.launch_config.balloon {
        hv.add_balloon(device).await?;
    }

    // Start VM.
    hv.boot().await?;

    Ok(bootplan_guard.disarm())
}

/// Aborts the wrapped task on drop unless [`Self::disarm`]ed. Ensures the boot-plan vsock
/// listener spawned mid-`configure_and_boot_vm` is not leaked if a later step fails.
struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    /// Take the handle out, defusing the abort-on-drop (the caller now owns it).
    fn disarm(mut self) -> Option<tokio::task::JoinHandle<()>> {
        self.0.take()
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// The VMM binary a cold boot launches. A Firecracker binary is also recorded in the
/// VM's state, so a snapshot of the VM restores on the same binary.
fn select_vmm_binary(
    backend: Backend,
    runtime_config: &crate::commands::common::RuntimeConfig,
    vm_state: &mut crate::state::VmState,
) -> Result<std::path::PathBuf> {
    match backend {
        Backend::Firecracker => {
            let firecracker = crate::commands::common::find_firecracker(runtime_config)?;
            vm_state.config.firecracker_bin = Some(firecracker.clone());
            Ok(firecracker)
        }
        Backend::CloudHypervisor => crate::commands::common::find_cloud_hypervisor(),
    }
}

/// Inner VM setup: creates the CoW disk, starts Firecracker, and configures the VM.
///
/// The Firecracker manager and (for rootless mode) the namespace-holder child are
/// stored into the provided slots as soon as they exist so that `run_vm_setup` can
/// kill them if a later step fails.
#[allow(clippy::too_many_arguments)]
async fn run_vm_setup_inner(
    params: VmSetupParams<'_>,
    network: &mut dyn NetworkManager,
    state_manager: &StateManager,
    vm_state: &mut VmState,
    vm_manager_slot: &mut Option<Box<dyn Hypervisor>>,
    holder_slot: &mut Option<tokio::process::Child>,
    reboot_spec_slot: &mut Option<super::types::RebootSpec>,
    bootplan_handle_slot: &mut Option<tokio::task::JoinHandle<()>>,
) -> Result<()> {
    let VmSetupParams {
        decision,
        args,
        vm_id,
        disk_dir,
        runtime_dir,
        base_rootfs,
        socket_path,
        kernel_path,
        initrd_path,
        network_config,
        cmd_args,
        volume_mappings,
        vsock_socket_path,
        image_disk_path,
        image_disk_pmem,
        fc_config,
        runtime_config,
        boot_inputs,
        prepare,
        prefault_memory,
    } = params;
    // Setup storage - just need CoW copy (fc-agent is injected via initrd at boot)
    let disk = crate::commands::common::disk_store_of(disk_dir, vm_id)?
        .take(vm_id, base_rootfs)
        .await
        .context("creating CoW disk")?;
    info!(rootfs = %disk.rootfs.display(), origin = disk.origin.name(), "VM disks ready");
    let rootfs_path = disk.rootfs;

    // Estimate space needed for container image extraction inside VM.
    // Overlay mode uses a separate block device — no rootfs impact.
    // Btrfs and archive modes load the archive onto the rootfs via podman load.
    // podman load extracts layers to /var/tmp first, then copies to storage,
    // so we need ~3x the archive size for safety margin.
    let resolved_mode = super::resolve_image_mode(args);
    let image_overhead = if matches!(
        resolved_mode,
        crate::firecracker::ImageMode::Archive | crate::firecracker::ImageMode::Btrfs
    ) {
        if let Some(disk_path) = image_disk_path {
            match tokio::fs::metadata(disk_path).await {
                Ok(meta) => meta.len() * 3,
                Err(_) => 0,
            }
        } else {
            0
        }
    } else {
        0
    };

    // Ensure minimum free space (from --rootfs-size) plus room for the container image
    crate::storage::disk::ensure_free_space(&rootfs_path, &args.rootfs_size, image_overhead)
        .await
        .context("ensuring rootfs free space")?;

    info!(rootfs = %rootfs_path.display(), "disk prepared (fc-agent baked into Layer 2)");

    let vm_name = args.name.clone();
    info!(vm_name = %vm_name, vm_id = %vm_id, "creating VM manager");
    // Select the VMM backend (#632) and its binary.
    let backend: Backend = args.hypervisor.into();
    // The VMM's log, named firecracker.log for both backends. Firecracker's goes where
    // `firecracker_log` puts it for the level; Cloud Hypervisor's stays on the store, beside
    // the console log it is named after.
    let vmm_log = match backend {
        Backend::Firecracker => crate::firecracker::firecracker_log(runtime_dir, disk_dir)?,
        Backend::CloudHypervisor => crate::firecracker::FirecrackerLog {
            path: disk_dir.join(crate::firecracker::FIRECRACKER_LOG),
            cap: None,
        },
    };
    let _ = std::fs::File::create(&vmm_log.path);
    let vmm_bin = select_vmm_binary(backend, runtime_config, vm_state)?;

    // Firecracker extra args (e.g. --enable-nv2 from the kernel profile, or
    // FCVM_FIRECRACKER_ARGS) are Firecracker-specific; Cloud Hypervisor ignores them.
    let vmm_extra_args: Option<String> = match backend {
        Backend::Firecracker => runtime_config.effective_firecracker_args(),
        Backend::CloudHypervisor => None,
    };

    // Build the process-spawn spec: binary, extra args, and namespace isolation. The
    // namespace fields are VMM-neutral (any VMM child runs in the same namespaces).
    let mut process_spec = crate::hypervisor::ProcessSpec {
        binary: vmm_bin.clone(),
        extra_args: vmm_extra_args.clone(),
        vm_name: Some(vm_name),
        tap_owner: decision
            .confinement()
            .map(|_| network.tap_device().to_string()),
        ..Default::default()
    };

    // Configure namespace isolation based on network type.
    if let Some(bridged_net) = network.as_any().downcast_ref::<BridgedNetwork>() {
        // Bridged mode: use pre-created network namespace
        if let Some(ns_id) = bridged_net.namespace_id() {
            info!(namespace = %ns_id, "configuring VM to run in network namespace");
            process_spec.namespace_id = Some(ns_id.to_string());
        }
    } else if let Some(routed_net) = network
        .as_any()
        .downcast_ref::<crate::network::RoutedNetwork>()
    {
        // Routed mode: use pre-created network namespace (like bridged)
        if let Some(ns_id) = routed_net.namespace_id() {
            info!(namespace = %ns_id, "configuring VM to run in routed network namespace");
            process_spec.namespace_id = Some(ns_id.to_string());
        }
    } else if let Some(pasta_net) = network.as_any().downcast_ref::<PastaNetwork>() {
        *holder_slot = Some(
            setup_rootless_namespace(pasta_net, network_config, &mut process_spec, vm_state)
                .await?,
        );
    }

    let vm_manager = vm_manager_slot.insert(match backend {
        Backend::Firecracker => Box::new(FirecrackerBackend::new(
            vm_id.to_string(),
            socket_path.to_path_buf(),
            vmm_log,
            decision.clone(),
        )) as Box<dyn Hypervisor>,
        Backend::CloudHypervisor => Box::new(CloudHypervisorBackend::new(
            vm_id.to_string(),
            socket_path.to_path_buf(),
            Some(vmm_log.path),
            decision.clone(),
        )) as Box<dyn Hypervisor>,
    });

    vm_manager
        .spawn(&process_spec)
        .await
        .context("starting Firecracker")?;

    // Boot-plan transport: VMMs without a native metadata service (Cloud Hypervisor)
    // must receive the plan over vsock; Firecracker uses MMDS. FCVM_BOOTPLAN=vsock forces
    // the vsock path on Firecracker too (exercised by the P0.5 regression test).
    let bootplan_over_vsock = !vm_manager.capabilities().native_metadata_service
        || std::env::var("FCVM_BOOTPLAN").as_deref() == Ok("vsock");

    // Build FirecrackerConfig for launch (single source of truth for VM config)
    // Use fc_config from cache check if available, otherwise build fresh.
    // IMPORTANT: fc_config uses content-addressed base_rootfs path for cache key,
    // but launch must use per-instance CoW copy path (rootfs_path).
    let host_thp_mode = std::fs::read_to_string(HOST_THP).ok();
    let nv2 = vmm_extra_args
        .as_deref()
        .is_some_and(crate::setup::firecracker_args_enable_nv2);
    let memory = guest_memory_plan(
        fc_config.is_some(),
        prepare,
        args,
        nv2,
        host_thp_mode.is_some(),
    );
    let mut launch_config = fc_config
        .map(|config| config.with_rootfs_path(rootfs_path.to_path_buf()))
        .unwrap_or_else(|| {
            build_launch_config(
                args,
                &rootfs_path,
                kernel_path,
                initrd_path,
                &cmd_args,
                runtime_config,
                boot_inputs,
                volume_mappings,
            )
        });
    if memory.host_thp {
        // Set on the launch config only: the snapshot key is taken from the config before it.
        launch_config.machine_config.huge_pages =
            Some(crate::firecracker::TRANSPARENT_HUGE_PAGES.to_string());
        vm_state.config.host_thp = true;
    }
    launch_config.machine_config.prefault_memory = prefault_memory;
    info!(
        track_dirty_pages = memory.track_dirty_pages,
        prefault = prefault_memory,
        host_thp = memory.host_thp,
        host_thp_mode = host_thp_mode.as_deref().map_or("absent", str::trim),
        "guest memory"
    );

    let mut runtime_boot_args = build_runtime_boot_args(network_config, &launch_config);
    if bootplan_over_vsock {
        // fc-agent reads this kernel arg to select the vsock boot-plan transport.
        runtime_boot_args.push_str(" fcvm_bootplan=vsock");
    }

    // The launch plan: everything needed to (re)boot this VM. Built UP FRONT so the
    // exact same descriptor boots the VM now and relaunches it on a guest reboot, and
    // is shared with the disk-only clone path (which boots via prepare_vm -> here).
    // launch_config preserves the key config's identity (with_rootfs_path
    // clones); build_launch_config sets None when snapshots are disabled.
    let image_disk_identity = launch_config.image_disk_identity.clone();
    let plan = super::types::RebootSpec {
        firecracker_bin: vmm_bin,
        fc_args: vmm_extra_args,
        launch_config,
        boot_args: runtime_boot_args,
        track_dirty_pages: memory.track_dirty_pages,
        image_disk_path: image_disk_path.map(|p| p.to_path_buf()),
        image_disk_identity,
        image_disk_pmem,
        vsock_socket_path: vsock_socket_path.to_path_buf(),
        bootplan_over_vsock,
    };

    // Apply the plan and bring the VM up via the shared primitive. `Some(network)`
    // runs the host-once-only steps (NFS exports + pasta post_start); an in-place
    // reboot relaunch passes `None` and reuses the already-live host substrate.
    *bootplan_handle_slot = configure_and_boot_vm(
        vm_manager.as_mut(),
        &plan,
        args,
        network_config,
        vm_state,
        disk_dir,
        vm_id,
        volume_mappings,
        Some(network),
        bootplan_over_vsock,
    )
    .await?;

    // Save VM state with complete network configuration
    crate::commands::common::save_vm_state_with_network(state_manager, vm_state, network_config)
        .await?;

    // Publish the launch plan so a guest reboot can relaunch the VM in place.
    *reboot_spec_slot = Some(plan);

    Ok(())
}

#[cfg(test)]
mod tests {
    /// A prepare's VM keeps no dirty log and is advised for huge pages, where the advice can
    /// apply. A run keeps its log while it may take a snapshot, and is never advised.
    #[test]
    fn only_a_prepares_vm_runs_untracked_on_transparent_huge_pages() {
        use crate::cli::args::{Cli, Commands, PodmanCommands};
        use clap::Parser as _;
        let args = |extra: &[&str]| {
            let mut argv = vec!["fcvm", "podman", "run", "--name", "t"];
            argv.extend_from_slice(extra);
            argv.push("nginx");
            match Cli::try_parse_from(argv).unwrap().cmd {
                Commands::Podman(podman) => match podman.cmd {
                    PodmanCommands::Run(args) => args,
                    _ => unreachable!(),
                },
                _ => unreachable!(),
            }
        };
        let plain = args(&["--mem", "2048"]);
        let plan = |snapshots, prepare, args: &_, nv2, thp| {
            let plan = super::guest_memory_plan(snapshots, prepare, args, nv2, thp);
            (plan.track_dirty_pages, plan.host_thp)
        };
        assert_eq!(plan(true, true, &plain, false, true), (false, true));
        assert_eq!(plan(true, false, &plain, false, true), (true, false));
        assert_eq!(plan(false, false, &plain, false, true), (false, false));
        // No advice: nested virtualization, a host kernel without huge pages, hugetlbfs
        // memory, and an odd size.
        assert_eq!(plan(true, true, &plain, true, true), (false, false));
        assert_eq!(plan(true, true, &plain, false, false), (false, false));
        for extra in [&["--hugepages", "--mem", "2048"][..], &["--mem", "2049"]] {
            assert_eq!(
                plan(true, true, &args(extra), false, true),
                (false, false),
                "{extra:?}"
            );
        }
    }

    /// A proxy the host reaches on its loopback address is, inside a guest, the guest's
    /// own loopback, so every pull through it failed with "proxyconnect tcp: dial tcp
    /// 127.0.0.1:<port>: connection refused" (#1461). A rootless guest reaches the host's
    /// loopback at its gateway: pasta maps the gateway there (its map-host-loopback
    /// default). The URL keeps its scheme, credentials and port.
    #[test]
    fn a_rootless_guest_reaches_a_loopback_proxy_at_its_gateway() {
        use super::guest_proxies;
        use crate::firecracker::FcNetworkMode;
        let rootless = crate::network::NetworkConfig {
            host_ip: Some("10.0.2.2".to_string()),
            ..Default::default()
        };
        let no_env = |_: &str| None;
        for (proxy, expected) in [
            (
                "http://user:secret@127.0.0.1:3128",
                "http://user:secret@10.0.2.2:3128/",
            ),
            ("http://localhost:3128/", "http://10.0.2.2:3128/"),
            ("127.0.0.1:8080", "http://10.0.2.2:8080/"),
        ] {
            let network = crate::network::NetworkConfig {
                http_proxy: Some(proxy.to_string()),
                ..rootless.clone()
            };
            let (http, https) = guest_proxies(&network, FcNetworkMode::Rootless, no_env);
            assert_eq!(http.as_deref(), Some(expected), "{proxy}");
            assert_eq!(https.as_deref(), Some(expected), "{proxy}");
        }
        // From the host's variables when the network names none.
        let env = |name: &str| (name == "HTTPS_PROXY").then(|| "http://127.0.0.1:3128".to_string());
        let (http, https) = guest_proxies(&rootless, FcNetworkMode::Rootless, env);
        assert_eq!(http, None);
        assert_eq!(https.as_deref(), Some("http://10.0.2.2:3128/"));
        let proxied = crate::network::NetworkConfig {
            proxy: Some(crate::proxy::Place {
                address: std::net::Ipv4Addr::new(100, 64, 0, 9),
                id: "vm".to_string(),
                epoch: 1,
            }),
            ..rootless.clone()
        };
        let given = guest_proxies(&proxied, FcNetworkMode::Rootless, env);
        assert_eq!(given, (None, None), "--proxy");
        // A proxy elsewhere is left alone.
        let remote = crate::network::NetworkConfig {
            http_proxy: Some("http://192.0.2.7:3128".to_string()),
            ..rootless.clone()
        };
        let (_, https) = guest_proxies(&remote, FcNetworkMode::Rootless, no_env);
        assert_eq!(https.as_deref(), Some("http://192.0.2.7:3128/"));
    }

    #[test]
    fn a_guest_gets_each_scheme_its_own_proxy() {
        use super::guest_proxies;
        use crate::firecracker::FcNetworkMode;
        let network = crate::network::NetworkConfig {
            http_proxy: Some("http://172.30.0.1:31480/".to_string()),
            https_proxy: Some("http://172.30.0.1:31481/".to_string()),
            ..Default::default()
        };
        let (http, https) = guest_proxies(&network, FcNetworkMode::Bridged, |_: &str| None);
        assert_eq!(http.as_deref(), Some("http://172.30.0.1:31480/"));
        assert_eq!(https.as_deref(), Some("http://172.30.0.1:31481/"));
        // A network that names one proxy gives it to both schemes (rootless, routed).
        let one = crate::network::NetworkConfig {
            http_proxy: Some("http://172.30.0.1:31480/".to_string()),
            ..Default::default()
        };
        let (http, https) = guest_proxies(&one, FcNetworkMode::Bridged, |_: &str| None);
        assert_eq!(http, https);
        assert_eq!(http.as_deref(), Some("http://172.30.0.1:31480/"));
    }

    /// The driver image is the last drive: after two --disk drives, one --disk-dir and
    /// the image disk it is drive 4, /dev/vdf, and no earlier drive changes name.
    #[test]
    fn the_driver_image_drive_id_is_one_firecracker_accepts() {
        let id = super::GPU_DRIVER_DRIVE_ID;
        assert!(
            !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "Firecracker refuses drive id {id:?}: only letters, digits and underscores"
        );
    }

    #[test]
    fn the_driver_image_is_the_last_drive() {
        use super::{gpu_driver_drive_index, virtio_blk_device};
        assert_eq!(
            virtio_blk_device(gpu_driver_drive_index(0, 0, false)).unwrap(),
            "/dev/vdb"
        );
        assert_eq!(
            virtio_blk_device(gpu_driver_drive_index(0, 0, true)).unwrap(),
            "/dev/vdc"
        );
        assert_eq!(
            virtio_blk_device(gpu_driver_drive_index(2, 1, true)).unwrap(),
            "/dev/vdf"
        );
        assert_eq!(virtio_blk_device(24).unwrap(), "/dev/vdz");
        assert!(virtio_blk_device(25).is_err());
    }

    /// chrony.conf directives are case-insensitive and whitespace-separated, and the
    /// consequence of missing one is not a parse error — it is a guest with ZERO time
    /// sources and no complaint anywhere. Cases taken from the review finding.
    #[test]
    fn chrony_directives_parse_regardless_of_case_or_spacing() {
        use super::parse_chrony_servers;

        assert_eq!(
            parse_chrony_servers("server ntp.example\npool pool.example"),
            vec!["ntp.example", "pool.example"],
            "the ordinary lowercase-and-space form must still work"
        );
        assert_eq!(
            parse_chrony_servers("SERVER\tntp.example\nPOOL\tpool.example"),
            vec!["ntp.example", "pool.example"],
            "uppercase directives separated by TABS are valid chrony.conf and were silently \
             dropped by `strip_prefix(\"server \")` — a host configured this way handed its \
             guests no NTP sources at all"
        );
        assert_eq!(
            parse_chrony_servers("SeRvEr   mixed.example\nPoOl mixed-pool.example"),
            vec!["mixed.example", "mixed-pool.example"],
            "mixed case with runs of spaces is also valid"
        );
        assert_eq!(
            parse_chrony_servers(
                "# server commented.example\n; pool also-commented\nserver real.example"
            ),
            vec!["real.example"],
            "commented-out directives must NOT be propagated into the guest as real sources"
        );
        assert!(
            parse_chrony_servers("servertypo.example\npoolish thing").is_empty(),
            "a token that merely STARTS WITH the directive name is not that directive"
        );
    }

    use super::*;

    /// Every `exportfs` this file runs is under the NFS exports lock, taken before the
    /// export file is written or removed (#1009: two clones starting together dropped
    /// one's export).
    #[test]
    fn every_exportfs_runs_under_the_nfs_exports_lock() {
        let source = include_str!("vm_config.rs");
        let body = &source[..source.find("#[cfg(test)]").expect("test module")];
        let mut calls = 0;
        for (at, _) in body.match_indices("Command::new(\"exportfs\")") {
            calls += 1;
            let function = &body[body[..at].rfind("async fn ").expect("enclosing fn")..at];
            let locked = function
                .find("lock_nfs_exports().await?")
                .unwrap_or_else(|| {
                    panic!(
                        "an exportfs runs without the NFS exports lock: {}",
                        &function[..80]
                    )
                });
            for touch in ["File::create(", "remove_file("] {
                if let Some(t) = function.find(touch) {
                    assert!(
                        locked < t,
                        "{touch} runs before the NFS exports lock is taken"
                    );
                }
            }
        }
        assert_eq!(calls, 2, "setup_nfs_exports and cleanup_nfs_exports");
        let cleanup = &source[source
            .find("pub(crate) async fn cleanup_nfs_exports(")
            .expect("cleanup_nfs_exports")..];
        let absent = cleanup
            .find(".exists()")
            .expect("cleanup checks for the export first");
        let locked = cleanup.find("lock_nfs_exports().await?").unwrap();
        assert!(
            absent < locked,
            "a VM without an NFS export takes the exports lock in its cleanup"
        );
    }

    /// The cold-boot writer: a VM's state records the Firecracker it launches.
    #[test]
    fn cold_boot_records_the_firecracker_it_launches_in_the_vm_state() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let firecracker = dir.path().join("firecracker-fake.bin");
        std::fs::write(&firecracker, "#!/bin/sh\necho 'Firecracker v1.17.0'\n").unwrap();
        std::fs::set_permissions(&firecracker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = crate::commands::common::RuntimeConfig {
            firecracker_bin: Some(firecracker.clone()),
            ..Default::default()
        };
        let mut state =
            crate::state::VmState::new("vm-cold".to_string(), "alpine".to_string(), 1, 512);
        let launched = select_vmm_binary(Backend::Firecracker, &runtime, &mut state).unwrap();
        assert_eq!(launched, firecracker);
        assert_eq!(state.config.firecracker_bin, Some(firecracker));
    }

    /// Cloud Hypervisor gets no Firecracker arguments, so they leave its snapshot key alone.
    #[test]
    fn only_firecracker_is_keyed_on_its_pci_transport() {
        let on_pci = crate::commands::common::RuntimeConfig {
            firecracker_args: Some("--enable-pci".to_string()),
            ..Default::default()
        };
        assert!(keyed_on_pci(Backend::Firecracker, &on_pci));
        assert!(!keyed_on_pci(Backend::CloudHypervisor, &on_pci));
    }

    /// A guest of a bare-metal host boots with the profile's own arguments and nothing
    /// more, so its snapshot key is what it was. A guest of a guest boots with the slow
    /// console arguments first and the profile's after them, where a `loglevel` of the
    /// profile's wins.
    #[test]
    fn a_guest_of_a_guest_boots_with_a_quiet_console() {
        assert_eq!(extra_boot_args_for(None, false, None), None);
        for (kib, order) in [(4, 0), (64, 4), (2048, 9)] {
            assert_eq!(
                extra_boot_args_for(Some("arm64.nv2".to_string()), false, Some(kib)),
                Some(format!(
                    "arm64.nv2 page_reporting.page_reporting_order={order}"
                ))
            );
        }
        assert_eq!(
            extra_boot_args_for(Some("arm64.nv2".to_string()), false, None).as_deref(),
            Some("arm64.nv2")
        );
        assert_eq!(
            extra_boot_args_for(None, true, None).as_deref(),
            Some("loglevel=5 systemd.show_status=false")
        );
        assert_eq!(
            extra_boot_args_for(Some("arm64.nv2 loglevel=7".to_string()), true, None).as_deref(),
            Some("loglevel=5 systemd.show_status=false arm64.nv2 loglevel=7")
        );
    }

    /// Warnings and worse stay on a slow console: the kernel prints a message when its
    /// level is below the console's, and a WARN, an Oops, a BUG, a panic, a stall and an
    /// OOM kill are at warning (4) or above it.
    #[test]
    fn the_slow_console_keeps_kernel_warnings() {
        let level: u32 = SLOW_CONSOLE_BOOT_ARGS
            .split_whitespace()
            .find_map(|arg| arg.strip_prefix("loglevel="))
            .expect("the slow console arguments set loglevel")
            .parse()
            .unwrap();
        assert!(level > 4, "loglevel={level} would drop kernel warnings");
    }

    /// Fail-closed inventory of the runtime kernel-cmdline tokens. Everything
    /// build_runtime_boot_args emits is guest-visible, so each token must be
    /// either derived from a hashed FirecrackerConfig field or consciously
    /// listed here as per-instance (excluded from the snapshot key by
    /// design). A new push_str token fails this test until its author hashes
    /// it into the key or adds it below with a disposition; the fail-open
    /// alternative is a --dns-style silent cache-hit bug.
    #[test]
    fn runtime_boot_arg_tokens_are_hashed_or_allowlisted() {
        const EXPECTED: &[(&str, &str)] = &[
            (
                "ip",
                "per-instance addresses; excluded from the key by design",
            ),
            (
                "ipv6",
                "per-instance addresses; excluded from the key by design",
            ),
            (
                "fcvm_dns",
                "--dns override hashed via FirecrackerConfig.dns_server; the \
                 no-override host fallback (and bridged mode's threaded first \
                 resolver) hashed via FirecrackerConfig.host_dns",
            ),
            ("fcvm_dns_search", "hashed via FirecrackerConfig.dns_search"),
            (
                "fc_agent_strace",
                "hashed via FirecrackerConfig.agent_strace",
            ),
            ("fuse_readers", "hashed via FirecrackerConfig.fuse_readers"),
            (
                "fuse_trace_rate",
                "hashed via FirecrackerConfig.fuse_trace_rate",
            ),
            (
                "fcvm_failpoint",
                "hashed via FirecrackerConfig.guest_failpoint",
            ),
            (
                "fuse_max_write",
                "hashed via FirecrackerConfig.fuse_max_write",
            ),
            (
                "no_writeback_cache",
                "hashed via FirecrackerConfig.no_writeback_cache",
            ),
        ];
        let src = include_str!("vm_config.rs");
        let start = src
            .find("fn build_runtime_boot_args")
            .expect("build_runtime_boot_args present in vm_config.rs");
        let end = src[start..]
            .find("\npub(super) async fn attach_extra_disks")
            .expect("attach_extra_disks still follows build_runtime_boot_args")
            + start;
        let body = &src[start..end];
        // Extract the token name from every push_str carrying a string
        // literal, including multi-line format! calls (the ip= literal sits
        // on the line after its push_str). A ')' before the next '"' means
        // the call carries no literal at all — push_str(extra), which is
        // hashed whole via FirecrackerConfig.extra_boot_args.
        let mut found: Vec<String> = Vec::new();
        let mut rest = body;
        while let Some(i) = rest.find("push_str") {
            rest = &rest[i + "push_str".len()..];
            let (Some(q), Some(c)) = (rest.find('"'), rest.find(')')) else {
                continue;
            };
            if c < q {
                continue;
            }
            let lit = &rest[q + 1..];
            let token: String = lit
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                .collect();
            if token.is_empty() {
                continue;
            }
            assert!(
                lit[token.len()..].starts_with('='),
                "cmdline literal starting {token:?} must have the shape token=value"
            );
            found.push(token);
        }
        let expected: Vec<&str> = EXPECTED.iter().map(|(t, _)| *t).collect();
        assert_eq!(
            found, expected,
            "runtime boot-arg token inventory changed: hash the new token into \
             FirecrackerConfig (see the guest_failpoint field for the pattern) \
             or add it to EXPECTED with a disposition"
        );
    }

    /// #821: the kernel cmdline must be emitted from the hashed config, not
    /// re-read from the host at launch. A second read is a window for the
    /// guest to boot with a value the snapshot key never saw.
    #[test]
    fn runtime_boot_args_emit_the_hashed_config_values() {
        let config = crate::firecracker::FirecrackerConfig {
            host_dns: vec!["192.0.2.1".to_string(), "192.0.2.2".to_string()],
            dns_search: vec!["corp.example".to_string(), "internal".to_string()],
            fuse_readers: Some("64".to_string()),
            fuse_trace_rate: Some("100".to_string()),
            fuse_max_write: Some("32768".to_string()),
            no_writeback_cache: true,
            ..Default::default()
        };
        let network_config = crate::network::NetworkConfig::default();

        let boot_args = build_runtime_boot_args(&network_config, &config);
        for token in [
            "fcvm_dns=192.0.2.1|192.0.2.2",
            "fcvm_dns_search=corp.example|internal",
            "fuse_readers=64",
            "fuse_trace_rate=100",
            "fuse_max_write=32768",
            "no_writeback_cache=1",
        ] {
            assert!(
                boot_args.contains(token),
                "expected {token:?} in boot args {boot_args:?}"
            );
        }
    }

    /// The mode's DNS choice (pasta forwarder, bridged host DNS, or the --dns
    /// override recorded in network_config) wins over the hashed host
    /// fallback, which only applies when the mode provides no DNS.
    #[test]
    fn runtime_boot_args_prefer_mode_dns_over_host_fallback() {
        let config = crate::firecracker::FirecrackerConfig {
            host_dns: vec!["192.0.2.1".to_string()],
            ..Default::default()
        };
        let network_config = crate::network::NetworkConfig {
            dns_server: Some("10.0.2.3".to_string()),
            ..Default::default()
        };

        let boot_args = build_runtime_boot_args(&network_config, &config);
        assert!(
            boot_args.contains("fcvm_dns=10.0.2.3"),
            "boot args: {boot_args:?}"
        );
        assert!(
            !boot_args.contains("192.0.2.1"),
            "host fallback must not be emitted when the mode provides DNS: {boot_args:?}"
        );
    }

    /// A bridged clone that reboots boots with the gateway of the address it kept from its
    /// snapshot. Its own veth address is outside the guest's subnet, and the kernel
    /// installs no default route through it (#3269).
    #[test]
    fn a_bridged_clones_boot_args_name_the_gateway_in_its_guests_subnet() {
        let config = crate::firecracker::FirecrackerConfig::default();
        let mut network_config = crate::network::NetworkConfig {
            guest_ip: Some("172.30.4.6".to_string()),
            host_ip: Some("10.1.2.9".to_string()),
            guest_gateway_ip: Some("172.30.4.5".to_string()),
            ..Default::default()
        };
        let clone = build_runtime_boot_args(&network_config, &config);
        assert!(
            clone.contains("ip=172.30.4.6::172.30.4.5:255.255.255.0::eth0:off"),
            "boot args: {clone:?}"
        );

        network_config.host_ip = Some("172.30.4.5".to_string());
        network_config.guest_gateway_ip = None;
        assert_eq!(build_runtime_boot_args(&network_config, &config), clone);
    }

    #[tokio::test]
    async fn resolve_prefers_runtime_config_fuse_readers_and_drops_fallback_on_dns_override() {
        let runtime_config = crate::commands::common::RuntimeConfig {
            firecracker_bin: None,
            firecracker_args: None,
            boot_args: None,
            fuse_readers: Some(8),
            gpu_driver_image: None,
        };
        let inputs = GuestBootInputs::resolve(
            Some("10.0.2.2"),
            &runtime_config,
            crate::firecracker::FcNetworkMode::Rootless,
        )
        .await;
        assert_eq!(inputs.fuse_readers.as_deref(), Some("8"));
        assert!(
            inputs.host_dns().is_empty(),
            "--dns wins outright, so the host fallback must not fragment the key"
        );
    }

    fn resolv_source(path: &str, content: &str) -> crate::network::ResolvSource {
        crate::network::ResolvSource {
            path: path.to_string(),
            content: Ok(content.to_string()),
        }
    }

    fn no_runtime_knobs() -> crate::commands::common::RuntimeConfig {
        crate::commands::common::RuntimeConfig {
            firecracker_bin: None,
            firecracker_args: None,
            boot_args: None,
            fuse_readers: None,
            gpu_driver_image: None,
        }
    }

    /// --dns names the resolver, so nothing the host's resolv.conf said may
    /// reach the guest. Forwarding the host's search list expands a short
    /// private name with a host suffix and sends that query to the override
    /// resolver, which the caller may have pointed at a public server: the
    /// internal name is disclosed to it (CWE-200).
    #[test]
    fn dns_override_forwards_no_host_search_domains() {
        let sources = [resolv_source(
            crate::network::ETC_RESOLV_CONF,
            "nameserver 10.1.0.2\nsearch corp.example\n",
        )];

        let inputs = GuestBootInputs::from_sources(Some("8.8.8.8"), &sources, &no_runtime_knobs());
        assert!(
            inputs.host_dns().is_empty(),
            "the host resolver is already dropped on override"
        );
        assert!(
            inputs.dns_search().is_empty(),
            "the host search list must be dropped with it, got {:?}",
            inputs.dns_search()
        );

        let config = crate::firecracker::FirecrackerConfig {
            host_dns: inputs.host_dns(),
            dns_search: inputs.dns_search(),
            ..Default::default()
        };
        let network_config = crate::network::NetworkConfig {
            dns_server: Some("8.8.8.8".to_string()),
            ..Default::default()
        };

        let boot_args = build_runtime_boot_args(&network_config, &config);
        assert!(
            !boot_args.contains("fcvm_dns_search"),
            "no search list may be emitted under --dns: {boot_args:?}"
        );
        assert!(
            !boot_args.contains("corp.example"),
            "the host's private suffix must not reach the guest: {boot_args:?}"
        );
        assert!(
            boot_args.contains("fcvm_dns=8.8.8.8"),
            "the named resolver is what the guest gets: {boot_args:?}"
        );
    }

    /// The other side of the rule, so the fix cannot be "never forward a
    /// search list". Without --dns the guest resolves through the host's own
    /// resolver, and the host's search list is what makes short names work
    /// there.
    #[test]
    fn without_dns_override_the_host_search_list_reaches_the_guest() {
        let sources = [resolv_source(
            crate::network::ETC_RESOLV_CONF,
            "nameserver 10.1.0.2\nsearch corp.example\n",
        )];

        let inputs = GuestBootInputs::from_sources(None, &sources, &no_runtime_knobs());
        assert_eq!(inputs.host_dns(), vec!["10.1.0.2"]);
        assert_eq!(inputs.dns_search(), vec!["corp.example"]);

        let config = crate::firecracker::FirecrackerConfig {
            host_dns: inputs.host_dns(),
            dns_search: inputs.dns_search(),
            ..Default::default()
        };
        let boot_args = build_runtime_boot_args(&crate::network::NetworkConfig::default(), &config);
        assert!(
            boot_args.contains("fcvm_dns_search=corp.example"),
            "boot args: {boot_args:?}"
        );
    }

    /// Two sources, each with its own resolver and its own suffix.
    fn two_source_host() -> [crate::network::ResolvSource; 2] {
        [
            resolv_source(
                crate::network::RESOLV_CONF_SOURCES[0],
                "nameserver 10.1.0.2\nsearch corp.example\n",
            ),
            resolv_source(
                crate::network::ETC_RESOLV_CONF,
                "nameserver 192.0.2.53\nsearch lab.example\n",
            ),
        ]
    }

    /// An EC2 host with no IPv6 nameserver, so routed falls back to probing.
    /// The run file holds what AWS DHCP handed out (the VPC resolver and the
    /// VPC's internal zone); /etc/resolv.conf holds an unrelated corporate
    /// resolver and its private suffix.
    fn ec2_host() -> [crate::network::ResolvSource; 2] {
        [
            resolv_source(
                crate::network::RESOLV_CONF_SOURCES[0],
                "nameserver 10.0.0.2\nsearch us-west-1.compute.internal\n",
            ),
            resolv_source(
                crate::network::ETC_RESOLV_CONF,
                "nameserver 10.99.0.53\nsearch corp.example\n",
            ),
        ]
    }

    /// The same EC2 host with a VPN link into another region's VPC, which
    /// contributes that VPC's internal zone to the merged search list. AWS
    /// hands an instance exactly one internal zone, so the second one belongs
    /// to a VPC this host's resolver does not serve.
    fn ec2_host_with_a_foreign_vpc_zone() -> [crate::network::ResolvSource; 2] {
        [
            resolv_source(
                crate::network::RESOLV_CONF_SOURCES[0],
                "nameserver 10.0.0.2\nsearch us-west-1.compute.internal\n",
            ),
            resolv_source(
                crate::network::ETC_RESOLV_CONF,
                "nameserver 10.99.0.53\nsearch eu-west-1.compute.internal corp.example\n",
            ),
        ]
    }

    /// The same pair with the foreign zone FIRST, which a merged
    /// systemd-resolved list or a VPN link's own ordering can produce. Nothing
    /// else differs, so a rule that answers differently for the two orderings
    /// is reading search order as evidence of which link owns a domain.
    fn ec2_host_with_a_foreign_vpc_zone_first() -> [crate::network::ResolvSource; 2] {
        [
            resolv_source(
                crate::network::RESOLV_CONF_SOURCES[0],
                "nameserver 10.0.0.2\nsearch eu-west-1.compute.internal\n",
            ),
            resolv_source(
                crate::network::ETC_RESOLV_CONF,
                "nameserver 10.99.0.53\nsearch us-west-1.compute.internal corp.example\n",
            ),
        ]
    }

    /// An EC2 host whose DHCP option set carries a custom `.compute.internal`
    /// subdomain, with the region's real zone named after it. `foo` is not a
    /// region, so this host names one VPC zone and not two.
    fn ec2_host_with_a_custom_compute_internal_domain() -> [crate::network::ResolvSource; 2] {
        [
            resolv_source(
                crate::network::RESOLV_CONF_SOURCES[0],
                "nameserver 10.0.0.2\nsearch foo.compute.internal\n",
            ),
            resolv_source(
                crate::network::ETC_RESOLV_CONF,
                "nameserver 10.99.0.53\nsearch us-west-1.compute.internal\n",
            ),
        ]
    }

    /// Bridged forwards ONE resolver, so the guest must see only the suffixes
    /// belonging to it. Keeping the whole merged search list expands a short
    /// name with a private suffix from a source whose resolver was never
    /// selected and asks the resolver that was, disclosing the internal name
    /// to it (CWE-200).
    #[test]
    fn bridged_forwards_only_the_search_domains_of_the_resolver_it_selects() {
        let inputs = GuestBootInputs::from_sources(None, &two_source_host(), &no_runtime_knobs())
            .for_launch(crate::firecracker::FcNetworkMode::Bridged, &[]);

        assert_eq!(
            inputs.host_dns(),
            vec!["10.1.0.2"],
            "bridged forwards the first resolver only"
        );
        assert_eq!(
            inputs.dns_search(),
            vec!["corp.example"],
            "the unselected resolver's suffix must not travel with it"
        );

        let config = crate::firecracker::FirecrackerConfig {
            host_dns: inputs.host_dns(),
            dns_search: inputs.dns_search(),
            ..Default::default()
        };
        // Bridged threads that same first entry into the network config.
        let network_config = crate::network::NetworkConfig {
            dns_server: Some("10.1.0.2".to_string()),
            ..Default::default()
        };

        let boot_args = build_runtime_boot_args(&network_config, &config);
        assert!(
            !boot_args.contains("lab.example"),
            "a suffix whose resolver the guest never gets must not be emitted: {boot_args:?}"
        );
        assert!(
            boot_args.contains("fcvm_dns_search=corp.example"),
            "the selected resolver's suffix still has to reach the guest: {boot_args:?}"
        );
    }

    /// Routed forwards ONE resolver, and an IPv4 one is unreachable from a
    /// routed guest, so it takes the first IPv6 nameserver the sources name.
    /// The guest must see only that resolver's suffixes; keeping the merged
    /// list sends a private suffix from the IPv4 source to the IPv6 resolver
    /// that was selected (CWE-200).
    #[test]
    fn routed_forwards_only_the_search_domains_of_the_ipv6_resolver_it_selects() {
        let sources = [
            resolv_source(
                crate::network::RESOLV_CONF_SOURCES[0],
                "nameserver 10.1.0.2\nsearch corp.example\n",
            ),
            resolv_source(
                crate::network::ETC_RESOLV_CONF,
                "nameserver 2001:db8::53\nsearch lab.example\n",
            ),
        ];

        let inputs = GuestBootInputs::from_sources(None, &sources, &no_runtime_knobs())
            .for_launch(crate::firecracker::FcNetworkMode::Routed, &[]);

        assert_eq!(
            inputs.host_dns(),
            vec!["2001:db8::53"],
            "routed forwards the first IPv6 resolver only"
        );
        assert_eq!(
            inputs.dns_search(),
            vec!["lab.example"],
            "the IPv4 source's suffix must not travel to the IPv6 resolver"
        );

        let config = crate::firecracker::FirecrackerConfig {
            host_dns: inputs.host_dns(),
            dns_search: inputs.dns_search(),
            ..Default::default()
        };
        // What RoutedNetwork::setup puts in the network config for this host.
        let network_config = crate::network::NetworkConfig {
            dns_server: Some("2001:db8::53".to_string()),
            ..Default::default()
        };

        let boot_args = build_runtime_boot_args(&network_config, &config);
        assert!(
            !boot_args.contains("corp.example"),
            "the unselected source's suffix must not be emitted: {boot_args:?}"
        );
        assert!(
            boot_args.contains("fcvm_dns_search=lab.example"),
            "the selected resolver's suffix still reaches the guest: {boot_args:?}"
        );
    }

    /// An EC2 host on routed's probe-fallback path: one source carries the
    /// AWS DHCP option set's VPC suffix, another carries an unrelated private
    /// suffix, and neither names an IPv6 server, so `detect_ipv6_dns` probes
    /// the AWS VPC resolver.
    ///
    /// Measured on an EC2 instance in us-west-1: that resolver answers
    /// `ip-192-0-2-10.us-west-1.compute.internal` with A 192.0.2.10, identically
    /// to the host's own 10.0.0.2 and to 169.254.169.253, and returns NXDOMAIN
    /// for `db.corp.example` carrying the root SOA, meaning it recursed the
    /// private label into the public DNS on the way. So the host's own VPC
    /// suffix belongs with that resolver and the unrelated one does not
    /// (#886, CWE-200).
    #[test]
    fn routed_on_the_probe_path_forwards_only_the_suffixes_the_probed_resolver_serves() {
        let inputs = GuestBootInputs::from_sources(None, &ec2_host(), &no_runtime_knobs())
            .for_launch(crate::firecracker::FcNetworkMode::Routed, &[]);

        assert_eq!(
            inputs.dns_search(),
            vec!["us-west-1.compute.internal"],
            "the probed VPC resolver serves the VPC zone and NXDOMAINs the rest"
        );
        assert_eq!(
            inputs.host_dns(),
            vec!["10.0.0.2", "10.99.0.53"],
            "the probe replaces the guest's resolver in the network config, so \
             the groups' servers are not what narrows"
        );

        let config = crate::firecracker::FirecrackerConfig {
            host_dns: inputs.host_dns(),
            dns_search: inputs.dns_search(),
            ..Default::default()
        };
        // What RoutedNetwork::setup puts in the network config when the probe
        // answers: the probed server replaces the guest's resolver list.
        let network_config = crate::network::NetworkConfig {
            dns_server: Some(crate::network::AWS_VPC_IPV6_RESOLVER.to_string()),
            ..Default::default()
        };

        let boot_args = build_runtime_boot_args(&network_config, &config);
        assert!(
            !boot_args.contains("corp.example"),
            "a suffix the probed resolver recurses into the public DNS must not \
             be emitted: {boot_args:?}"
        );
        assert!(
            boot_args.contains("fcvm_dns_search=us-west-1.compute.internal"),
            "the suffix the probed resolver does serve still reaches the guest: {boot_args:?}"
        );
    }

    /// The other side, so the narrowing cannot be over-corrected into dropping
    /// legitimate domains. Rootless sets no dns_server (pasta.rs), so
    /// build_runtime_boot_args emits the whole host_dns list and every source's
    /// resolver reaches the guest. Every source's suffixes must reach it too.
    #[test]
    fn a_mode_that_forwards_every_resolver_keeps_every_search_domain() {
        let inputs = GuestBootInputs::from_sources(None, &two_source_host(), &no_runtime_knobs())
            .for_launch(crate::firecracker::FcNetworkMode::Rootless, &[]);

        assert_eq!(inputs.host_dns(), vec!["10.1.0.2", "192.0.2.53"]);
        assert_eq!(inputs.dns_search(), vec!["corp.example", "lab.example"]);

        let config = crate::firecracker::FirecrackerConfig {
            host_dns: inputs.host_dns(),
            dns_search: inputs.dns_search(),
            ..Default::default()
        };
        let boot_args = build_runtime_boot_args(&crate::network::NetworkConfig::default(), &config);
        assert!(
            boot_args.contains("fcvm_dns=10.1.0.2|192.0.2.53"),
            "boot args: {boot_args:?}"
        );
        assert!(
            boot_args.contains("fcvm_dns_search=corp.example|lab.example"),
            "every forwarded resolver keeps its suffixes: {boot_args:?}"
        );
    }

    /// The probe path on a host carrying a second AWS VPC internal zone. AWS
    /// gives an instance exactly one, so one of these came from another link,
    /// and measured on an EC2 instance in us-west-1
    /// `ip-192-0-2-10.eu-west-1.compute.internal` comes back NXDOMAIN with no
    /// authority, the same verdict that resolver gives `db.corp.example`.
    ///
    /// Which of the two is this host's is not in the resolv.conf snapshot, and
    /// order is not evidence: systemd-resolved merges every link's domains into
    /// one file in an order of its own. So routed forwards neither and emits no
    /// search list at all. The guest resolves by fully qualified name; the
    /// alternative is a private label sent to a resolver that NXDOMAINs it,
    /// with the usable zone dropped in its place.
    #[test]
    fn routed_on_the_probe_path_forwards_no_zone_when_the_host_names_two() {
        for sources in [
            ec2_host_with_a_foreign_vpc_zone(),
            ec2_host_with_a_foreign_vpc_zone_first(),
        ] {
            let inputs = GuestBootInputs::from_sources(None, &sources, &no_runtime_knobs())
                .for_launch(crate::firecracker::FcNetworkMode::Routed, &[]);

            assert!(
                inputs.dns_search().is_empty(),
                "two VPC zones and no evidence of which is this host's, got {:?}",
                inputs.dns_search()
            );

            let config = crate::firecracker::FirecrackerConfig {
                host_dns: inputs.host_dns(),
                dns_search: inputs.dns_search(),
                ..Default::default()
            };
            let network_config = crate::network::NetworkConfig {
                dns_server: Some(crate::network::AWS_VPC_IPV6_RESOLVER.to_string()),
                ..Default::default()
            };
            let boot_args = build_runtime_boot_args(&network_config, &config);
            assert!(
                !boot_args.contains("fcvm_dns_search"),
                "no search list may be emitted when the host's zone is unknown: {boot_args:?}"
            );
        }
    }

    /// The probe path on a host whose DHCP domain-name is a custom
    /// `.compute.internal` subdomain rather than a region's zone, with the real
    /// zone named after it. Measured on an EC2 instance in us-west-1,
    /// `foo.compute.internal` is NXDOMAIN with no authority, so a suffix test
    /// forwards a suffix that cannot resolve and drops the zone that can.
    #[test]
    fn routed_on_the_probe_path_skips_a_compute_internal_suffix_that_names_no_region() {
        let inputs = GuestBootInputs::from_sources(
            None,
            &ec2_host_with_a_custom_compute_internal_domain(),
            &no_runtime_knobs(),
        )
        .for_launch(crate::firecracker::FcNetworkMode::Routed, &[]);

        assert_eq!(
            inputs.dns_search(),
            vec!["us-west-1.compute.internal"],
            "foo names no region, so the host names one VPC zone, not two"
        );

        let config = crate::firecracker::FirecrackerConfig {
            host_dns: inputs.host_dns(),
            dns_search: inputs.dns_search(),
            ..Default::default()
        };
        let network_config = crate::network::NetworkConfig {
            dns_server: Some(crate::network::AWS_VPC_IPV6_RESOLVER.to_string()),
            ..Default::default()
        };
        let boot_args = build_runtime_boot_args(&network_config, &config);
        assert!(
            !boot_args.contains("foo.compute.internal"),
            "a region-less compute.internal suffix must not reach the guest: {boot_args:?}"
        );
        assert!(
            boot_args.contains("fcvm_dns_search=us-west-1.compute.internal"),
            "the host's own VPC zone still reaches the guest: {boot_args:?}"
        );
    }

    /// The probe-path narrowing must stay confined to the probe path. Rootless
    /// forwards every source's resolver, including the corporate one, so every
    /// source's suffixes still resolve there and dropping the non-AWS suffix
    /// would break short names that work today. Same host as
    /// `routed_on_the_probe_path_forwards_only_the_suffixes_the_probed_resolver_serves`,
    /// so an over-correction that narrows by domain rather than by mode is red
    /// here.
    #[test]
    fn the_probe_narrowing_does_not_reach_a_mode_that_forwards_every_resolver() {
        let inputs = GuestBootInputs::from_sources(None, &ec2_host(), &no_runtime_knobs())
            .for_launch(crate::firecracker::FcNetworkMode::Rootless, &[]);

        assert_eq!(inputs.host_dns(), vec!["10.0.0.2", "10.99.0.53"]);
        assert_eq!(
            inputs.dns_search(),
            vec!["us-west-1.compute.internal", "corp.example"],
            "the corporate resolver reaches this guest, so its suffix must too"
        );

        let config = crate::firecracker::FirecrackerConfig {
            host_dns: inputs.host_dns(),
            dns_search: inputs.dns_search(),
            ..Default::default()
        };
        let boot_args = build_runtime_boot_args(&crate::network::NetworkConfig::default(), &config);
        assert!(
            boot_args.contains("fcvm_dns_search=us-west-1.compute.internal|corp.example"),
            "every forwarded resolver keeps its suffixes: {boot_args:?}"
        );
    }

    #[test]
    fn test_rebuild_proxy_url_preserves_auth_and_query() {
        let parsed = Url::parse("http://user:pass@proxy.example/path?q=1").unwrap();
        let rebuilt = rebuild_proxy_url(&parsed, "127.0.0.1".to_string(), 3128);
        assert_eq!(rebuilt, "http://user:pass@127.0.0.1:3128/path?q=1");
    }

    #[test]
    fn test_resolve_proxy_url_applies_default_port() {
        let resolved_http = resolve_proxy_url("http://localhost")
            .expect("localhost proxy URL should resolve with default port");
        assert!(resolved_http.starts_with("http://"));
        assert!(resolved_http.contains(":80"));

        let resolved_https = resolve_proxy_url("https://localhost/proxy")
            .expect("localhost proxy URL should resolve with default https port");
        assert!(resolved_https.starts_with("https://"));
        assert!(resolved_https.contains(":443"));
        assert!(resolved_https.contains("/proxy"));
    }

    #[test]
    fn test_parse_subid_file_finds_current_user() {
        let username = std::env::var("USER").ok().unwrap_or_else(|| {
            nix::unistd::User::from_uid(nix::unistd::getuid())
                .ok()
                .flatten()
                .map(|u| u.name)
                .expect("could not determine current username")
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subuid");
        std::fs::write(
            &path,
            format!(
                "nobody:100000:65536\n{}:1879048192:65536\nother:200000:65536\n",
                username
            ),
        )
        .unwrap();
        let result = parse_subid_file(path.to_str().unwrap());
        assert_eq!(result, Some((1879048192, 65536)));
    }

    #[test]
    fn test_parse_subid_file_returns_none_for_missing_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subuid");
        std::fs::write(&path, "nobody:100000:65536\nother:200000:65536\n").unwrap();
        let result = parse_subid_file(path.to_str().unwrap());
        assert_eq!(result, None);
    }

    #[test]
    fn test_parse_subid_file_returns_none_for_missing_file() {
        let result = parse_subid_file("/tmp/nonexistent-subuid-test-file");
        assert_eq!(result, None);
    }

    /// Ubuntu's stock chrony.conf uses `pool`, not `server`. Ignoring `pool` would
    /// send an empty NTP list to every guest — the silent zero-sources failure.
    #[test]
    fn test_parse_chrony_servers_collects_pool_and_server() {
        let conf = "\
# comment
pool ntp.ubuntu.com        iburst maxsources 4
server 10.0.0.1 iburst
  pool 0.ubuntu.pool.ntp.org iburst maxsources 1
serverfoo notadirective
driftfile /var/lib/chrony/drift
";
        assert_eq!(
            parse_chrony_servers(conf),
            vec!["ntp.ubuntu.com", "10.0.0.1", "0.ubuntu.pool.ntp.org"]
        );
    }

    #[test]
    fn test_parse_chrony_servers_empty_without_directives() {
        assert!(
            parse_chrony_servers("driftfile /var/lib/chrony/drift\nmakestep 1 -1\n").is_empty()
        );
    }

    /// A host-scoped NTP address means a different machine inside a guest, so it must
    /// never reach the boot plan: AWS's link-local time service is the common case,
    /// and a loopback entry would aim the guest at itself.
    #[test]
    fn test_guest_reachable_ntp_rejects_host_scoped_addresses() {
        let reachable = |s: &str| guest_reachable_ntp(&s.parse().unwrap());
        assert!(!reachable("169.254.169.123"), "AWS link-local time service");
        assert!(!reachable("127.0.0.1"));
        assert!(!reachable("0.0.0.0"));
        assert!(!reachable("fe80::1"));
        assert!(!reachable("::1"));
        assert!(!reachable("::"));

        assert!(reachable("91.189.91.157"));
        assert!(reachable("10.0.0.1"), "private but routable from a guest");
        assert!(reachable("2620:2d:4000:1::3f"));
    }

    /// A guest that reaches only one address family still gets servers in it: a pool
    /// whose first four answers are IPv4 must not crowd out its IPv6 addresses.
    #[test]
    fn test_pick_ntp_addresses_gives_both_families() {
        let ips = |list: &[&str]| -> Vec<std::net::IpAddr> {
            list.iter().map(|s| s.parse().unwrap()).collect()
        };
        let pool = ips(&[
            "192.0.2.1",
            "192.0.2.2",
            "192.0.2.3",
            "192.0.2.4",
            "2001:db8::1",
            "2001:db8::2",
            "169.254.169.123",
            "192.0.2.1",
        ]);
        assert_eq!(
            pick_ntp_addresses(pool),
            ["2001:db8::1", "192.0.2.1", "2001:db8::2", "192.0.2.2"]
        );
        assert_eq!(
            pick_ntp_addresses(ips(&["192.0.2.1", "192.0.2.2", "192.0.2.1"])),
            ["192.0.2.1", "192.0.2.2"]
        );
        assert_eq!(
            pick_ntp_addresses(ips(&[
                "2001:db8::1",
                "2001:db8::2",
                "2001:db8::3",
                "2001:db8::4",
                "2001:db8::5"
            ])),
            ["2001:db8::1", "2001:db8::2", "2001:db8::3", "2001:db8::4"]
        );
        assert!(pick_ntp_addresses(ips(&["fe80::1", "127.0.0.1"])).is_empty());
    }

    /// A resolver that never answers must not hold up the launch. The first call returns
    /// only because of its limit: nothing ever answers `silent`.
    #[test]
    fn a_name_without_an_answer_is_left_out_at_the_limit() {
        let (_never, silent) = std::sync::mpsc::channel::<()>();
        let silent = std::sync::Arc::new(std::sync::Mutex::new(silent));
        let resolve = move |name: &str| {
            if name == "silent" {
                let _ = silent.lock().unwrap().recv();
            }
            Ok(vec![name.parse().unwrap()])
        };
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let limit = std::time::Duration::from_millis(1);
        assert!(resolve_within(limit, names(&["silent"]), resolve.clone()).is_empty());
        let long = std::time::Duration::from_secs(60);
        assert_eq!(
            resolve_within(long, names(&["10.0.0.2", "fd00::1"]), resolve),
            ["10.0.0.2", "fd00::1"].map(|ip| ip.parse::<std::net::IpAddr>().unwrap())
        );
    }

    /// A name server on a loopback address and a port of the kernel's choice that answers
    /// every A question for `name` with `address` and every other question with no address,
    /// or says nothing when `address` is `None`.
    fn fake_name_server(at: &str, port: u16, name: &str, address: Option<[u8; 4]>) -> u16 {
        fake_name_server_of(at, port, name, address, true)
    }

    /// [`fake_name_server`] that says nothing to a question other than A when `others` is false.
    fn fake_name_server_of(
        at: &str,
        port: u16,
        name: &str,
        address: Option<[u8; 4]>,
        others: bool,
    ) -> u16 {
        let socket = std::net::UdpSocket::bind((at, port)).unwrap();
        let port = socket.local_addr().unwrap().port();
        let wanted: Vec<u8> = name
            .split('.')
            .flat_map(|label| std::iter::once(label.len() as u8).chain(label.bytes()))
            .chain([0])
            .collect();
        std::thread::spawn(move || {
            let mut question = [0; 512];
            while let Ok((length, from)) = socket.recv_from(&mut question) {
                let Some(address) = address else { continue };
                let mut reply = question[..length].to_vec();
                reply[2] |= 0x80;
                let asked = &question[12..length - 4];
                let qtype = &question[length - 4..length - 2];
                if qtype != [0, 1] && !others {
                    continue;
                }
                if asked == wanted.as_slice() && qtype == [0, 1] {
                    reply[7] = 1;
                    reply.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                    reply.extend_from_slice(&address);
                }
                socket.send_to(&reply, from).unwrap();
            }
        });
        port
    }

    /// A host whose first name server says nothing still gives its guest NTP servers, within
    /// the launch's bound: the system resolver waits 5 s on that server (#2718).
    #[test]
    fn ntp_names_resolve_within_the_bound_when_the_first_name_server_is_silent() {
        let name = "ntp.fcvm-test.invalid";
        let port = fake_name_server("127.0.12.1", 0, name, None);
        fake_name_server("127.0.12.2", port, name, Some([192, 0, 2, 10]));
        // The system resolver, waiting on the silent first server.
        let system = |_: &str| -> std::io::Result<Vec<std::net::IpAddr>> {
            std::thread::sleep(std::time::Duration::from_secs(5));
            Err(std::io::Error::other("timed out"))
        };
        let started = std::time::Instant::now();
        let resolved = resolve_ntp_names(
            vec![name.to_string()],
            vec!["127.0.12.1".to_string(), "127.0.12.2".to_string()],
            port,
            NTP_LOOKUP_LIMIT,
            system,
        );
        let took = started.elapsed();
        assert_eq!(
            resolved,
            ["192.0.2.10".parse::<std::net::IpAddr>().unwrap()]
        );
        assert!(took < NTP_LOOKUP_LIMIT, "took {took:?}");
    }

    /// A server that answers A and never AAAA still gives its addresses within the bound,
    /// with the system resolver stalled: the direct lookup does not wait out the launch's
    /// whole limit for the question nobody answers.
    #[test]
    fn ntp_names_resolve_within_the_bound_when_one_family_is_never_answered() {
        let name = "ntp.fcvm-test.invalid";
        let port = fake_name_server_of("127.0.12.3", 0, name, Some([192, 0, 2, 11]), false);
        let system = |_: &str| -> std::io::Result<Vec<std::net::IpAddr>> {
            std::thread::sleep(std::time::Duration::from_secs(5));
            Err(std::io::Error::other("timed out"))
        };
        let started = std::time::Instant::now();
        let resolved = resolve_ntp_names(
            vec![name.to_string()],
            vec!["127.0.12.3".to_string()],
            port,
            NTP_LOOKUP_LIMIT,
            system,
        );
        let took = started.elapsed();
        assert_eq!(
            resolved,
            ["192.0.2.11".parse::<std::net::IpAddr>().unwrap()]
        );
        // The unanswered question has 100 ms after the answered one, not the whole limit.
        assert!(took < std::time::Duration::from_secs(1), "took {took:?}");
    }

    /// A guest with no NTP source silently drifts, so the plan must never be empty
    /// on a host that can resolve names.
    #[test]
    fn test_host_ntp_servers_resolves_to_addresses() {
        for addr in host_ntp_servers() {
            let parsed = addr.parse::<std::net::IpAddr>();
            assert!(
                parsed.is_ok(),
                "boot plan must carry resolved addresses, got {addr:?}"
            );
            assert!(
                guest_reachable_ntp(&parsed.unwrap()),
                "boot plan must not carry host-scoped addresses, got {addr:?}"
            );
        }
    }
}
